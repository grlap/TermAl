//! Tests the test-run card (docs/features/test-runs.md, slice 2 "The test-run
//! card"): when a card is created and for whom, updating it in place from the
//! index, `notIndexed`, the failure excerpt, the snapshot's byte budgets, the
//! retention exemption, the durable epoch, and the wire shape. Liveness is
//! injected so no test depends on a real process's pid.
//!
//! Owns these tests only. New module alongside src/test_run/cards.rs.

use super::*;

struct CardFixture {
    state: AppState,
    root: PathBuf,
    owner: String,
    events: std::rc::Rc<std::cell::RefCell<Vec<DeltaEvent>>>,
}

impl CardFixture {
    fn new(label: &str) -> Self {
        let fixture = Self::new_without_epoch(label);
        assert!(
            fixture.state.ensure_test_run_cards_epoch(),
            "the epoch is durable"
        );
        fixture
    }

    fn new_without_epoch(label: &str) -> Self {
        let state = test_app_state();
        let root = state
            .test_temp_root
            .as_ref()
            .expect("test root should exist")
            .path()
            .join(format!("test-run-cards-{label}"));
        fs::create_dir_all(&root).unwrap();
        run_git_test_command(&root, &["init", "--quiet"]);
        create_test_project(&state, &root, "Cards");
        let owner = test_session_id(&state, Agent::Claude);
        Self {
            state,
            root,
            owner,
            events: Default::default(),
        }
    }

    fn runs_dir(&self) -> PathBuf {
        self.root.join(".git").join("review-runs")
    }

    fn refresh(&self, alive: &[u32]) {
        let alive = alive.to_vec();
        let events = self.events.clone();
        self.state
            .refresh_test_runs_with(&move |pid, _| alive.contains(&pid), &|inner, event| {
                self.state.publish_delta_locked(inner, event.clone());
                events.borrow_mut().push(event.clone());
            });
    }

    fn refresh_at(&self, now: chrono::DateTime<chrono::Utc>, alive: &[u32]) {
        let alive = alive.to_vec();
        let events = self.events.clone();
        self.state.refresh_test_runs_at_with(
            now,
            &move |pid, _| alive.contains(&pid),
            &|inner, event| {
                self.state.publish_delta_locked(inner, event.clone());
                events.borrow_mut().push(event.clone());
            },
        );
    }

    /// Card deltas published since the last call.
    fn card_events(&self) -> Vec<DeltaEvent> {
        self.events
            .borrow_mut()
            .drain(..)
            .filter(|event| match event {
                DeltaEvent::MessageCreated { message, .. } => {
                    matches!(message, Message::TestRun { .. })
                }
                DeltaEvent::TestRunCardUpdated { .. } => true,
                _ => false,
            })
            .collect()
    }

    fn owner_messages(&self) -> Vec<Message> {
        let inner = self.state.inner.lock().unwrap();
        inner.sessions[inner.find_session_index(&self.owner).unwrap()]
            .session
            .messages
            .iter()
            .cloned()
            .collect()
    }

    fn cards(&self) -> Vec<(String, TestRunCardSnapshot)> {
        self.owner_messages()
            .into_iter()
            .filter_map(|message| match message {
                Message::TestRun { id, run, .. } => Some((id, run)),
                _ => None,
            })
            .collect()
    }

    fn card(&self, run_id: &str) -> TestRunCardSnapshot {
        self.cards()
            .into_iter()
            .find(|(_, run)| run.run_id == run_id)
            .unwrap_or_else(|| panic!("{run_id} should have a card"))
            .1
    }

    fn card_ref(&self, run_id: &str) -> Option<TestRunCardRef> {
        self.state
            .inner
            .lock()
            .unwrap()
            .test_run_cards
            .get(run_id)
            .cloned()
    }

    fn write(&self, run_id: &str, request: Value, results: Option<Value>) -> PathBuf {
        let run_dir = self.runs_dir().join(run_id);
        fs::create_dir_all(&run_dir).unwrap();
        let mut request = request;
        request["runId"] = json!(run_id);
        fs::write(run_dir.join("request.json"), request.to_string()).unwrap();
        if let Some(mut results) = results {
            results["runId"] = json!(run_id);
            fs::write(run_dir.join("results.json"), results.to_string()).unwrap();
        }
        run_dir
    }

    fn request(&self, started: &str) -> Value {
        json!({
            "root": self.root.to_string_lossy(),
            "full": true,
            "owner": self.owner,
            "started": started,
        })
    }
}

fn iso(time: chrono::DateTime<chrono::Utc>) -> String {
    time.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

fn after_epoch() -> String {
    iso(chrono::Utc::now() + chrono::TimeDelta::seconds(1))
}

fn running(pid: u32, current: &str) -> Value {
    json!({
        "state": "running",
        "pid": pid,
        "stages": [
            { "name": "cargo-check", "state": if current == "cargo-check" { "running" } else { "passed" }, "code": 0 },
            { "name": "rust-tests", "state": if current == "rust-tests" { "running" } else { "unrun" } },
        ],
    })
}

fn passed() -> Value {
    json!({
        "state": "passed", "exitCode": 0, "ended": "2026-09-26T10:10:00.000Z",
        "stages": [
            { "name": "cargo-check", "state": "passed", "code": 0 },
            { "name": "rust-tests", "state": "passed", "code": 0 },
        ],
    })
}

fn failed_with(diagnostics: &str, truncated: bool) -> Value {
    json!({
        "state": "failed", "exitCode": 1, "ended": "2026-09-26T10:10:00.000Z",
        "error": "rust-tests failed",
        "stages": [
            { "name": "cargo-check", "state": "passed", "code": 0 },
            { "name": "rust-tests", "state": "failed", "code": 101,
              "diagnostics": { "text": diagnostics, "truncated": truncated } },
        ],
    })
}

#[test]
fn an_owned_run_gets_one_card_updated_in_place() {
    let fixture = CardFixture::new("lifecycle");
    let run_dir = fixture.write(
        "test-life",
        fixture.request(&after_epoch()),
        Some(running(7, "cargo-check")),
    );

    fixture.refresh(&[7]);
    let created = fixture.card_events();
    assert!(
        matches!(created.as_slice(), [DeltaEvent::MessageCreated { .. }]),
        "one card is created"
    );
    let cards = fixture.cards();
    assert_eq!(cards.len(), 1);
    let (message_id, card) = cards[0].clone();
    assert_eq!(card.state, TestRunState::Running);
    assert_eq!(card.current_stage.as_deref(), Some("cargo-check"));
    // The session preview follows the card, as it follows a delegation card.
    assert_eq!(
        {
            let inner = fixture.state.inner.lock().unwrap();
            inner.sessions[inner.find_session_index(&fixture.owner).unwrap()]
                .session
                .preview
                .clone()
        },
        "Test run (full): running"
    );
    let card_ref = fixture
        .card_ref("test-life")
        .expect("the map records the card");
    assert_eq!(
        (card_ref.session_id.as_str(), card_ref.message_id.as_str()),
        (fixture.owner.as_str(), message_id.as_str())
    );
    assert!(!card_ref.terminal);
    let messages_after_create = fixture.owner_messages().len();

    // An unchanged run writes nothing, and neither does a change that only
    // moves the detail version: the snapshot has no volatile field.
    fixture.refresh(&[7]);
    assert!(fixture.card_events().is_empty(), "unchanged run");
    let mut results = running(7, "cargo-check");
    results["runId"] = json!("test-life");
    results["limitations"] = json!("detail only");
    fs::write(run_dir.join("results.json"), results.to_string()).unwrap();
    fixture.refresh(&[7]);
    assert!(
        fixture
            .events
            .borrow()
            .iter()
            .any(|event| matches!(event, DeltaEvent::TestRunChanged { .. })),
        "the summary's detail version moved"
    );
    assert!(
        fixture.card_events().is_empty(),
        "detail-only change rewrites no card"
    );

    // Progress updates the same message in place.
    let mut results = running(7, "rust-tests");
    results["runId"] = json!("test-life");
    fs::write(run_dir.join("results.json"), results.to_string()).unwrap();
    fixture.refresh(&[7]);
    let updated = fixture.card_events();
    assert!(
        matches!(updated.as_slice(), [DeltaEvent::TestRunCardUpdated { message_id: id, run, .. }]
            if *id == message_id && run.current_stage.as_deref() == Some("rust-tests")),
        "{}",
        updated.len()
    );
    assert_eq!(
        fixture.owner_messages().len(),
        messages_after_create,
        "never a second card"
    );

    // The verdict lands in the same card, which is then terminal.
    let mut results = passed();
    results["runId"] = json!("test-life");
    fs::write(run_dir.join("results.json"), results.to_string()).unwrap();
    fixture.refresh(&[]);
    assert_eq!(fixture.card("test-life").state, TestRunState::Passed);
    assert!(fixture.card_ref("test-life").unwrap().terminal);
    assert_eq!(fixture.cards().len(), 1);
}

#[test]
fn refresh_trace_reports_actual_card_persistence_dispatch_and_failure() {
    for mode in ["synchronous", "queued", "failed"] {
        let mut fixture = CardFixture::new(&format!("trace-{mode}"));
        let (tx, rx) = mpsc::channel();
        let invalid_path = TestTempRoot::create("trace-persist-failure");
        if mode == "queued" {
            fixture.state.persist_tx = tx;
        } else if mode == "failed" {
            // A directory cannot be opened as the SQLite state file.
            fixture.state.persistence_path = Arc::new(invalid_path.to_path_buf());
        }
        fixture.write(
            "test-dispatch",
            fixture.request(&after_epoch()),
            Some(running(7, "rust-tests")),
        );
        fixture.refresh(&[7]);
        let (traces, _) = fixture.state.test_run_phase_traces.recent_rescans(1);
        let work = traces[0].rescan.as_ref().unwrap();
        assert_eq!(work.roots, 1);
        assert_eq!(work.scanned, 1);
        assert_eq!(work.projected, 1);
        assert!(work.published_events > 0);
        let persistence = &work.persistence;
        match mode {
            "synchronous" => {
                assert!(persistence.synchronous > 0);
                assert_eq!(persistence.background_queued, 0);
                assert_eq!(persistence.failed, 0);
                assert_eq!(fixture.cards().len(), 1);
            }
            "queued" => {
                assert!(persistence.background_queued > 0);
                assert_eq!(persistence.synchronous, 0);
                assert_eq!(persistence.failed, 0);
                assert!(
                    rx.try_iter().next().is_some(),
                    "a persist request really was queued"
                );
                assert_eq!(fixture.cards().len(), 1);
            }
            "failed" => {
                assert!(persistence.failed > 0);
                assert_eq!(persistence.background_queued, 0);
                assert_eq!(persistence.synchronous, 0);
            }
            _ => unreachable!(),
        }
    }
}

#[test]
fn only_an_owned_run_started_after_the_epoch_gets_a_card() {
    let fixture = CardFixture::new("eligibility");
    let before_epoch = iso(chrono::Utc::now() - chrono::TimeDelta::hours(1));
    fixture.write(
        "test-old",
        fixture.request(&before_epoch),
        Some(running(7, "cargo-check")),
    );
    let mut no_owner = fixture.request(&after_epoch());
    no_owner.as_object_mut().unwrap().remove("owner");
    fixture.write("test-no-owner", no_owner, Some(running(7, "cargo-check")));
    let mut notify_only = fixture.request(&after_epoch());
    notify_only.as_object_mut().unwrap().remove("owner");
    notify_only["notifyTo"] = json!(fixture.owner);
    fixture.write(
        "test-notify-only",
        notify_only,
        Some(running(7, "cargo-check")),
    );
    let mut unknown_owner = fixture.request(&after_epoch());
    unknown_owner["owner"] = json!("session-does-not-exist");
    fixture.write(
        "test-unknown-owner",
        unknown_owner,
        Some(running(7, "cargo-check")),
    );

    fixture.refresh(&[7]);

    assert!(fixture.cards().is_empty(), "{:?}", fixture.cards());
    assert!(
        fixture
            .state
            .inner
            .lock()
            .unwrap()
            .test_run_cards
            .is_empty()
    );
}

#[test]
fn a_run_terminal_at_first_sight_gets_a_card_only_if_it_started_recently() {
    let fixture = CardFixture::new("late-sight");
    // An epoch an hour back, so all three runs started after it.
    fixture.state.inner.lock().unwrap().test_run_cards_epoch =
        Some(iso(chrono::Utc::now() - chrono::TimeDelta::hours(1)));
    let recently = iso(chrono::Utc::now() - chrono::TimeDelta::minutes(5));
    let long_ago = iso(chrono::Utc::now() - chrono::TimeDelta::minutes(20));
    fixture.write("test-short", fixture.request(&recently), Some(passed()));
    fixture.write("test-long-done", fixture.request(&long_ago), Some(passed()));
    fixture.write(
        "test-long-live",
        fixture.request(&long_ago),
        Some(running(7, "rust-tests")),
    );

    fixture.refresh(&[7]);

    let carded: HashSet<String> = fixture
        .cards()
        .into_iter()
        .map(|(_, run)| run.run_id)
        .collect();
    assert_eq!(
        carded,
        HashSet::from(["test-short".to_owned(), "test-long-live".to_owned()]),
        "a short run that ended between rescans, and any run still going"
    );
}

#[test]
fn a_card_that_is_not_terminal_reads_not_indexed_when_its_run_leaves() {
    let fixture = CardFixture::new("not-indexed");
    let run_dir = fixture.write(
        "test-gone",
        fixture.request(&after_epoch()),
        Some(running(7, "rust-tests")),
    );
    fixture.refresh(&[7]);
    assert_eq!(fixture.card("test-gone").state, TestRunState::Running);

    fs::remove_dir_all(&run_dir).unwrap();
    fixture.refresh(&[7]);
    let card = fixture.card("test-gone");
    assert_eq!(card.state, TestRunState::Unknown);
    assert_eq!(
        card.unknown_reason,
        Some(TestRunCardUnknownReason::NotIndexed)
    );
    assert_eq!(
        card.current_stage.as_deref(),
        Some("rust-tests"),
        "the last observation stays"
    );
    assert!(!fixture.card_ref("test-gone").unwrap().terminal);

    // Indexed again, its summary updates the card again.
    fixture.write("test-gone", fixture.request(&after_epoch()), Some(passed()));
    fixture.refresh(&[]);
    assert_eq!(fixture.card("test-gone").state, TestRunState::Passed);
    assert_eq!(fixture.cards().len(), 1);
}

#[test]
fn a_failed_card_carries_its_first_failure_cut_to_four_kib() {
    let fixture = CardFixture::new("failure");
    let long = "é".repeat(3000); // 6000 bytes of two-byte characters
    fixture.write(
        "test-failed",
        fixture.request(&after_epoch()),
        Some(failed_with(&long, false)),
    );
    fixture.refresh(&[]);
    let card = fixture.card("test-failed");
    assert_eq!(card.state, TestRunState::Failed);
    let failure = card.failure.expect("a failed card names its failure");
    assert_eq!(failure.phase, TestRunCardFailurePhase::Stage);
    assert_eq!(failure.name, "rust-tests");
    assert!(failure.truncated);
    assert!(failure.excerpt.len() <= 4 * 1024);
    assert!(
        long.starts_with(&failure.excerpt),
        "cut at a character boundary"
    );
    assert_eq!(card.error.as_deref(), Some("rust-tests failed"));
    assert_eq!(
        fixture
            .card_ref("test-failed")
            .unwrap()
            .failure_detail_version,
        fixture.state.test_run_summaries(None)[0].detail_version,
        "the excerpt's source version is recorded"
    );

    // A preflight failure keeps its check name.
    let preflight = CardFixture::new("preflight");
    preflight.write(
        "test-preflight",
        preflight.request(&after_epoch()),
        Some(json!({
            "state": "failed", "exitCode": 1, "ended": "2026-09-26T10:00:00.000Z",
            "error": "preflight failed",
            "preflight": [{ "name": "cargo", "code": 127, "diagnostics": { "text": "not found" } }],
            "stages": [],
        })),
    );
    preflight.refresh(&[]);
    let failure = preflight.card("test-preflight").failure.unwrap();
    assert_eq!(
        (
            failure.phase,
            failure.name.as_str(),
            failure.excerpt.as_str(),
            failure.truncated
        ),
        (
            TestRunCardFailurePhase::Preflight,
            "cargo",
            "not found",
            false
        )
    );
}

#[test]
fn the_snapshot_fills_its_optional_part_in_the_fixed_order_within_eight_kib() {
    let fixture = CardFixture::new("budget");
    // 64 stages with long timestamps exceed 8 KiB on their own.
    let stamp = format!("2026-09-26T10:00:00.000Z{}", "x".repeat(80));
    let stages: Vec<Value> = (0..64)
        .map(|index| {
            let state = match index {
                40 => "failed",
                _ if index < 40 => "passed",
                _ => "unrun",
            };
            json!({ "name": format!("stage-{index:02}"), "state": state, "code": 0,
                    "started": stamp, "ended": stamp })
        })
        .collect();
    let mut results = failed_with(&"d".repeat(6000), false);
    results["stages"] = json!(stages);
    results["stages"][40]["diagnostics"] = json!({ "text": "d".repeat(6000), "truncated": false });
    fixture.write(
        "test-budget",
        fixture.request(&after_epoch()),
        Some(results),
    );
    fixture.refresh(&[]);

    let card = fixture.card("test-budget");
    let full = serde_json::to_vec(&card).unwrap().len();
    let core = serde_json::to_vec(&TestRunCardSnapshot {
        stages: vec![],
        stages_omitted: 0,
        error: None,
        error_truncated: false,
        failure: None,
        command: None,
        command_truncated: false,
        ..card.clone()
    })
    .unwrap()
    .len();
    assert!(
        full - core <= 8 * 1024,
        "optional part {} bytes",
        full - core
    );
    assert!(
        card.stages.iter().any(|stage| stage.name == "stage-40"),
        "the failed stage first"
    );
    assert!(
        card.failure.is_some(),
        "the failure outranks passed stage rows"
    );
    assert!(card.stages_omitted > 0);
    assert_eq!(card.stages.len() + card.stages_omitted, 64);
    let names: Vec<&str> = card
        .stages
        .iter()
        .map(|stage| stage.name.as_str())
        .collect();
    let mut sorted = names.clone();
    sorted.sort();
    assert_eq!(names, sorted, "stages stay in plan order");
    // The same run always gives the same snapshot.
    let entry = fixture
        .state
        .inner
        .lock()
        .unwrap()
        .test_runs
        .find("test-budget")
        .cloned()
        .unwrap();
    assert_eq!(
        test_run_card_snapshot(&entry, card.failure.clone()),
        Some(card)
    );
}

#[test]
fn a_run_whose_core_exceeds_ten_kib_gets_no_card() {
    let fixture = CardFixture::new("core-budget");
    let mut request = fixture.request(&after_epoch());
    // Control characters escape to six bytes each in JSON.
    request["root"] = json!("\u{1}".repeat(4000));
    fixture.write("test-escaped", request, Some(running(7, "rust-tests")));
    fixture.refresh(&[7]);
    assert!(fixture.cards().is_empty());
}

#[test]
fn unresolved_evidence_holds_terminal_run_even_after_its_card_leaves_the_resident_window() {
    for cold in [false, true] {
        let fixture = CardFixture::new(if cold { "retention-cold" } else { "retention" });
        fixture.state.inner.lock().unwrap().test_run_cards_epoch =
            Some(iso(chrono::Utc::now() - chrono::TimeDelta::days(2)));
        let long_ago = iso(chrono::Utc::now() - chrono::TimeDelta::days(1));
        let run_dir = fixture.write(
            "test-carded",
            fixture.request(&long_ago),
            Some(running(7, "rust-tests")),
        );
        fixture.refresh(&[7]);
        assert!(fixture.card_ref("test-carded").is_some());
        if cold {
            let mut inner = fixture.state.inner.lock().unwrap();
            let index = inner.find_session_index(&fixture.owner).unwrap();
            let record = inner.session_mut_by_index(index).unwrap();
            push_message_on_record(
                record,
                Message::Text {
                    attachments: Vec::new(),
                    id: "message-later".to_owned(),
                    timestamp: stamp_now(),
                    author: Author::Assistant,
                    text: "later".to_owned(),
                    expanded_text: None,
                    source: None,
                },
            );
            trim_retained_session_messages(record, 1);
        }
        // The run passes behind 50 newer terminal runs.
        let mut results = passed();
        results["runId"] = json!("test-carded");
        fs::write(run_dir.join("results.json"), results.to_string()).unwrap();
        for index in 0..TEST_RUN_TERMINAL_RUNS_PER_PROJECT {
            fixture.write(
                &format!("test-newer-{index:02}"),
                fixture.request(&iso(
                    chrono::Utc::now() - chrono::TimeDelta::minutes(index as i64 + 30)
                )),
                Some(passed()),
            );
        }
        fixture.refresh(&[]);
        let indexed = |fixture: &CardFixture| {
            fixture
                .state
                .test_run_summaries(None)
                .iter()
                .any(|run| run.run_id == "test-carded")
        };
        if cold {
            assert!(
                indexed(&fixture),
                "unknown evidence risk outlives the resident card"
            );
            continue;
        }
        assert!(indexed(&fixture), "held until its card has the verdict");
        assert_eq!(fixture.card("test-carded").state, TestRunState::Passed);
        fixture.refresh(&[]);
        assert!(
            indexed(&fixture),
            "artifact PASS does not establish evidence-safe aging"
        );
        assert!(
            fixture.card_ref("test-carded").is_some(),
            "the unresolved run remains indexed"
        );
        assert_eq!(
            fixture.card("test-carded").state,
            TestRunState::Passed,
            "the card stays"
        );
    }
}

#[test]
fn a_recent_terminal_card_keeps_its_entry_after_its_run_leaves() {
    let fixture = CardFixture::new("recent-prune");
    let run_dir = fixture.write(
        "test-recent",
        fixture.request(&after_epoch()),
        Some(passed()),
    );
    fixture.refresh(&[]);
    assert!(fixture.card_ref("test-recent").unwrap().terminal);
    fs::remove_dir_all(&run_dir).unwrap();
    fixture.refresh(&[]);
    assert!(
        fixture.card_ref("test-recent").is_some(),
        "a returning run could still qualify within 10 minutes of its start"
    );
    fixture.write(
        "test-recent",
        fixture.request(&after_epoch()),
        Some(passed()),
    );
    fixture.refresh(&[]);
    assert_eq!(fixture.cards().len(), 1, "never a second card");
}

#[test]
fn returning_failed_run_hydrates_byte_trimmed_card_and_attaches_excerpt_without_duplicate() {
    let fixture = CardFixture::new("return-failed-excerpt");
    // Drive both request timestamps and rescan card synchronization from one
    // controlled wall clock so late-sight retention is completely deterministic.
    let t0 = chrono::DateTime::parse_from_rfc3339("2026-12-16T06:00:00Z")
        .unwrap()
        .with_timezone(&chrono::Utc);
    let scan_now = t0 + chrono::TimeDelta::seconds(30);
    let run_started = iso(t0);
    {
        let mut inner = fixture.state.inner.lock().unwrap();
        inner.test_run_cards_epoch = Some(iso(t0 - chrono::TimeDelta::minutes(5)));
    }
    let run_id = "test-a-return-failed";
    let flaky_dir = fixture.write(
        run_id,
        fixture.request(&run_started),
        Some(failed_with("initial unreadable diagnostics", false)),
    );
    // A live run sorted after it corrupts results.json between the index scan
    // and excerpt read so the initial card is created Failed without an excerpt.
    let live_helper_dir = fixture.write(
        "test-b-live",
        fixture.request(&run_started),
        Some(running(7, "rust-tests")),
    );
    let results_path = flaky_dir.join("results.json");
    let armed = std::rc::Rc::new(std::cell::Cell::new(true));
    {
        let armed = armed.clone();
        let path = results_path.clone();
        let events = fixture.events.clone();
        fixture.state.refresh_test_runs_at_with(
            scan_now,
            &move |_, _| {
                if armed.replace(false) {
                    fs::write(&path, "{ mid-replacement").unwrap();
                }
                true
            },
            &|inner, event| {
                fixture.state.publish_delta_locked(inner, event.clone());
                events.borrow_mut().push(event.clone());
            },
        );
    }
    let original_card_id = fixture.card_ref(run_id).unwrap().message_id.clone();
    assert!(fixture.card_ref(run_id).unwrap().terminal);
    assert!(
        fixture
            .card_ref(run_id)
            .unwrap()
            .failure_detail_version
            .is_none()
    );
    assert!(fixture.card(run_id).failure.is_none());

    // Mark the helper run passed so only `run_id`'s unread failed excerpt
    // holds `fixture.owner` resident.
    fixture.write("test-b-live", fixture.request(&run_started), Some(passed()));
    fixture.refresh_at(scan_now, &[]);
    assert!(fixture.card_ref("test-b-live").unwrap().terminal);
    let _ = live_helper_dir;

    // Push >2 MiB after the failed card, mark owner Idle, persist and trim:
    // while indexed with an unread excerpt, the card stays resident.
    {
        let mut inner = fixture.state.inner.lock().unwrap();
        let idx = inner.find_session_index(&fixture.owner).unwrap();
        let rec = inner.session_mut_by_index(idx).unwrap();
        push_message_on_record(
            rec,
            Message::Command {
                id: "return-oversized".to_owned(),
                timestamp: run_started.clone(),
                author: Author::Assistant,
                command: "cargo test".to_owned(),
                command_language: Some("bash".to_owned()),
                output: "R".repeat(SESSION_IN_MEMORY_MESSAGE_MAX_BYTES + 64),
                output_language: Some("text".to_owned()),
                status: CommandStatus::Success,
            },
        );
        push_message_on_record(
            rec,
            Message::Text {
                attachments: Vec::new(),
                id: "return-tail".to_owned(),
                timestamp: run_started.clone(),
                author: Author::Assistant,
                text: "after oversized".to_owned(),
                expanded_text: None,
                source: None,
            },
        );
        rec.session.status = SessionStatus::Idle;
        inner.finish_body_sequence_commits();
        persist_state(fixture.state.persistence_path.as_ref(), &inner).unwrap();
        let watermark = inner.last_mutation_stamp;
        inner.trim_persisted_session_tails(watermark, std::slice::from_ref(&fixture.owner));
        assert_eq!(inner.sessions[idx].message_start_index, 0);
        assert!(inner.cold_transcripts.is_candidate(&fixture.owner));
    }

    // Remove the failed run inside the late-sight window: card ref stays for
    // dedupe, and byte eviction moves the original card Cold.
    fs::remove_dir_all(&flaky_dir).unwrap();
    fixture.refresh_at(scan_now, &[]);
    assert!(fixture.card_ref(run_id).is_some());
    {
        let mut inner = fixture.state.inner.lock().unwrap();
        let watermark = inner.last_mutation_stamp;
        drop(inner.trim_cold_transcript_candidates(watermark));
        let idx = inner.find_session_index(&fixture.owner).unwrap();
        assert!(
            inner.sessions[idx].message_start_index > 0,
            "disappeared failed run should allow byte eviction of the oversized prefix"
        );
    }

    // Re-index the failed run with readable diagnostics: rescan hydrates the
    // byte-evicted window, attaches the excerpt to the original card without
    // creating a duplicate, and paged history reflects the recovered excerpt.
    fixture.write(
        run_id,
        fixture.request(&run_started),
        Some(failed_with("recovered excerpt after return", false)),
    );
    fixture.refresh_at(scan_now, &[]);
    assert!(
        fixture
            .card_ref(run_id)
            .unwrap()
            .failure_detail_version
            .is_some()
    );
    let history = fixture
        .state
        .get_session_history(&fixture.owner, None, None, None, Some(0), true, 64)
        .unwrap();
    let test_run_cards: Vec<_> = history
        .messages
        .iter()
        .filter_map(|message| match message {
            Message::TestRun { id, run, .. } if run.run_id == run_id => Some((id, run)),
            _ => None,
        })
        .collect();
    assert_eq!(
        test_run_cards.len(),
        1,
        "returning failed run must update the original card without creating a duplicate"
    );
    assert_eq!(test_run_cards[0].0, &original_card_id);
    assert!(
        test_run_cards[0]
            .1
            .failure
            .as_ref()
            .is_some_and(|failure| failure.excerpt.contains("recovered excerpt after return")),
        "returning failed run must attach its readable excerpt to the original card"
    );

    // Off-lock trim race: remove the run (releasing the hold and enrolling the
    // over-budget owner as a trim candidate, WITHOUT trimming yet), re-index it
    // with new diagnostics, and attempt a byte trim right at the off-lock
    // `TEST_RUN_PROJECTION_PREPARED` boundary. The scan must pin the resident
    // owner before reading excerpts so the trim cannot evict the card mid-scan.
    fs::remove_dir_all(&flaky_dir).unwrap();
    fixture.refresh_at(scan_now, &[]);
    fixture.write(
        run_id,
        fixture.request(&run_started),
        Some(failed_with("raced off-lock excerpt", false)),
    );
    let state_for_hook = fixture.state.clone();
    let owner_for_hook = fixture.owner.clone();
    let hook_ran = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let hook_ran_clone = hook_ran.clone();
    TEST_RUN_PROJECTION_PREPARED.with(|slot| {
        *slot.borrow_mut() = Some(Box::new(move || {
            hook_ran_clone.store(true, std::sync::atomic::Ordering::SeqCst);
            let mut inner = state_for_hook.inner.lock().unwrap();
            let watermark = inner.last_mutation_stamp;
            drop(inner.trim_cold_transcript_candidates(watermark));
            let idx = inner.find_session_index(&owner_for_hook).unwrap();
            assert_eq!(
                inner.sessions[idx].message_start_index, 0,
                "pinned owner must not be byte-evicted while the scan is off-lock"
            );
        }));
    });
    fixture.refresh_at(scan_now, &[]);
    assert!(
        hook_ran.load(std::sync::atomic::Ordering::SeqCst),
        "TEST_RUN_PROJECTION_PREPARED hook must run"
    );
    assert!(
        fixture
            .card(run_id)
            .failure
            .as_ref()
            .is_some_and(|failure| failure.excerpt.contains("raced off-lock excerpt")),
        "raced off-lock trim must not prevent the excerpt update from landing"
    );

    // Hydration conflict retry + compaction hold: trim the owner Cold while
    // `entries` already carries the published digest, clear the card's
    // recorded digest, and inject a real mutation_stamp conflict between
    // reading the SQLite window and installing it. The scan must:
    //   1. keep `run_id` in `excerpt_hydration_retry_run_ids`,
    //   2. hold compaction eligibility even though `card.terminal == true`,
    //   3. mark `last_scan_pending_card_work.immediate = true`, and
    //   4. on the very next rescan, retry hydration automatically, attach the
    //      excerpt, clear the retry hold, and restore compaction eligibility.
    {
        let mut inner = fixture.state.inner.lock().unwrap();
        inner.finish_body_sequence_commits();
        persist_state(fixture.state.persistence_path.as_ref(), &inner).unwrap();
        let watermark = inner.last_mutation_stamp;
        inner.trim_persisted_session_tails(watermark, std::slice::from_ref(&fixture.owner));
        let idx = inner.find_session_index(&fixture.owner).unwrap();
        assert!(
            inner.sessions[idx].message_start_index > 0,
            "completed failed card should byte-evict once its excerpt is recorded"
        );
        inner
            .test_run_cards
            .get_mut(run_id)
            .unwrap()
            .failure_detail_version = None;
    }
    // Rewrite results.json with a new digest so a fresh scan attempts
    // hydration, and bump `mutation_stamp` right before window installation to
    // exercise the real `Err(conflict)` branch in `finish_cold_session_window_hydration`.
    fixture.write(
        run_id,
        fixture.request(&run_started),
        Some(failed_with("retried after hydration conflict", false)),
    );
    let conflict_state = fixture.state.clone();
    let conflict_owner = fixture.owner.clone();
    let conflict_fired = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let conflict_fired_clone = conflict_fired.clone();
    crate::cold_transcript::TEST_BEFORE_INSTALL_COLD_WINDOW.with(|slot| {
        *slot.borrow_mut() = Some(Box::new(move || {
            conflict_fired_clone.store(true, std::sync::atomic::Ordering::SeqCst);
            let mut inner = conflict_state.inner.lock().unwrap();
            let idx = inner.find_session_index(&conflict_owner).unwrap();
            inner.sessions[idx].mutation_stamp += 1;
        }));
    });
    fixture.refresh_at(scan_now, &[]);
    assert!(
        conflict_fired.load(std::sync::atomic::Ordering::SeqCst),
        "TEST_BEFORE_INSTALL_COLD_WINDOW hook must fire during hydration"
    );
    {
        let inner = fixture.state.inner.lock().unwrap();
        assert!(
            inner
                .test_runs
                .excerpt_hydration_retry_run_ids
                .contains_key(run_id),
            "hydration conflict must record a per-run retry hold"
        );
        assert!(
            inner.test_runs.last_scan_pending_card_work.immediate,
            "hydration conflict must schedule an immediate retry scan"
        );
        let mut summary = inner
            .test_runs
            .entries
            .with_run_id(run_id)
            .next()
            .expect("indexed failed run")
            .summary
            .clone();
        summary.registration.restart_would_void_evidence = Some(false);
        assert!(
            !test_run_compaction_eligible(&inner, &summary),
            "pending excerpt hydration retry must block compaction even when card.terminal is true"
        );
    }
    assert!(
        fixture
            .card_ref(run_id)
            .unwrap()
            .failure_detail_version
            .is_none(),
        "conflicted scan must leave failure_detail_version unrecorded"
    );

    // Next scan (with no disk change and no manual flag override) retries
    // hydration automatically, lands the excerpt, clears the retry hold, and
    // releases compaction eligibility.
    fixture.refresh_at(scan_now, &[]);
    assert!(
        fixture
            .card_ref(run_id)
            .unwrap()
            .failure_detail_version
            .is_some(),
        "automatic retry scan must hydrate and record the failure digest"
    );
    assert!(
        fixture
            .card(run_id)
            .failure
            .as_ref()
            .is_some_and(|failure| failure.excerpt.contains("retried after hydration conflict")),
        "automatic retry scan must attach the readable excerpt"
    );
    {
        let inner = fixture.state.inner.lock().unwrap();
        assert!(
            !inner
                .test_runs
                .excerpt_hydration_retry_run_ids
                .contains_key(run_id),
            "settled retry must clear the per-run hydration hold"
        );
        let mut summary = inner
            .test_runs
            .entries
            .with_run_id(run_id)
            .next()
            .expect("indexed failed run")
            .summary
            .clone();
        summary.registration.restart_would_void_evidence = Some(false);
        assert!(
            test_run_compaction_eligible(&inner, &summary),
            "compaction eligibility must resume once the retry hold clears"
        );
    }
}

#[test]
fn settled_resident_orphan_card_releases_byte_budget_hold_and_wakes_recheck() {
    let mut fixture = CardFixture::new("orphan-byte-hold");
    let t0 = chrono::DateTime::parse_from_rfc3339("2026-12-16T06:00:00Z")
        .unwrap()
        .with_timezone(&chrono::Utc);
    let scan_now = t0 + chrono::TimeDelta::seconds(30);
    let run_started = iso(t0);
    {
        let mut inner = fixture.state.inner.lock().unwrap();
        inner.test_run_cards_epoch = Some(iso(t0 - chrono::TimeDelta::minutes(5)));
    }
    let (persist_tx, persist_rx) = std::sync::mpsc::channel::<PersistRequest>();
    fixture.state.persist_tx = persist_tx;
    let run_id = "test-orphan-byte-hold";
    let run_dir = fixture.write(
        run_id,
        fixture.request(&run_started),
        Some(running(7, "rust-tests")),
    );
    fixture.refresh_at(scan_now, &[7]);
    let original_card_id = fixture.card_ref(run_id).unwrap().message_id.clone();
    assert!(!fixture.card_ref(run_id).unwrap().terminal);

    // Append >2 MiB after the live Running card, mark owner Idle, persist and
    // trim: while the run is live, the Running card holds the resident window.
    {
        let mut inner = fixture.state.inner.lock().unwrap();
        let idx = inner.find_session_index(&fixture.owner).unwrap();
        let rec = inner.session_mut_by_index(idx).unwrap();
        push_message_on_record(
            rec,
            Message::Command {
                id: "orphan-oversized".to_owned(),
                timestamp: run_started.clone(),
                author: Author::Assistant,
                command: "cargo test".to_owned(),
                command_language: Some("bash".to_owned()),
                output: "O".repeat(SESSION_IN_MEMORY_MESSAGE_MAX_BYTES + 64),
                output_language: Some("text".to_owned()),
                status: CommandStatus::Success,
            },
        );
        push_message_on_record(
            rec,
            Message::Text {
                attachments: Vec::new(),
                id: "orphan-tail".to_owned(),
                timestamp: run_started.clone(),
                author: Author::Assistant,
                text: "after orphan card".to_owned(),
                expanded_text: None,
                source: None,
            },
        );
        rec.session.status = SessionStatus::Idle;
        inner.finish_body_sequence_commits();
        persist_state(fixture.state.persistence_path.as_ref(), &inner).unwrap();
        let watermark = inner.last_mutation_stamp;
        inner.trim_persisted_session_tails(watermark, std::slice::from_ref(&fixture.owner));
        assert_eq!(inner.sessions[idx].message_start_index, 0);
        assert!(inner.cold_transcripts.is_candidate(&fixture.owner));
    }

    // Remove the running run directory so the card settles to Unknown(NotIndexed)
    // while keeping `terminal == false`: once durable, the settled orphan must
    // release the runtime byte-budget hold.
    fs::remove_dir_all(&run_dir).unwrap();
    fixture.refresh_at(scan_now, &[]);
    assert!(!fixture.card_ref(run_id).unwrap().terminal);
    assert_eq!(fixture.card(run_id).state, TestRunState::Unknown);

    // Verify the pure `released_owners` persistence wake directly when settling
    // an already-`Unknown(NotIndexed)` orphan produces zero card deltas.
    {
        let mut inner = fixture.state.inner.lock().unwrap();
        inner.test_runs.clear_settled_orphan_cards();
        inner.test_runs.card_sync_initialized = false;
        while persist_rx.try_recv().is_ok() {}
        let emitted_card_deltas = std::cell::Cell::new(0usize);
        fixture.state.sync_test_run_cards_at_locked(
            &mut inner,
            &[],
            &HashSet::new(),
            &HashMap::new(),
            scan_now,
            &|_, _| emitted_card_deltas.set(emitted_card_deltas.get() + 1),
        );
        assert_eq!(
            emitted_card_deltas.get(),
            0,
            "no card delta when already Unknown(NotIndexed)"
        );
        assert!(
            matches!(persist_rx.try_recv(), Ok(PersistRequest::Delta)),
            "settling an unindexed orphan with zero card deltas must still wake persistence via released_owners"
        );
    }

    {
        let mut inner = fixture.state.inner.lock().unwrap();
        inner.finish_body_sequence_commits();
        persist_state(fixture.state.persistence_path.as_ref(), &inner).unwrap();
        let watermark = inner.last_mutation_stamp;
        drop(inner.trim_cold_transcript_candidates(watermark));
        let idx = inner.find_session_index(&fixture.owner).unwrap();
        let record = &inner.sessions[idx];
        assert!(
            record.message_start_index > 0,
            "settled Unknown(NotIndexed) orphan must not hold newer output above the 2 MiB budget"
        );
        assert!(record.resident_message_bytes.total_bytes() <= SESSION_IN_MEMORY_MESSAGE_MAX_BYTES);
    }

    // Restore the same run directory with Passed results after byte eviction:
    // rescan must hydrate the byte-evicted window, update the original card in
    // place to Passed (no duplicate), set `terminal == true`, and restore
    // compaction eligibility.
    let mut passed_results = passed();
    passed_results["runId"] = json!(run_id);
    fixture.write(run_id, fixture.request(&run_started), Some(passed_results));
    fixture.refresh_at(scan_now, &[]);
    assert!(
        fixture.card_ref(run_id).unwrap().terminal,
        "returning Passed run must hydrate its byte-evicted orphan card and mark it terminal"
    );
    let history = fixture
        .state
        .get_session_history(&fixture.owner, None, None, None, Some(0), true, 64)
        .unwrap();
    let matching_cards: Vec<_> = history
        .messages
        .iter()
        .filter_map(|message| match message {
            Message::TestRun { id, run, .. } if run.run_id == run_id => Some((id, run)),
            _ => None,
        })
        .collect();
    assert_eq!(
        matching_cards.len(),
        1,
        "returning Passed run must update the original card without creating a duplicate"
    );
    assert_eq!(matching_cards[0].0, &original_card_id);
    assert_eq!(matching_cards[0].1.state, TestRunState::Passed);
    {
        let inner = fixture.state.inner.lock().unwrap();
        let mut summary = inner
            .test_runs
            .entries
            .with_run_id(run_id)
            .next()
            .expect("indexed returned passed run")
            .summary
            .clone();
        summary.registration.restart_would_void_evidence = Some(false);
        assert!(
            test_run_compaction_eligible(&inner, &summary),
            "returning Passed run must become compaction-eligible once its original card reaches Passed"
        );
    }
}

#[test]
fn failed_card_older_than_tail_in_byte_trimmed_owner_does_not_loop_hydration() {
    let fixture = CardFixture::new("older-tail-no-loop");
    let t0 = chrono::DateTime::parse_from_rfc3339("2026-12-16T06:00:00Z")
        .unwrap()
        .with_timezone(&chrono::Utc);
    let scan_now = t0 + chrono::TimeDelta::seconds(30);
    let run_started = iso(t0);
    {
        let mut inner = fixture.state.inner.lock().unwrap();
        inner.test_run_cards_epoch = Some(iso(t0 - chrono::TimeDelta::minutes(5)));
    }
    let run_id = "test-older-than-64-failed";
    fixture.write(
        run_id,
        fixture.request(&run_started),
        Some(running(7, "rust-tests")),
    );
    fixture.refresh_at(scan_now, &[7]);
    assert!(!fixture.card_ref(run_id).unwrap().terminal);

    // Push 64 newer messages (including an oversized >2 MiB body) so the
    // card at position 0 lies strictly outside the 64-message SQLite tail AND
    // the owner is byte-trimmed well below 64 resident messages.
    let trimmed_start_index = {
        let mut inner = fixture.state.inner.lock().unwrap();
        let idx = inner.find_session_index(&fixture.owner).unwrap();
        let rec = inner.session_mut_by_index(idx).unwrap();
        for i in 0..(SESSION_IN_MEMORY_MESSAGE_LIMIT - 2) {
            push_message_on_record(
                rec,
                Message::Text {
                    attachments: Vec::new(),
                    id: format!("older-filler-{i}"),
                    timestamp: run_started.clone(),
                    author: Author::Assistant,
                    text: "small".to_owned(),
                    expanded_text: None,
                    source: None,
                },
            );
        }
        push_message_on_record(
            rec,
            Message::Command {
                id: "older-oversized".to_owned(),
                timestamp: run_started.clone(),
                author: Author::Assistant,
                command: "cargo test".to_owned(),
                command_language: Some("bash".to_owned()),
                output: "X".repeat(SESSION_IN_MEMORY_MESSAGE_MAX_BYTES + 64),
                output_language: Some("text".to_owned()),
                status: CommandStatus::Success,
            },
        );
        push_message_on_record(
            rec,
            Message::Text {
                attachments: Vec::new(),
                id: "older-tail".to_owned(),
                timestamp: run_started.clone(),
                author: Author::Assistant,
                text: "small-tail".to_owned(),
                expanded_text: None,
                source: None,
            },
        );
        rec.session.status = SessionStatus::Idle;
        inner.finish_body_sequence_commits();
        persist_state(fixture.state.persistence_path.as_ref(), &inner).unwrap();
        let watermark = inner.last_mutation_stamp;
        inner.trim_persisted_session_tails(watermark, std::slice::from_ref(&fixture.owner));
        let rec = &inner.sessions[idx];
        assert!(
            rec.session.messages.len() < SESSION_IN_MEMORY_MESSAGE_LIMIT,
            "owner must be byte-trimmed below 64 resident messages"
        );
        assert!(
            rec.message_start_index > 1,
            "card at position 0 must lie beyond the 64-message tail"
        );
        rec.message_start_index
    };

    // Fail the run on disk. Rescan 1 may inspect the 64-message SQLite tail at
    // most once, must NOT install it (leaving `message_start_index` unchanged),
    // and must record the proven beyond-tail miss.
    fixture.write(
        run_id,
        fixture.request(&run_started),
        Some(failed_with("failure beyond 64 tail", false)),
    );
    crate::cold_transcript::TEST_COLD_WINDOW_READS.with(|c| c.set(0));
    fixture.refresh_at(scan_now, &[]);
    let reads_after_first = crate::cold_transcript::TEST_COLD_WINDOW_READS.with(|c| c.get());
    assert_eq!(
        reads_after_first, 1,
        "first scan may inspect the 64-message SQLite tail once to prove the card is beyond it"
    );
    {
        let mut inner = fixture.state.inner.lock().unwrap();
        let idx = inner.find_session_index(&fixture.owner).unwrap();
        assert_eq!(
            inner.sessions[idx].message_start_index, trimmed_start_index,
            "a proven out-of-tail miss must not install the 64-message tail or shift message_start_index"
        );
        assert!(
            inner.test_runs.cold_card_beyond_tail.contains_key(run_id),
            "proven out-of-tail miss must be cached"
        );
        // Explicit trim between rescans must be a no-op.
        let watermark = inner.last_mutation_stamp;
        drop(inner.trim_cold_transcript_candidates(watermark));
        assert_eq!(inner.sessions[idx].message_start_index, trimmed_start_index);
    }

    // Rescan 2 (unchanged incremental `"active"` tick): must take the
    // fast-commit path with zero SQLite reads and zero full projections.
    let scan_instant = std::time::Instant::now();
    crate::cold_transcript::TEST_COLD_WINDOW_READS.with(|c| c.set(0));
    TEST_RUN_PROJECTION_SKIPPED_FAST.with(|c| c.set(0));
    TEST_RUN_PROJECTION_BUILDS.with(|c| c.set(0));
    fixture
        .state
        .refresh_test_runs_from_with_liveness_and_clock("active", &|_, _| false, &|| scan_instant);
    assert_eq!(
        crate::cold_transcript::TEST_COLD_WINDOW_READS.with(|c| c.get()),
        0,
        "unchanged rescan must perform zero cold-window SQLite reads"
    );
    assert_eq!(
        TEST_RUN_PROJECTION_SKIPPED_FAST.with(|c| c.get()),
        1,
        "unchanged rescan must take fast commit rather than looping full projections"
    );
    assert_eq!(
        TEST_RUN_PROJECTION_BUILDS.with(|c| c.get()),
        0,
        "unchanged rescan must perform zero full projections"
    );

    // Rescan 3 (even when forced into a full projection via `"direct"`):
    // cached beyond-tail miss must still perform zero SQLite reads and leave
    // `message_start_index` unchanged.
    crate::cold_transcript::TEST_COLD_WINDOW_READS.with(|c| c.set(0));
    fixture.refresh_at(scan_now, &[]);
    assert_eq!(
        crate::cold_transcript::TEST_COLD_WINDOW_READS.with(|c| c.get()),
        0,
        "forced full projection must still skip SQLite reads for a proven beyond-tail card"
    );
    let inner = fixture.state.inner.lock().unwrap();
    let idx = inner.find_session_index(&fixture.owner).unwrap();
    assert_eq!(inner.sessions[idx].message_start_index, trimmed_start_index);
}

#[test]
fn byte_evicted_passed_card_updates_on_unreadable_results_transition() {
    // Part 1: an uncompacted Passed card inside the newest 64 messages is
    // evicted by bytes. When results.json becomes unreadable past read grace,
    // rescan hydrates the original card, transitions it to Unknown
    // (resultsUnreadable), clears `card.terminal`, and paged history shows the
    // updated card with the original message ID and no duplicate.
    let fixture = CardFixture::new("passed-unreadable-in-tail");
    let t0 = chrono::DateTime::parse_from_rfc3339("2026-12-16T06:00:00Z")
        .unwrap()
        .with_timezone(&chrono::Utc);
    let scan_now = t0 + chrono::TimeDelta::seconds(30);
    let run_started = iso(t0);
    {
        let mut inner = fixture.state.inner.lock().unwrap();
        inner.test_run_cards_epoch = Some(iso(t0 - chrono::TimeDelta::minutes(5)));
    }
    let run_id = "test-passed-unreadable-in-tail";
    let run_dir = fixture.write(run_id, fixture.request(&run_started), Some(passed()));
    fixture.refresh_at(scan_now, &[]);
    let original_card_id = fixture.card_ref(run_id).unwrap().message_id.clone();
    assert!(fixture.card_ref(run_id).unwrap().terminal);
    assert_eq!(fixture.card(run_id).state, TestRunState::Passed);

    // Push later durable output crossing 2 MiB while staying inside 64 messages
    // so byte trimming evicts the Passed card.
    {
        let mut inner = fixture.state.inner.lock().unwrap();
        let idx = inner.find_session_index(&fixture.owner).unwrap();
        let rec = inner.session_mut_by_index(idx).unwrap();
        push_message_on_record(
            rec,
            Message::Command {
                id: "passed-oversized".to_owned(),
                timestamp: run_started.clone(),
                author: Author::Assistant,
                command: "cargo test".to_owned(),
                command_language: Some("bash".to_owned()),
                output: "P".repeat(SESSION_IN_MEMORY_MESSAGE_MAX_BYTES + 64),
                output_language: Some("text".to_owned()),
                status: CommandStatus::Success,
            },
        );
        push_message_on_record(
            rec,
            Message::Text {
                attachments: Vec::new(),
                id: "passed-tail".to_owned(),
                timestamp: run_started.clone(),
                author: Author::Assistant,
                text: "small-tail".to_owned(),
                expanded_text: None,
                source: None,
            },
        );
        rec.session.status = SessionStatus::Idle;
        inner.finish_body_sequence_commits();
        persist_state(fixture.state.persistence_path.as_ref(), &inner).unwrap();
        let watermark = inner.last_mutation_stamp;
        inner.trim_persisted_session_tails(watermark, std::slice::from_ref(&fixture.owner));
        let rec = &inner.sessions[idx];
        assert!(
            rec.message_start_index > 0
                && rec.session.messages.len() < SESSION_IN_MEMORY_MESSAGE_LIMIT,
            "Passed card must be evicted by bytes within the 64-message tail"
        );
    }

    // Corrupt results.json and rescan twice (first scan exercises read grace,
    // second scan publishes Unknown(ResultsUnreadable)).
    fs::write(run_dir.join("results.json"), "{ corrupted").unwrap();
    fixture.refresh_at(scan_now, &[]);
    fixture.refresh_at(scan_now, &[]);

    let summary = fixture
        .state
        .test_run_summaries(None)
        .into_iter()
        .find(|run| run.run_id == run_id)
        .expect("indexed run");
    assert_eq!(summary.state, TestRunState::Unknown);
    assert_eq!(
        summary.unknown_reason,
        Some(TestRunUnknownReason::ResultsUnreadable)
    );
    assert!(
        !fixture.card_ref(run_id).unwrap().terminal,
        "card ref must clear terminal after transitioning from Passed to Unknown"
    );
    let history = fixture
        .state
        .get_session_history(&fixture.owner, None, None, None, Some(0), true, 64)
        .unwrap();
    let cards: Vec<_> = history
        .messages
        .iter()
        .filter_map(|message| match message {
            Message::TestRun { id, run, .. } if run.run_id == run_id => Some((id, run)),
            _ => None,
        })
        .collect();
    assert_eq!(
        cards.len(),
        1,
        "transition must update original card in place without creating a duplicate"
    );
    assert_eq!(cards[0].0, &original_card_id);
    assert_eq!(cards[0].1.state, TestRunState::Unknown);
    assert_eq!(
        cards[0].1.unknown_reason,
        Some(TestRunCardUnknownReason::ResultsUnreadable)
    );

    // Part 2: a Passed card older than the newest 64 messages stays on the
    // proven-miss path without disturbing message_start_index or looping reads.
    let older_fixture = CardFixture::new("passed-unreadable-older-than-64");
    {
        let mut inner = older_fixture.state.inner.lock().unwrap();
        inner.test_run_cards_epoch = Some(iso(t0 - chrono::TimeDelta::minutes(5)));
    }
    let older_run_id = "test-passed-unreadable-older";
    let older_dir = older_fixture.write(
        older_run_id,
        older_fixture.request(&run_started),
        Some(passed()),
    );
    older_fixture.refresh_at(scan_now, &[]);
    let trimmed_start_index = {
        let mut inner = older_fixture.state.inner.lock().unwrap();
        let idx = inner.find_session_index(&older_fixture.owner).unwrap();
        let rec = inner.session_mut_by_index(idx).unwrap();
        for i in 0..(SESSION_IN_MEMORY_MESSAGE_LIMIT - 2) {
            push_message_on_record(
                rec,
                Message::Text {
                    attachments: Vec::new(),
                    id: format!("older-passed-filler-{i}"),
                    timestamp: run_started.clone(),
                    author: Author::Assistant,
                    text: "small".to_owned(),
                    expanded_text: None,
                    source: None,
                },
            );
        }
        push_message_on_record(
            rec,
            Message::Command {
                id: "older-passed-oversized".to_owned(),
                timestamp: run_started.clone(),
                author: Author::Assistant,
                command: "cargo test".to_owned(),
                command_language: Some("bash".to_owned()),
                output: "Q".repeat(SESSION_IN_MEMORY_MESSAGE_MAX_BYTES + 64),
                output_language: Some("text".to_owned()),
                status: CommandStatus::Success,
            },
        );
        push_message_on_record(
            rec,
            Message::Text {
                attachments: Vec::new(),
                id: "older-passed-tail".to_owned(),
                timestamp: run_started.clone(),
                author: Author::Assistant,
                text: "small-tail".to_owned(),
                expanded_text: None,
                source: None,
            },
        );
        rec.session.status = SessionStatus::Idle;
        inner.finish_body_sequence_commits();
        persist_state(older_fixture.state.persistence_path.as_ref(), &inner).unwrap();
        let watermark = inner.last_mutation_stamp;
        inner.trim_persisted_session_tails(watermark, std::slice::from_ref(&older_fixture.owner));
        inner.sessions[idx].message_start_index
    };
    fs::write(older_dir.join("results.json"), "{ corrupted").unwrap();
    older_fixture.refresh_at(scan_now, &[]);
    crate::cold_transcript::TEST_COLD_WINDOW_READS.with(|c| c.set(0));
    older_fixture.refresh_at(scan_now, &[]);
    assert_eq!(
        crate::cold_transcript::TEST_COLD_WINDOW_READS.with(|c| c.get()),
        1,
        "transition of an older-than-64 Passed card may probe the tail at most once"
    );
    {
        let inner = older_fixture.state.inner.lock().unwrap();
        let idx = inner.find_session_index(&older_fixture.owner).unwrap();
        assert_eq!(
            inner.sessions[idx].message_start_index, trimmed_start_index,
            "proven beyond-tail miss must leave message_start_index unchanged"
        );
        assert!(
            inner
                .test_runs
                .cold_card_beyond_tail
                .contains_key(older_run_id),
            "proven beyond-tail miss must be cached"
        );
    }
    crate::cold_transcript::TEST_COLD_WINDOW_READS.with(|c| c.set(0));
    older_fixture.refresh_at(scan_now, &[]);
    assert_eq!(
        crate::cold_transcript::TEST_COLD_WINDOW_READS.with(|c| c.get()),
        0,
        "subsequent rescan must perform zero SQLite reads for the cached beyond-tail miss"
    );

    // Removing the run and expiring its terminal card removes the cached
    // beyond-tail entry via `note_card_removed` in O(1) without scanning.
    fs::remove_dir_all(&older_dir).unwrap();
    older_fixture.refresh_at(
        scan_now + TEST_RUN_CARD_LATE_SIGHT_WINDOW + chrono::TimeDelta::seconds(1),
        &[],
    );
    let inner = older_fixture.state.inner.lock().unwrap();
    assert!(
        !inner
            .test_runs
            .cold_card_beyond_tail
            .contains_key(older_run_id),
        "removing a card must evict its beyond-tail miss entry immediately"
    );
}

#[test]
fn returning_failed_card_without_excerpt_updates_when_returning_as_passed() {
    let fixture = CardFixture::new("failed-no-excerpt-returns-passed");
    let t0 = chrono::DateTime::parse_from_rfc3339("2026-12-16T06:00:00Z")
        .unwrap()
        .with_timezone(&chrono::Utc);
    let scan_now = t0 + chrono::TimeDelta::seconds(30);
    let run_started = iso(t0);
    {
        let mut inner = fixture.state.inner.lock().unwrap();
        inner.test_run_cards_epoch = Some(iso(t0 - chrono::TimeDelta::minutes(5)));
    }
    let run_id = "test-failed-returns-passed";
    let run_dir = fixture.write(
        run_id,
        fixture.request(&run_started),
        Some(failed_with("initial failure", false)),
    );
    // Simulate a Failed card created when excerpt read was unavailable
    // (`terminal == true`, `failure_detail_version == None`), then removed and
    // byte-evicted while still inside the newest 64 messages.
    fixture.refresh_at(scan_now, &[]);
    let original_card_id = fixture.card_ref(run_id).unwrap().message_id.clone();
    {
        let mut inner = fixture.state.inner.lock().unwrap();
        inner
            .test_run_cards
            .get_mut(run_id)
            .unwrap()
            .failure_detail_version = None;
        let idx = inner.find_session_index(&fixture.owner).unwrap();
        let rec = inner.session_mut_by_index(idx).unwrap();
        push_message_on_record(
            rec,
            Message::Command {
                id: "failed-ret-oversized".to_owned(),
                timestamp: run_started.clone(),
                author: Author::Assistant,
                command: "cargo test".to_owned(),
                command_language: Some("bash".to_owned()),
                output: "R".repeat(SESSION_IN_MEMORY_MESSAGE_MAX_BYTES + 64),
                output_language: Some("text".to_owned()),
                status: CommandStatus::Success,
            },
        );
        push_message_on_record(
            rec,
            Message::Text {
                attachments: Vec::new(),
                id: "failed-ret-tail".to_owned(),
                timestamp: run_started.clone(),
                author: Author::Assistant,
                text: "small-tail".to_owned(),
                expanded_text: None,
                source: None,
            },
        );
        rec.session.status = SessionStatus::Idle;
        inner.finish_body_sequence_commits();
        persist_state(fixture.state.persistence_path.as_ref(), &inner).unwrap();
    }
    fs::remove_dir_all(&run_dir).unwrap();
    fixture.refresh_at(scan_now, &[]);
    {
        let mut inner = fixture.state.inner.lock().unwrap();
        let watermark = inner.last_mutation_stamp;
        inner.trim_persisted_session_tails(watermark, std::slice::from_ref(&fixture.owner));
        let idx = inner.find_session_index(&fixture.owner).unwrap();
        assert!(
            inner.sessions[idx].message_start_index > 0,
            "disappeared failed card without excerpt should be byte-evicted"
        );
    }

    // Return the same run directory with Passed results: missing prior entry
    // must reconcile the original in-tail card from Failed to Passed.
    fixture.write(run_id, fixture.request(&run_started), Some(passed()));
    fixture.refresh_at(scan_now, &[]);

    let history = fixture
        .state
        .get_session_history(&fixture.owner, None, None, None, Some(0), true, 64)
        .unwrap();
    let cards: Vec<_> = history
        .messages
        .iter()
        .filter_map(|message| match message {
            Message::TestRun { id, run, .. } if run.run_id == run_id => Some((id, run)),
            _ => None,
        })
        .collect();
    assert_eq!(cards.len(), 1);
    assert_eq!(cards[0].0, &original_card_id);
    assert_eq!(
        cards[0].1.state,
        TestRunState::Passed,
        "returning Passed run must update the byte-evicted Failed card in place"
    );
}

#[test]
fn transient_history_read_error_retries_card_hydration_and_holds_compaction() {
    let mut fixture = CardFixture::new("transient-history-error-retry");
    let (persist_tx, _persist_rx) = mpsc::channel::<PersistRequest>();
    fixture.state.persist_tx = persist_tx;
    let t0 = chrono::DateTime::parse_from_rfc3339("2026-12-16T06:00:00Z")
        .unwrap()
        .with_timezone(&chrono::Utc);
    let scan_now = t0 + chrono::TimeDelta::seconds(30);
    let run_started = iso(t0);
    {
        let mut inner = fixture.state.inner.lock().unwrap();
        inner.test_run_cards_epoch = Some(iso(t0 - chrono::TimeDelta::minutes(5)));
    }
    let run_id = "test-transient-500-retry";
    let run_dir = fixture.write(run_id, fixture.request(&run_started), Some(passed()));
    fixture.refresh_at(scan_now, &[]);
    let original_card_id = fixture.card_ref(run_id).unwrap().message_id.clone();
    {
        let mut inner = fixture.state.inner.lock().unwrap();
        let idx = inner.find_session_index(&fixture.owner).unwrap();
        let rec = inner.session_mut_by_index(idx).unwrap();
        push_message_on_record(
            rec,
            Message::Command {
                id: "transient-oversized".to_owned(),
                timestamp: run_started.clone(),
                author: Author::Assistant,
                command: "cargo test".to_owned(),
                command_language: Some("bash".to_owned()),
                output: "T".repeat(SESSION_IN_MEMORY_MESSAGE_MAX_BYTES + 64),
                output_language: Some("text".to_owned()),
                status: CommandStatus::Success,
            },
        );
        push_message_on_record(
            rec,
            Message::Text {
                attachments: Vec::new(),
                id: "transient-tail".to_owned(),
                timestamp: run_started.clone(),
                author: Author::Assistant,
                text: "small-tail".to_owned(),
                expanded_text: None,
                source: None,
            },
        );
        rec.session.status = SessionStatus::Idle;
        inner.finish_body_sequence_commits();
        persist_state(fixture.state.persistence_path.as_ref(), &inner).unwrap();
        let watermark = inner.last_mutation_stamp;
        inner.trim_persisted_session_tails(watermark, std::slice::from_ref(&fixture.owner));
        assert!(inner.sessions[idx].message_start_index > 0);
    }

    // First scan with corrupted results exercises read grace; before the second
    // scan (which publishes Unknown(ResultsUnreadable)), point persistence_path
    // at a directory so `read_local_session_tail_window` fails with HTTP 500.
    fs::write(run_dir.join("results.json"), "{ corrupted").unwrap();
    fixture.refresh_at(scan_now, &[]);

    let real_persistence_path = fixture.state.persistence_path.clone();
    let bad_db_dir = TestTempRoot::create("termal-cards-transient-history-err");
    fixture.state.persistence_path = Arc::new(bad_db_dir.to_path_buf());
    fixture.refresh_at(scan_now, &[]);

    let expected_retry_at = scan_now + crate::test_run::TEST_RUN_CARD_HYDRATION_ERROR_RETRY_DELAY;
    {
        let inner = fixture.state.inner.lock().unwrap();
        assert_eq!(
            inner.test_runs.excerpt_hydration_retry_run_ids.get(run_id),
            Some(&Some(expected_retry_at)),
            "transient 5xx history read error must schedule a delayed hydration retry"
        );
        assert!(
            !inner.test_runs.last_scan_pending_card_work.immediate,
            "delayed 5xx retry must not spin immediately"
        );
        assert!(
            !inner
                .test_runs
                .last_scan_pending_card_work
                .is_due(expected_retry_at - chrono::TimeDelta::seconds(1)),
            "delayed retry must not be due before its backoff expires"
        );
        assert!(
            inner
                .test_runs
                .last_scan_pending_card_work
                .is_due(expected_retry_at),
            "delayed retry must become due once its backoff expires"
        );
        let mut summary = inner
            .test_runs
            .entries
            .with_run_id(run_id)
            .next()
            .expect("indexed run")
            .summary
            .clone();
        summary.state = TestRunState::Passed;
        summary.ended_at = Some(run_started.clone());
        summary.registration.restart_would_void_evidence = Some(false);
        assert!(
            !test_run_compaction_eligible(&inner, &summary),
            "pending transient hydration retry must block compaction until settled"
        );
    }
    assert!(
        fixture.card_ref(run_id).unwrap().terminal,
        "card ref must stay stale while hydration failed"
    );

    // An intervening forced full scan BEFORE `expected_retry_at` must NOT
    // re-attempt the SQLite read or reset the retry deadline, and must keep
    // the compaction hold intact.
    crate::cold_transcript::TEST_COLD_WINDOW_READS.with(|c| c.set(0));
    fixture.refresh_at(scan_now + chrono::TimeDelta::seconds(2), &[]);
    assert_eq!(
        crate::cold_transcript::TEST_COLD_WINDOW_READS.with(|c| c.get()),
        0,
        "intervening forced full scan before backoff expiry must not retry SQLite hydration early"
    );
    {
        let inner = fixture.state.inner.lock().unwrap();
        assert_eq!(
            inner.test_runs.excerpt_hydration_retry_run_ids.get(run_id),
            Some(&Some(expected_retry_at)),
            "intervening forced full scan must preserve the original retry deadline"
        );
        let mut summary = inner
            .test_runs
            .entries
            .with_run_id(run_id)
            .next()
            .expect("indexed run")
            .summary
            .clone();
        summary.state = TestRunState::Passed;
        summary.ended_at = Some(run_started.clone());
        summary.registration.restart_would_void_evidence = Some(false);
        assert!(
            !test_run_compaction_eligible(&inner, &summary),
            "intervening forced full scan must preserve the compaction hold"
        );
    }

    // Restore SQLite path and run an unchanged rescan at `expected_retry_at`:
    // the scheduled retry must hydrate and update the original card to
    // Unknown(ResultsUnreadable) and clear the retry hold.
    fixture.state.persistence_path = real_persistence_path;
    fixture.refresh_at(expected_retry_at, &[]);
    assert!(
        !fixture.card_ref(run_id).unwrap().terminal,
        "delayed retry must update the original card once SQLite recovers"
    );
    {
        let inner = fixture.state.inner.lock().unwrap();
        assert!(
            !inner
                .test_runs
                .excerpt_hydration_retry_run_ids
                .contains_key(run_id),
            "successful delayed retry must clear the pending retry entry"
        );
    }
    let history = fixture
        .state
        .get_session_history(&fixture.owner, None, None, None, Some(0), true, 64)
        .unwrap();
    let cards: Vec<_> = history
        .messages
        .iter()
        .filter_map(|message| match message {
            Message::TestRun { id, run, .. } if run.run_id == run_id => Some((id, run)),
            _ => None,
        })
        .collect();
    assert_eq!(cards.len(), 1);
    assert_eq!(cards[0].0, &original_card_id);
    assert_eq!(cards[0].1.state, TestRunState::Unknown);
    assert_eq!(
        cards[0].1.unknown_reason,
        Some(TestRunCardUnknownReason::ResultsUnreadable)
    );

    // Part 2: a byte-evicted terminal card that transitions to Failed with an
    // unread excerpt digest must ALSO obey the transient 5xx backoff deadline
    // on intervening forced full scans even though `needs_failed_excerpt` stays
    // true until hydration succeeds.
    let failed_scan_now = expected_retry_at + chrono::TimeDelta::seconds(10);
    fixture.write(run_id, fixture.request(&run_started), Some(passed()));
    fixture.refresh_at(failed_scan_now, &[]);
    {
        let mut inner = fixture.state.inner.lock().unwrap();
        inner.finish_body_sequence_commits();
        persist_state(fixture.state.persistence_path.as_ref(), &inner).unwrap();
        let watermark = inner.last_mutation_stamp;
        inner.trim_persisted_session_tails(watermark, std::slice::from_ref(&fixture.owner));
        let idx = inner.find_session_index(&fixture.owner).unwrap();
        assert!(inner.sessions[idx].message_start_index > 0);
    }
    let real_persistence_path = fixture.state.persistence_path.clone();
    fixture.write(
        run_id,
        fixture.request(&run_started),
        Some(failed_with("backoff failed excerpt", false)),
    );
    fixture.state.persistence_path = Arc::new(bad_db_dir.to_path_buf());
    fixture.refresh_at(failed_scan_now, &[]);
    let failed_retry_at =
        failed_scan_now + crate::test_run::TEST_RUN_CARD_HYDRATION_ERROR_RETRY_DELAY;
    assert_eq!(
        fixture
            .state
            .inner
            .lock()
            .unwrap()
            .test_runs
            .excerpt_hydration_retry_run_ids
            .get(run_id),
        Some(&Some(failed_retry_at))
    );
    crate::cold_transcript::TEST_COLD_WINDOW_READS.with(|c| c.set(0));
    fixture.refresh_at(failed_scan_now + chrono::TimeDelta::seconds(2), &[]);
    assert_eq!(
        crate::cold_transcript::TEST_COLD_WINDOW_READS.with(|c| c.get()),
        0,
        "intervening forced full scan before backoff expiry must not retry Failed cold hydration early"
    );
    assert_eq!(
        fixture
            .state
            .inner
            .lock()
            .unwrap()
            .test_runs
            .excerpt_hydration_retry_run_ids
            .get(run_id),
        Some(&Some(failed_retry_at)),
        "intervening forced full scan for Failed card must keep the original backoff deadline"
    );
    fixture.state.persistence_path = real_persistence_path;
    fixture.refresh_at(failed_retry_at, &[]);
    assert!(
        fixture
            .card(run_id)
            .failure
            .as_ref()
            .is_some_and(|failure| failure.excerpt.contains("backoff failed excerpt")),
        "Failed card excerpt must land once backoff expires and SQLite recovers"
    );
    assert!(
        !fixture
            .state
            .inner
            .lock()
            .unwrap()
            .test_runs
            .excerpt_hydration_retry_run_ids
            .contains_key(run_id)
    );

    // Part 3: driving the Resident branch of `pin_and_hydrate_test_run_card_owners`
    // on an under-budget owner (clearing `failure_detail_version` to satisfy
    // `needs_failed_excerpt`) must acquire a protect-only pin whose release
    // neither enrolls the owner nor queues an extra `PersistRequest::Delta`.
    let mut quiet_fixture = CardFixture::new("resident-pin-protect-only");
    let (quiet_tx, quiet_rx) = mpsc::channel::<PersistRequest>();
    quiet_fixture.state.persist_tx = quiet_tx;
    let quiet_run_id = "test-resident-pin-quiet";
    let quiet_run_dir = quiet_fixture.write(
        quiet_run_id,
        quiet_fixture.request(&run_started),
        Some(failed_with("initial quiet failure", false)),
    );
    {
        let mut inner = quiet_fixture.state.inner.lock().unwrap();
        inner.test_run_cards_epoch = Some(iso(t0 - chrono::TimeDelta::minutes(5)));
    }
    quiet_fixture.refresh_at(scan_now, &[]);
    // Clear `failure_detail_version` so `needs_failed_excerpt` routes this
    // under-budget owner through the Resident branch of
    // `pin_and_hydrate_test_run_card_owners`.
    quiet_fixture
        .state
        .inner
        .lock()
        .unwrap()
        .test_run_cards
        .get_mut(quiet_run_id)
        .unwrap()
        .failure_detail_version = None;
    let quiet_owner = quiet_fixture.owner.clone();
    while quiet_rx.try_recv().is_ok() {}
    let (
        prepared,
        card_refs,
        cold_ids,
        published_versions,
        published_terminal,
        boot_passed,
        compacted,
        retries,
    ) = {
        let inner = quiet_fixture.state.inner.lock().unwrap();
        let entry = inner
            .test_runs
            .entries
            .with_run_id(quiet_run_id)
            .next()
            .expect("indexed quiet run")
            .clone();
        let card_refs = (*inner.test_run_cards).clone();
        (
            vec![entry],
            card_refs,
            HashSet::new(),
            HashMap::new(),
            HashMap::new(),
            HashMap::new(),
            HashSet::new(),
            HashMap::new(),
        )
    };
    let hydration = quiet_fixture.state.pin_and_hydrate_test_run_card_owners(
        &prepared,
        &card_refs,
        cold_ids,
        &published_versions,
        &published_terminal,
        &boot_passed,
        &compacted,
        &retries,
        scan_now,
    );
    assert_eq!(
        hydration.pins.len(),
        1,
        "Resident branch must acquire a protect-only pin for the under-budget owner"
    );
    drop(hydration);
    let _ = quiet_run_dir;
    assert!(
        quiet_rx.try_recv().is_err(),
        "releasing the Resident-branch protect-only pin on an under-budget owner must not queue PersistRequest::Delta"
    );
    assert!(
        !quiet_fixture
            .state
            .inner
            .lock()
            .unwrap()
            .cold_transcripts
            .is_candidate(&quiet_owner)
    );
}

#[test]
fn restart_skips_hydrating_unchanged_boot_evicted_passed_card_and_reconciles_changed_one() {
    let (temp_root, project_root, persistence_path, templates_path) =
        super::delegation_support::temp_delegation_state_paths();
    run_git_test_command(&project_root, &["init", "--quiet"]);
    let boot = || {
        super::delegation_support::boot_on_delegation_root(&temp_root, || {
            AppState::new_with_paths(
                project_root.to_string_lossy().into_owned(),
                persistence_path.clone(),
                templates_path.clone(),
            )
            .expect("state should boot")
        })
    };
    let runs_dir = project_root.join(".git").join("review-runs");
    let t0 = chrono::DateTime::parse_from_rfc3339("2026-12-16T06:00:00Z")
        .unwrap()
        .with_timezone(&chrono::Utc);
    let run_started = iso(t0);
    let scan_now = t0 + chrono::TimeDelta::seconds(30);
    let write_run = |run_id: &str, owner: &str, results: Value| {
        let run_dir = runs_dir.join(run_id);
        fs::create_dir_all(&run_dir).unwrap();
        let request = json!({
            "runId": run_id,
            "root": project_root.to_string_lossy(),
            "full": true,
            "owner": owner,
            "started": run_started,
        });
        fs::write(run_dir.join("request.json"), request.to_string()).unwrap();
        let mut results = results;
        results["runId"] = json!(run_id);
        fs::write(run_dir.join("results.json"), results.to_string()).unwrap();
    };
    let (owner_unchanged, owner_changed, changed_card_id) = {
        let state = boot();
        assert!(state.ensure_test_run_cards_epoch());
        {
            let mut inner = state.inner.lock().unwrap();
            inner.test_run_cards_epoch = Some(iso(t0 - chrono::TimeDelta::minutes(5)));
            state.commit_locked(&mut inner).unwrap();
        }
        let owner_unchanged = test_session_id(&state, Agent::Claude);
        let owner_changed = test_session_id(&state, Agent::Codex);
        write_run("test-boot-passed-same", &owner_unchanged, passed());
        write_run("test-boot-passed-changed", &owner_changed, passed());
        state.refresh_test_runs_at_with(scan_now, &|_, _| false, &|inner, event| {
            state.publish_delta_locked(inner, event.clone())
        });
        let changed_card_id = state
            .inner
            .lock()
            .unwrap()
            .test_run_cards
            .get("test-boot-passed-changed")
            .unwrap()
            .message_id
            .clone();
        {
            let mut inner = state.inner.lock().unwrap();
            for (owner, tag) in [(&owner_unchanged, "same"), (&owner_changed, "changed")] {
                let idx = inner.find_session_index(owner).unwrap();
                let rec = inner.session_mut_by_index(idx).unwrap();
                push_message_on_record(
                    rec,
                    Message::Command {
                        id: format!("boot-oversized-{tag}"),
                        timestamp: run_started.clone(),
                        author: Author::Assistant,
                        command: "cargo test".to_owned(),
                        command_language: Some("bash".to_owned()),
                        output: "B".repeat(SESSION_IN_MEMORY_MESSAGE_MAX_BYTES + 64),
                        output_language: Some("text".to_owned()),
                        status: CommandStatus::Success,
                    },
                );
                push_message_on_record(
                    rec,
                    Message::Text {
                        attachments: Vec::new(),
                        id: format!("boot-tail-{tag}"),
                        timestamp: run_started.clone(),
                        author: Author::Assistant,
                        text: "small-tail".to_owned(),
                        expanded_text: None,
                        source: None,
                    },
                );
                rec.session.status = SessionStatus::Idle;
            }
            state.commit_locked(&mut inner).unwrap();
        }
        state.shutdown_persist_blocking();
        (owner_unchanged, owner_changed, changed_card_id)
    };

    // Offline before restart: mutate `test-boot-passed-changed` Passed details
    // (endedAt) while leaving `test-boot-passed-same` untouched.
    let mut updated_passed = passed();
    updated_passed["ended"] = json!("2026-12-16T06:05:00Z");
    write_run("test-boot-passed-changed", &owner_changed, updated_passed);

    let restarted = boot();
    {
        let inner = restarted.inner.lock().unwrap();
        for owner in [&owner_unchanged, &owner_changed] {
            let idx = inner.find_session_index(owner).unwrap();
            assert!(
                inner.sessions[idx].message_start_index > 0,
                "boot must byte-evict verified Passed cards on both owners"
            );
        }
        assert_eq!(inner.test_runs.boot_evicted_passed_cards.len(), 2);
    }

    // First scan after restart must hydrate ONLY `owner_changed` (1 SQLite
    // read), leaving `owner_unchanged` byte-trimmed and clearing the temporary
    // boot snapshot map.
    crate::cold_transcript::TEST_COLD_WINDOW_READS.with(|c| c.set(0));
    restarted.refresh_test_runs_at_with(scan_now, &|_, _| false, &|inner, event| {
        restarted.publish_delta_locked(inner, event.clone())
    });
    assert_eq!(
        crate::cold_transcript::TEST_COLD_WINDOW_READS.with(|c| c.get()),
        1,
        "first scan after restart must skip hydrating unchanged boot-verified Passed cards"
    );
    {
        let inner = restarted.inner.lock().unwrap();
        let unchanged_idx = inner.find_session_index(&owner_unchanged).unwrap();
        assert!(
            inner.sessions[unchanged_idx].message_start_index > 0,
            "unchanged boot-evicted Passed card owner must remain byte-trimmed"
        );
        assert!(
            inner.test_runs.boot_evicted_passed_cards.is_empty(),
            "temporary boot snapshots must be cleared once the first full scan populates entries"
        );
    }
    let history = restarted
        .get_session_history(&owner_changed, None, None, None, Some(0), true, 64)
        .unwrap();
    let cards: Vec<_> = history
        .messages
        .iter()
        .filter_map(|message| match message {
            Message::TestRun { id, run, .. } if run.run_id == "test-boot-passed-changed" => {
                Some((id, run))
            }
            _ => None,
        })
        .collect();
    assert_eq!(cards.len(), 1);
    assert_eq!(cards[0].0, &changed_card_id);
    assert_eq!(
        cards[0].1.ended_at.as_deref(),
        Some("2026-12-16T06:05:00Z"),
        "offline-changed Passed card details must be reconciled on the first scan after restart"
    );
    restarted.shutdown_persist_blocking();
}

#[test]
fn restart_keeps_finished_cold_child_empty_on_first_rescan_for_unchanged_terminal_card() {
    let (temp_root, project_root, persistence_path, templates_path) =
        super::delegation_support::temp_delegation_state_paths();
    run_git_test_command(&project_root, &["init", "--quiet"]);
    let boot = || {
        super::delegation_support::boot_on_delegation_root(&temp_root, || {
            AppState::new_with_paths(
                project_root.to_string_lossy().into_owned(),
                persistence_path.clone(),
                templates_path.clone(),
            )
            .expect("state should boot")
        })
    };
    let runs_dir = project_root.join(".git").join("review-runs");
    let t0 = chrono::DateTime::parse_from_rfc3339("2026-12-16T06:00:00Z")
        .unwrap()
        .with_timezone(&chrono::Utc);
    let run_started = iso(t0);
    let scan_now = t0 + chrono::TimeDelta::seconds(30);
    let passed_run_id = "test-finished-child-unchanged-passed";
    let failed_run_id = "test-finished-child-unchanged-failed";
    let child_id = {
        let state = boot();
        assert!(state.ensure_test_run_cards_epoch());
        let parent_id = test_session_id(&state, Agent::Codex);
        let child_id = {
            let mut inner = state.inner.lock().unwrap();
            inner.test_run_cards_epoch = Some(iso(t0 - chrono::TimeDelta::minutes(5)));
            let child = inner
                .create_session(
                    Agent::Codex,
                    Some("Finished child".to_owned()),
                    project_root.to_string_lossy().into_owned(),
                    None,
                    None,
                )
                .session
                .id;
            let cidx = inner.find_session_index(&child).unwrap();
            let delegation_id = "delegation-finished-child-card".to_owned();
            inner
                .session_mut_by_index(cidx)
                .unwrap()
                .session
                .parent_delegation_id = Some(delegation_id.clone());
            inner.delegations.push(DelegationRecord {
                original_project_id: None,
                project_basis_recorded: false,
                id: delegation_id,
                parent_session_id: parent_id,
                child_session_id: child.clone(),
                mode: DelegationMode::Explorer,
                status: DelegationStatus::Completed,
                title: "Finished child".to_owned(),
                prompt: "inspect".to_owned(),
                cwd: project_root.to_string_lossy().into_owned(),
                agent: Agent::Codex,
                model: None,
                write_policy: DelegationWritePolicy::ReadOnly,
                created_at: run_started.clone(),
                started_at: Some(run_started.clone()),
                completed_at: Some(run_started.clone()),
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
            });
            state.commit_locked(&mut inner).unwrap();
            child
        };
        for (run_id, mut results) in [
            (passed_run_id, passed()),
            (
                failed_run_id,
                failed_with("finished child failure excerpt", false),
            ),
        ] {
            let run_dir = runs_dir.join(run_id);
            fs::create_dir_all(&run_dir).unwrap();
            let request = json!({
                "runId": run_id,
                "root": project_root.to_string_lossy(),
                "full": true,
                "owner": child_id,
                "started": run_started,
            });
            fs::write(run_dir.join("request.json"), request.to_string()).unwrap();
            results["runId"] = json!(run_id);
            fs::write(run_dir.join("results.json"), results.to_string()).unwrap();
        }
        state.refresh_test_runs_at_with(scan_now, &|_, _| false, &|inner, event| {
            state.publish_delta_locked(inner, event.clone())
        });
        {
            let inner = state.inner.lock().unwrap();
            for run_id in [passed_run_id, failed_run_id] {
                assert!(
                    inner
                        .test_run_cards
                        .get(run_id)
                        .is_some_and(|card| card.terminal),
                    "finished child must have indexed terminal card `{run_id}` before restart"
                );
            }
        }
        state.shutdown_persist_blocking();
        child_id
    };

    // After restart, the finished child boots fully cold (`messages.is_empty()`).
    // Both the first rescan and a subsequent full rescan with the unchanged,
    // uncompacted Passed and Failed runs must perform 0 SQLite tail reads and
    // leave the child's resident transcript empty.
    let restarted = boot();
    {
        let inner = restarted.inner.lock().unwrap();
        let cidx = inner.find_session_index(&child_id).unwrap();
        assert!(
            inner.sessions[cidx].session.messages.is_empty(),
            "finished delegation child with only terminal cards must boot fully cold"
        );
        assert!(
            inner.sessions[cidx].message_start_index > 0,
            "finished child still records its persisted message_start_index"
        );
    }

    for pass_label in ["first", "second"] {
        crate::cold_transcript::TEST_COLD_WINDOW_READS.with(|c| c.set(0));
        restarted.refresh_test_runs_at_with(scan_now, &|_, _| false, &|inner, event| {
            restarted.publish_delta_locked(inner, event.clone())
        });
        assert_eq!(
            crate::cold_transcript::TEST_COLD_WINDOW_READS.with(|c| c.get()),
            0,
            "{pass_label} rescan must perform zero SQLite tail reads for a fully cold finished child's unchanged Passed and Failed cards"
        );
        let inner = restarted.inner.lock().unwrap();
        let cidx = inner.find_session_index(&child_id).unwrap();
        assert!(
            inner.sessions[cidx].session.messages.is_empty(),
            "fully cold finished child must remain empty after {pass_label} rescan"
        );
        for run_id in [passed_run_id, failed_run_id] {
            assert!(
                inner
                    .test_run_cards
                    .get(run_id)
                    .is_some_and(|card| card.terminal),
                "terminal card `{run_id}` on fully cold finished child must stay terminal after {pass_label} rescan"
            );
        }
    }
    restarted.shutdown_persist_blocking();
}

#[test]
fn an_unreadable_failure_read_keeps_the_excerpt_and_is_retried() {
    let fixture = CardFixture::new("failure-retry");
    let flaky_dir = fixture.write(
        "test-a-flaky",
        fixture.request(&after_epoch()),
        Some(failed_with("first diagnostics", false)),
    );
    // A live run sorted after it: its liveness check runs between the index
    // read of the failed run and the excerpt read.
    fixture.write(
        "test-b-live",
        fixture.request(&after_epoch()),
        Some(running(7, "rust-tests")),
    );
    let results_path = flaky_dir.join("results.json");
    let armed = std::rc::Rc::new(std::cell::Cell::new(false));
    let refresh = |armed_now: bool| {
        armed.set(armed_now);
        let armed = armed.clone();
        let path = results_path.clone();
        let events = fixture.events.clone();
        fixture.state.refresh_test_runs_with(
            &move |_, _| {
                if armed.replace(false) {
                    fs::write(&path, "{ mid-replacement").unwrap();
                }
                true
            },
            &|inner, event| {
                fixture.state.publish_delta_locked(inner, event.clone());
                events.borrow_mut().push(event.clone());
            },
        );
    };
    refresh(false);
    let first_version = fixture
        .card_ref("test-a-flaky")
        .unwrap()
        .failure_detail_version;
    assert_eq!(
        fixture.card("test-a-flaky").failure.unwrap().excerpt,
        "first diagnostics"
    );

    // New results; their excerpt read fails this time.
    let mut second = failed_with("second diagnostics", false);
    second["runId"] = json!("test-a-flaky");
    fs::write(&results_path, second.to_string()).unwrap();
    refresh(true);
    assert_eq!(
        fixture.card("test-a-flaky").failure.unwrap().excerpt,
        "first diagnostics",
        "an unreadable read never empties the excerpt"
    );
    assert_eq!(
        fixture
            .card_ref("test-a-flaky")
            .unwrap()
            .failure_detail_version,
        first_version,
        "and is never recorded as read"
    );

    // Readable again with the same content: the summary does not change, but
    // the pending read is retried and lands.
    fs::write(&results_path, second.to_string()).unwrap();
    refresh(false);
    assert_eq!(
        fixture.card("test-a-flaky").failure.unwrap().excerpt,
        "second diagnostics"
    );
    let summary_version = fixture
        .state
        .test_run_summaries(None)
        .into_iter()
        .find(|run| run.run_id == "test-a-flaky")
        .unwrap()
        .detail_version;
    assert_eq!(
        fixture
            .card_ref("test-a-flaky")
            .unwrap()
            .failure_detail_version,
        summary_version,
        "the version of the bytes read"
    );
}

#[test]
fn a_detail_only_change_of_a_failed_run_is_recorded_without_a_card_update() {
    let fixture = CardFixture::new("failed-detail-only");
    let run_dir = fixture.write(
        "test-failed",
        fixture.request(&after_epoch()),
        Some(failed_with("boom", false)),
    );
    fixture.refresh(&[]);
    fixture.card_events();
    let mut results = failed_with("boom", false);
    results["runId"] = json!("test-failed");
    results["limitations"] = json!("detail only");
    fs::write(run_dir.join("results.json"), results.to_string()).unwrap();
    fixture.refresh(&[]);
    assert!(fixture.card_events().is_empty(), "the card is unchanged");
    let summary_version = fixture.state.test_run_summaries(None)[0]
        .detail_version
        .clone();
    assert_eq!(
        fixture
            .card_ref("test-failed")
            .unwrap()
            .failure_detail_version,
        summary_version,
        "the read is recorded, so it is not repeated on every rescan"
    );
}

#[test]
fn a_run_whose_delta_was_not_committed_gets_no_card() {
    let mut fixture = CardFixture::new("unpublished");
    let persistence_path = fixture.state.persistence_path.clone();
    let failing = TestTempRoot::create("termal-cards-persist-failure");
    fixture.state.shutdown_persist_blocking();
    fixture.state.persistence_path = Arc::new(failing.to_path_buf());
    fixture.write(
        "test-unsent",
        fixture.request(&after_epoch()),
        Some(running(7, "rust-tests")),
    );
    fixture.refresh(&[7]);
    assert!(
        fixture.cards().is_empty(),
        "cards follow published summaries only"
    );

    fixture.state.persistence_path = persistence_path;
    fixture.refresh(&[7]);
    assert_eq!(fixture.cards().len(), 1);
}

#[test]
fn after_a_restart_the_transcript_decides_whether_a_card_is_terminal() {
    // The map reached disk claiming a terminal card while the transcript row
    // still holds the running snapshot (a row deferred to a later persist
    // tick, then a crash). The first scan after the restart trusts the
    // transcript: the run is gone, so the card reads notIndexed.
    let (temp_root, project_root, persistence_path, templates_path) =
        super::delegation_support::temp_delegation_state_paths();
    run_git_test_command(&project_root, &["init", "--quiet"]);
    let boot = || {
        super::delegation_support::boot_on_delegation_root(&temp_root, || {
            AppState::new_with_paths(
                project_root.to_string_lossy().into_owned(),
                persistence_path.clone(),
                templates_path.clone(),
            )
            .expect("state should boot")
        })
    };
    let run_dir = project_root
        .join(".git")
        .join("review-runs")
        .join("test-crash");
    let owner = {
        let state = boot();
        assert!(state.ensure_test_run_cards_epoch());
        let owner = test_session_id(&state, Agent::Claude);
        fs::create_dir_all(&run_dir).unwrap();
        fs::write(
            run_dir.join("request.json"),
            json!({ "runId": "test-crash", "root": project_root.to_string_lossy(), "full": true,
                    "owner": owner, "started": after_epoch() })
            .to_string(),
        )
        .unwrap();
        let mut results = running(7, "rust-tests");
        results["runId"] = json!("test-crash");
        fs::write(run_dir.join("results.json"), results.to_string()).unwrap();
        state.refresh_test_runs_with(&|pid, _| pid == 7, &|inner, event| {
            state.publish_delta_locked(inner, event.clone())
        });
        {
            let mut inner = state.inner.lock().unwrap();
            inner.test_run_cards.get_mut("test-crash").unwrap().terminal = true;
            state.commit_locked(&mut inner).unwrap();
        }
        state.shutdown_persist_blocking();
        owner
    };
    fs::remove_dir_all(&run_dir).unwrap();

    let restarted = boot();
    restarted.refresh_test_runs_with(&|_, _| false, &|inner, event| {
        restarted.publish_delta_locked(inner, event.clone())
    });
    let inner = restarted.inner.lock().unwrap();
    let record = &inner.sessions[inner.find_session_index(&owner).unwrap()];
    let card = record
        .session
        .messages
        .iter()
        .find_map(|message| match message {
            Message::TestRun { run, .. } => Some(run.clone()),
            _ => None,
        })
        .unwrap();
    assert_eq!(card.state, TestRunState::Unknown);
    assert_eq!(
        card.unknown_reason,
        Some(TestRunCardUnknownReason::NotIndexed)
    );
    drop(inner);
    restarted.shutdown_persist_blocking();
}

#[test]
fn the_epoch_is_stored_once_and_reloads_as_durable() {
    let fixture = CardFixture::new("epoch");
    let epoch = fixture
        .state
        .inner
        .lock()
        .unwrap()
        .test_run_cards_epoch
        .clone()
        .expect("the first boot stores an epoch");
    assert!(fixture.state.ensure_test_run_cards_epoch());
    assert_eq!(
        fixture
            .state
            .inner
            .lock()
            .unwrap()
            .test_run_cards_epoch
            .as_deref(),
        Some(epoch.as_str()),
        "never derived from now again"
    );
    let reloaded = load_state(fixture.state.persistence_path.as_path())
        .unwrap()
        .unwrap();
    assert_eq!(
        reloaded.test_run_cards_epoch.as_deref(),
        Some(epoch.as_str())
    );
    assert!(
        reloaded.test_runs.cards_enabled,
        "a loaded epoch is durable"
    );

    // A fresh state has no epoch and creates no card until it is durable.
    let fresh = CardFixture::new("no-epoch-yet");
    {
        let mut inner = fresh.state.inner.lock().unwrap();
        inner.test_runs.cards_enabled = false;
        inner.test_run_cards_epoch = Some(iso(chrono::Utc::now() - chrono::TimeDelta::hours(1)));
    }
    fresh.write(
        "test-early",
        fresh.request(&after_epoch()),
        Some(running(7, "rust-tests")),
    );
    fresh.refresh(&[7]);
    assert!(fresh.cards().is_empty());
}

#[test]
fn the_epoch_never_blocks_rescans_and_cards_follow_once_it_is_durable() {
    // The persist worker is ours: the epoch's fence resolves only when this
    // test says so, after two rescans.
    let mut fixture = CardFixture::new_without_epoch("epoch-step");
    let (persist_tx, persist_rx) = mpsc::channel();
    fixture.state.persist_tx = persist_tx;
    let next_fence = |rx: &mpsc::Receiver<PersistRequest>| {
        rx.try_iter()
            .find_map(|request| match request {
                PersistRequest::Fence(fence)
                    if matches!(&fence.target, PersistFenceTarget::TestRunCardsEpoch(_)) =>
                {
                    Some(fence)
                }
                _ => None,
            })
            .expect("the epoch's fence was sent")
    };
    let mut pending = None;
    assert!(!fixture.state.step_test_run_cards_epoch(&mut pending));
    let epoch = fixture
        .state
        .inner
        .lock()
        .unwrap()
        .test_run_cards_epoch
        .clone()
        .expect("the epoch is set at once");

    // A run that starts after the epoch, published while it is not durable.
    let run_dir = fixture.write(
        "test-early",
        fixture.request(&after_epoch()),
        Some(running(7, "rust-tests")),
    );
    fixture.refresh(&[7]);
    assert_eq!(
        fixture.state.test_run_summaries(None).len(),
        1,
        "rescans publish runs"
    );
    assert!(
        !fixture.state.step_test_run_cards_epoch(&mut pending),
        "still pending, never waits"
    );
    // It ends before the epoch is durable, so its summary changes no more.
    let mut results = passed();
    results["runId"] = json!("test-early");
    fs::write(run_dir.join("results.json"), results.to_string()).unwrap();
    // A second run fails in the same window.
    fixture.write(
        "test-early-failed",
        fixture.request(&after_epoch()),
        Some(failed_with("early failure", false)),
    );
    fixture.refresh(&[]);
    assert!(
        fixture.cards().is_empty(),
        "no card before the epoch is durable"
    );

    // A failed fence is retried with the same epoch.
    next_fence(&persist_rx).finish(Err(PersistFenceError::WriteFailed("disk".to_owned())));
    assert!(!fixture.state.step_test_run_cards_epoch(&mut pending));
    assert_eq!(
        fixture
            .state
            .inner
            .lock()
            .unwrap()
            .test_run_cards_epoch
            .as_deref(),
        Some(epoch.as_str())
    );
    // Durable now: the next scan re-evaluates the run it already published.
    next_fence(&persist_rx).finish(Ok(()));
    assert!(fixture.state.step_test_run_cards_epoch(&mut pending));
    fixture.refresh(&[]);
    assert_eq!(fixture.card("test-early").state, TestRunState::Passed);
    assert_eq!(
        fixture
            .card("test-early-failed")
            .failure
            .map(|failure| failure.excerpt)
            .as_deref(),
        Some("early failure"),
        "the re-evaluating scan reads the excerpt too"
    );
}

#[test]
fn a_hidden_or_remote_proxy_owner_gets_no_card() {
    for (label, hidden) in [("hidden-owner", true), ("remote-owner", false)] {
        let fixture = CardFixture::new(label);
        {
            let mut inner = fixture.state.inner.lock().unwrap();
            let index = inner.find_session_index(&fixture.owner).unwrap();
            let record = inner.session_mut_by_index(index).unwrap();
            if hidden {
                record.hidden = true;
            } else {
                record.remote_id = Some("remote-a".to_owned());
                record.remote_session_id = Some("remote-session-1".to_owned());
            }
        }
        fixture.write(
            "test-owned",
            fixture.request(&after_epoch()),
            Some(running(7, "rust-tests")),
        );
        fixture.refresh(&[7]);
        assert!(fixture.cards().is_empty(), "{label}");
        assert!(fixture.card_ref("test-owned").is_none(), "{label}");
    }
}

#[test]
fn cards_are_reconciled_by_the_first_scan_after_a_restart() {
    let (temp_root, project_root, persistence_path, templates_path) =
        super::delegation_support::temp_delegation_state_paths();
    run_git_test_command(&project_root, &["init", "--quiet"]);
    let boot = || {
        super::delegation_support::boot_on_delegation_root(&temp_root, || {
            AppState::new_with_paths(
                project_root.to_string_lossy().into_owned(),
                persistence_path.clone(),
                templates_path.clone(),
            )
            .expect("state should boot")
        })
    };
    let runs_dir = project_root.join(".git").join("review-runs");
    let write = |run_id: &str, owner: &str, results: Value| {
        let run_dir = runs_dir.join(run_id);
        fs::create_dir_all(&run_dir).unwrap();
        let request = json!({ "runId": run_id, "root": project_root.to_string_lossy(),
            "full": true, "owner": owner, "started": after_epoch() });
        fs::write(run_dir.join("request.json"), request.to_string()).unwrap();
        let mut results = results;
        results["runId"] = json!(run_id);
        fs::write(run_dir.join("results.json"), results.to_string()).unwrap();
    };
    let refresh = |state: &AppState, alive: &'static [u32]| {
        state.refresh_test_runs_with(&move |pid, _| alive.contains(&pid), &|inner, event| {
            state.publish_delta_locked(inner, event.clone())
        });
    };
    let (resident_owner, cold_owner) = {
        // Booting creates the default project at the project root.
        let state = boot();
        assert!(state.ensure_test_run_cards_epoch());
        let resident_owner = test_session_id(&state, Agent::Claude);
        let cold_owner = test_session_id(&state, Agent::Codex);
        write("test-resident", &resident_owner, running(7, "rust-tests"));
        write("test-cold", &cold_owner, running(7, "rust-tests"));
        refresh(&state, &[7]);
        // Enough later messages that the cold card is outside the tail a
        // reload keeps in memory.
        {
            let mut inner = state.inner.lock().unwrap();
            let index = inner.find_session_index(&cold_owner).unwrap();
            let record = inner.session_mut_by_index(index).unwrap();
            for number in 0..SESSION_IN_MEMORY_MESSAGE_LIMIT + 4 {
                push_message_on_record(
                    record,
                    Message::Text {
                        attachments: Vec::new(),
                        id: format!("message-later-{number}"),
                        timestamp: stamp_now(),
                        author: Author::Assistant,
                        text: "later".to_owned(),
                        expanded_text: None,
                        source: None,
                    },
                );
            }
            state.commit_locked(&mut inner).unwrap();
        }
        state.shutdown_persist_blocking();
        (resident_owner, cold_owner)
    };
    // Both runs pass while TermAl is down.
    write("test-resident", &resident_owner, passed());
    write("test-cold", &cold_owner, passed());

    let restarted = boot();
    assert!(
        restarted.inner.lock().unwrap().test_runs.cards_enabled,
        "a loaded epoch is durable"
    );
    refresh(&restarted, &[]);
    let inner = restarted.inner.lock().unwrap();
    let card = |owner: &str| {
        let record = &inner.sessions[inner.find_session_index(owner).unwrap()];
        record
            .session
            .messages
            .iter()
            .find_map(|message| match message {
                Message::TestRun { run, .. } => Some(run.clone()),
                _ => None,
            })
    };
    assert_eq!(
        card(&resident_owner).map(|run| run.state),
        Some(TestRunState::Passed)
    );
    assert!(inner.test_run_cards["test-resident"].terminal);
    assert!(card(&cold_owner).is_none(), "outside the reloaded tail");
    assert!(
        !inner.test_run_cards["test-cold"].terminal,
        "kept for a later pass"
    );
    drop(inner);
    restarted.shutdown_persist_blocking();
}

#[test]
fn a_card_whose_session_is_gone_leaves_the_map() {
    let fixture = CardFixture::new("session-gone");
    let run_dir = fixture.write(
        "test-orphan",
        fixture.request(&after_epoch()),
        Some(running(7, "rust-tests")),
    );
    fixture.refresh(&[7]);
    assert!(fixture.card_ref("test-orphan").is_some());
    {
        let mut inner = fixture.state.inner.lock().unwrap();
        let index = inner.find_session_index(&fixture.owner).unwrap();
        inner.sessions.remove(index);
    }
    let mut results = passed();
    results["runId"] = json!("test-orphan");
    fs::write(run_dir.join("results.json"), results.to_string()).unwrap();
    fixture.refresh(&[]);
    assert!(fixture.card_ref("test-orphan").is_none());
}

#[test]
fn a_card_outside_the_in_memory_window_is_not_updated_yet() {
    // Documented limit of this changeset: a card whose message has left the
    // session's in-memory transcript window keeps its entry and is not
    // updated, and nothing else is touched.
    let fixture = CardFixture::new("cold");
    let run_dir = fixture.write(
        "test-cold",
        fixture.request(&after_epoch()),
        Some(running(7, "rust-tests")),
    );
    fixture.refresh(&[7]);
    {
        let mut inner = fixture.state.inner.lock().unwrap();
        let index = inner.find_session_index(&fixture.owner).unwrap();
        let record = inner.session_mut_by_index(index).unwrap();
        push_message_on_record(
            record,
            Message::Text {
                attachments: Vec::new(),
                id: "message-later".to_owned(),
                timestamp: stamp_now(),
                author: Author::Assistant,
                text: "later".to_owned(),
                expanded_text: None,
                source: None,
            },
        );
        trim_retained_session_messages(record, 1);
    }
    let mut results = passed();
    results["runId"] = json!("test-cold");
    fs::write(run_dir.join("results.json"), results.to_string()).unwrap();
    fixture.refresh(&[]);
    assert!(
        fixture
            .card_events()
            .iter()
            .all(|event| !matches!(event, DeltaEvent::TestRunCardUpdated { .. }))
    );
    let card_ref = fixture
        .card_ref("test-cold")
        .expect("kept for a later pass");
    assert!(!card_ref.terminal);
}

#[test]
fn the_card_and_its_update_have_the_contract_wire_shape() {
    let fixture = CardFixture::new("wire");
    fixture.write(
        "test-wire",
        fixture.request(&after_epoch()),
        Some(running(7, "rust-tests")),
    );
    fixture.refresh(&[7]);
    let message = fixture
        .owner_messages()
        .into_iter()
        .find(|message| matches!(message, Message::TestRun { .. }))
        .unwrap();
    let wire = serde_json::to_value(&message).unwrap();
    assert_eq!(wire["type"], "testRun");
    assert_eq!(wire["author"], "system");
    assert_eq!(wire["schemaVersion"], 1);
    for key in [
        "runId",
        "worktree",
        "runDir",
        "preset",
        "detached",
        "state",
        "interrupted",
        "currentStage",
        "startedAt",
        "endedAt",
        "exitCode",
        "stages",
        "stagesOmitted",
        "error",
        "errorTruncated",
        "failure",
        "command",
        "commandTruncated",
    ] {
        assert!(wire["run"].get(key).is_some(), "{key}: {wire}");
    }
    assert!(
        wire["run"].get("unknownReason").is_none(),
        "only when unknown"
    );
    let round_trip: Message = serde_json::from_value(wire).unwrap();
    assert_eq!(round_trip.id(), message.id());

    let Message::TestRun { run, .. } = message else {
        unreachable!()
    };
    let update = serde_json::to_value(DeltaEvent::TestRunCardUpdated {
        session_seq: None,
        body_seq_epoch: None,
        revision: 9,
        session_id: "session-1".to_owned(),
        message_id: "message-1".to_owned(),
        message_index: 3,
        message_count: 4,
        preview: "Test run (full): running".to_owned(),
        session_mutation_stamp: None,
        run,
    })
    .unwrap();
    assert_eq!(update["type"], "testRunCardUpdated");
    for key in [
        "revision",
        "sessionId",
        "messageId",
        "messageIndex",
        "messageCount",
        "preview",
        "run",
    ] {
        assert!(update.get(key).is_some(), "{key}: {update}");
    }
    assert!(update.get("sessionMutationStamp").is_none());
}
