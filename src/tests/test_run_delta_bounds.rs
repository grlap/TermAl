// Test-only child of src/tests/test_run_compaction.rs.
// Owns bounded incremental rescan, fast-commit invalidation precision,
// structurally shared history cuts, delta card sync, and project-scoped
// compaction regression tests using deterministic operation counters on
// minimal 1-vs-2 historical fixtures.
use super::*;

pub(super) fn running_results(run_id: &str, stage: &str) -> serde_json::Value {
    json!({
        "runId": run_id,
        "state": "running",
        "started": test_run_timestamp(),
        "pid": std::process::id(),
        "heartbeatAt": test_run_timestamp(),
        "currentStage": stage,
        "stages": [{
            "name": stage,
            "state": "running",
            "started": test_run_timestamp(),
        }],
    })
}

pub(super) fn write_settled_passed_run(
    runs_dir: &FsPath,
    root: &FsPath,
    run_id: &str,
    owner: &str,
    started_at: &str,
    ended_at: &str,
) -> PathBuf {
    let mut request = full_request(root, started_at);
    request["runId"] = json!(run_id);
    request["owner"] = json!(owner);
    let mut results = passed_results();
    results["runId"] = json!(run_id);
    results["started"] = json!(started_at);
    results["ended"] = json!(ended_at);
    write_run(runs_dir, run_id, request, Some(results))
}

pub(super) fn compacted_ids(fixture: &RunFixture) -> Vec<String> {
    let inner = fixture.state.inner.lock().unwrap();
    let mut ids: Vec<_> = inner
        .test_run_compacted
        .iter()
        .filter(|(_, row)| row.compacted)
        .map(|(id, _)| id.clone())
        .collect();
    ids.sort();
    ids
}

pub(super) fn create_second_project(
    fixture: &RunFixture,
    name: &str,
) -> (String, PathBuf, PathBuf) {
    let root = fixture.root.parent().unwrap().join(name);
    let runs_dir = root.join(".git").join("review-runs");
    fs::create_dir_all(&runs_dir).unwrap();
    let project = fixture
        .state
        .create_project(CreateProjectRequest {
            name: Some(name.to_owned()),
            root_path: root.to_string_lossy().into_owned(),
            remote_id: LOCAL_REMOTE_ID.to_owned(),
        })
        .unwrap();
    (project.project_id, root, runs_dir)
}

#[test]
fn unchanged_ticks_fast_commit_across_unrelated_delegations_sessions_waits_and_host_observed_runs()
{
    let fixture = RunFixture::new("delta-bounds-fast-commit");
    let owner = running_owner(&fixture, "delta-bounds-owner");
    let unrelated = create_test_project_session(
        &fixture.state,
        Agent::Codex,
        &fixture.project_id,
        &fixture.root,
    );
    let run_id = "test-delta-fast-commit-settled";
    write_settled_passed_run(
        &fixture.runs_dir(),
        &fixture.root,
        run_id,
        &owner,
        "2026-12-14T10:00:00.000Z",
        "2026-12-14T10:01:00.000Z",
    );
    let t0 = std::time::Instant::now();
    fixture
        .state
        .refresh_test_runs_from_with_clock("initial", &|| t0);
    // Prime the cached history projection so transport_version is current.
    {
        let inner = fixture.state.inner.lock().unwrap();
        let _ = fixture.state.test_run_history_projection_locked(&inner);
    }

    // Mutate all four unrelated global sources without touching disk:
    // 1. Unrelated delegation (all indexed refs are exact session IDs).
    {
        let mut inner = fixture.state.inner.lock().unwrap();
        let delegation = serde_json::from_value::<DelegationRecord>(json!({
            "id": "delegation-unrelated-r1",
            "parentSessionId": owner,
            "childSessionId": unrelated,
            "title": "unrelated-review",
            "prompt": "review",
            "cwd": fixture.root.to_string_lossy(),
            "agent": "Codex",
            "mode": "reviewer",
            "status": "running",
            "writePolicy": { "kind": "readOnly" },
            "createdAt": test_run_timestamp(),
        }))
        .unwrap();
        inner.delegations.push(delegation);
    }
    // 2. New unrelated session spawn + cold transcript trim on unrelated session.
    let spawned = create_test_project_session(
        &fixture.state,
        Agent::Claude,
        &fixture.project_id,
        &fixture.root,
    );
    {
        let mut inner = fixture.state.inner.lock().unwrap();
        let idx = inner.find_session_index(&unrelated).unwrap();
        inner.sessions[idx].message_start_index = 42;
    }
    // 3. Host-observed-only command execution (no launcher artifact directory).
    fixture.state.note_engram_command_started(
        &spawned,
        &EngramObservationProvenance::Ambient,
        "host-only-cmd-key",
        Some("node script.mjs"),
        Some(&fixture.root.to_string_lossy()),
    );
    fixture.state.observe_test_command_end(
        &spawned,
        &EngramObservationProvenance::Ambient,
        "host-only-cmd-key",
        Some(EngramCommandExit::Code(0)),
    );
    // 4. Wait table mutation without changing indexed runs.
    {
        let mut inner = fixture.state.inner.lock().unwrap();
        inner.test_run_waits.push(TestRunWaitRecord {
            id: "wait-unrelated-r1".to_owned(),
            session_id: unrelated.clone(),
            created_at: test_run_timestamp(),
            title: Some("wait".to_owned()),
            runs: vec![TestRunWaitRunLabel {
                remote: None,
                observation: None,
                run_id: "test-not-indexed".to_owned(),
                run_dir: fixture
                    .runs_dir()
                    .join("test-not-indexed")
                    .to_string_lossy()
                    .into_owned(),
                preset: TestRunPreset::Full,
                worktree: fixture.root.to_string_lossy().into_owned(),
                owner_session_id: Some(unrelated.clone()),
                started_at: None,
                request_identity: None,
                locator_identity: None,
                registration_backed: false,
                registration_progress: TestRunWaitRegistrationProgress::default(),
            }],
            run_ids: vec!["test-not-indexed".to_owned()],
            mode: DelegationWaitMode::All,
        });
    }

    TEST_RUN_PROJECTION_SKIPPED_FAST.with(|c| c.set(0));
    TEST_RUN_COLLECT_SCANNED_OFF_LOCK.with(|c| c.set(0));
    TEST_RUN_PROJECTION_BUILDS.with(|c| c.set(0));
    TEST_RUN_HISTORY_CUT_CLONED_ROWS.with(|c| c.set(0));

    fixture
        .state
        .refresh_test_runs_from_with_clock("active", &|| t0 + Duration::from_secs(2));
    fixture
        .state
        .refresh_test_runs_from_with_clock("idle-backstop", &|| {
            t0 + TEST_RUN_IDLE_RESCAN_INTERVAL + Duration::from_secs(4)
        });

    assert_eq!(
        TEST_RUN_PROJECTION_SKIPPED_FAST.with(|c| c.get()),
        2,
        "unrelated delegations, session spawns/trims, hostObserved-only commands, and waits must keep fast_commit hitting on both active and idle-backstop ticks"
    );
    assert_eq!(TEST_RUN_COLLECT_SCANNED_OFF_LOCK.with(|c| c.get()), 0);
    assert_eq!(TEST_RUN_PROJECTION_BUILDS.with(|c| c.get()), 0);
    assert!(
        TEST_RUN_HISTORY_CUT_CLONED_ROWS.with(|c| c.get()) <= 1,
        "hostObserved-only command end must update the history cut via O(1) delta overlay rather than cloning settled runs"
    );
    // A subsequent idle-backstop tick with no further changes performs zero full projections.
    TEST_TEST_RUN_FULL_PROJECTIONS.with(|c| c.set(0));
    fixture
        .state
        .refresh_test_runs_from_with_clock("idle-backstop", &|| {
            t0 + TEST_RUN_IDLE_RESCAN_INTERVAL * 2 + Duration::from_secs(6)
        });
    assert_eq!(TEST_TEST_RUN_FULL_PROJECTIONS.with(|c| c.get()), 0);

    // Relevant mutation: hiding the actual owner session must invalidate fast_commit
    // and clear owner_session_id in the projected summary.
    {
        let mut inner = fixture.state.inner.lock().unwrap();
        let idx = inner.find_session_index(&owner).unwrap();
        inner.sessions[idx].hidden = true;
    }
    TEST_RUN_PROJECTION_SKIPPED_FAST.with(|c| c.set(0));
    fixture
        .state
        .refresh_test_runs_from_with_clock("active", &|| {
            t0 + TEST_RUN_IDLE_RESCAN_INTERVAL + Duration::from_secs(6)
        });
    assert_eq!(
        TEST_RUN_PROJECTION_SKIPPED_FAST.with(|c| c.get()),
        0,
        "hiding a referenced owner session must re-project instead of fast-committing"
    );
    let updated = fixture
        .summaries()
        .into_iter()
        .find(|run| run.run_id == run_id)
        .expect("settled run remains indexed");
    assert_eq!(
        updated.owner_session_id, None,
        "hidden owner must be reflected after re-projection"
    );
}

#[derive(Debug, PartialEq, Eq)]
struct NonterminalDeltaCounts {
    history_cut_cloned_rows: usize,
    card_sync_entries_visited: usize,
    compaction_candidates_examined: usize,
    locked_full_summaries: usize,
    rescan_scanned: usize,
    rescan_compaction_population: usize,
}

fn measure_single_nonterminal_delta(unrelated_history_count: usize) -> NonterminalDeltaCounts {
    let fixture = RunFixture::new(&format!("delta-nonterminal-{unrelated_history_count}"));
    assert!(fixture.state.ensure_test_run_cards_epoch());
    let owner = running_owner(
        &fixture,
        &format!("delta-nonterm-owner-{unrelated_history_count}"),
    );
    for idx in 0..unrelated_history_count {
        let hist_id = format!("test-hist-{idx}");
        write_settled_passed_run(
            &fixture.runs_dir(),
            &fixture.root,
            &hist_id,
            &owner,
            &format!("2026-12-14T09:0{idx}:00.000Z"),
            &format!("2026-12-14T09:0{idx}:30.000Z"),
        );
    }
    let live_id = "test-live-running";
    let mut request = full_request(&fixture.root, &test_run_timestamp());
    request["runId"] = json!(live_id);
    request["owner"] = json!(owner);
    let live_dir = write_run(
        &fixture.runs_dir(),
        live_id,
        request,
        Some(running_results(live_id, "stage-1")),
    );
    let t0 = std::time::Instant::now();
    fixture
        .state
        .refresh_test_runs_from_with_clock("initial", &|| t0);
    // Warm the history projection base cut and confirm initial card exists.
    let cards_stamp_before_stage_update = {
        let inner = fixture.state.inner.lock().unwrap();
        let _ = fixture.state.test_run_history_projection_locked(&inner);
        assert!(
            inner.test_run_cards.contains_key(live_id),
            "running run should have an initial transcript card"
        );
        inner.test_run_cards.stamp()
    };

    // Advance only the single running run to stage-2-progress (different byte
    // length than stage-1 so the file stamp changes even on identical mtime).
    fs::write(
        live_dir.join("results.json"),
        running_results(live_id, "stage-2-progress").to_string(),
    )
    .unwrap();

    TEST_RUN_HISTORY_CUT_CLONED_ROWS.with(|c| c.set(0));
    TEST_RUN_HISTORY_MATERIALIZATIONS.with(|c| c.set(0));
    TEST_RUN_CARD_SYNC_ENTRIES_VISITED.with(|c| c.set(0));
    TEST_RUN_COMPACTION_CANDIDATES_EXAMINED.with(|c| c.set(0));
    TEST_RUN_LOCKED_FULL_SUMMARIES.with(|c| c.set(0));
    TEST_RUN_CARD_MAP_FULL_SCANS.with(|c| c.set(0));
    TEST_PROJECTION_CUT_ROW_CHECKS.with(|c| c.set(0));

    fixture
        .state
        .refresh_test_runs_from_with_clock("active", &|| t0 + Duration::from_secs(2));

    assert_eq!(
        TEST_PROJECTION_CUT_ROW_CHECKS.with(|c| c.get()),
        0,
        "first delta after warming an empty-overlay history cut must not zip the full base entry vector under StateInner"
    );
    assert_eq!(
        TEST_RUN_CARD_MAP_FULL_SCANS.with(|c| c.get()),
        0,
        "running-card stage update must not scan the full persisted card map"
    );
    assert_eq!(
        fixture.state.inner.lock().unwrap().test_run_cards.stamp(),
        cards_stamp_before_stage_update,
        "running-card stage update with unchanged terminal/excerpt state must not bump test_run_cards stamp"
    );

    let counts = NonterminalDeltaCounts {
        history_cut_cloned_rows: TEST_RUN_HISTORY_CUT_CLONED_ROWS.with(|c| c.get()),
        card_sync_entries_visited: TEST_RUN_CARD_SYNC_ENTRIES_VISITED.with(|c| c.get()),
        compaction_candidates_examined: TEST_RUN_COMPACTION_CANDIDATES_EXAMINED.with(|c| c.get()),
        locked_full_summaries: TEST_RUN_LOCKED_FULL_SUMMARIES.with(|c| c.get()),
        rescan_scanned: {
            let (traces, _) = fixture.state.test_run_phase_traces.recent_rescans(1);
            traces[0].rescan.as_ref().unwrap().scanned
        },
        rescan_compaction_population: {
            let (traces, _) = fixture.state.test_run_phase_traces.recent_rescans(1);
            traces[0].rescan.as_ref().unwrap().compaction_population
        },
    };

    // Verify phase marker separation: transport_published precedes cards_done.
    let (traces, _) = fixture.state.test_run_phase_traces.recent_rescans(1);
    let phases: Vec<&str> = traces[0].phases.iter().map(|point| point.phase).collect();
    let term_pos = phases
        .iter()
        .position(|p| *p == "terminals_retained")
        .expect("terminals_retained phase recorded");
    let pub_pos = phases
        .iter()
        .position(|p| *p == "transport_published")
        .expect("transport_published phase recorded");
    let cards_pos = phases
        .iter()
        .position(|p| *p == "cards_done")
        .expect("cards_done phase recorded");
    assert!(
        term_pos < pub_pos && pub_pos < cards_pos,
        "transport_published must separate history cut publication from cards_done: {phases:?}"
    );

    // Verify observable product behavior: live summary, off-lock history projection,
    // and owner transcript card all reflect stage-2, and paged reads on the overlaid
    // cut reuse the single OnceLock materialization created when the cut was first read.
    let summary = fixture
        .summaries()
        .into_iter()
        .find(|run| run.run_id == live_id)
        .expect("updated running run present");
    assert_eq!(summary.current_stage.as_deref(), Some("stage-2-progress"));
    let cut = {
        let inner = fixture.state.inner.lock().unwrap();
        fixture.state.test_run_history_projection_locked(&inner)
    };
    let projected = cut
        .value()
        .runs
        .iter()
        .find(|run| run.run_id == live_id)
        .expect("off-lock history projection contains updated running run");
    assert_eq!(projected.current_stage.as_deref(), Some("stage-2-progress"));
    let page1_history = cut.value().history(None);
    let page2_history = cut.value().history(None);
    assert_eq!(
        serde_json::to_value(&page1_history).unwrap(),
        serde_json::to_value(&page2_history).unwrap()
    );
    assert_eq!(
        TEST_RUN_HISTORY_MATERIALIZATIONS.with(|c| c.get()),
        1,
        "paged list reads on the same overlaid history cut must materialize exactly once"
    );
    {
        let inner = fixture.state.inner.lock().unwrap();
        let card = inner.test_run_cards.get(live_id).expect("card exists");
        let idx = inner.find_session_index(&card.session_id).unwrap();
        let msg = inner.sessions[idx]
            .session
            .messages
            .iter()
            .find(|m| m.id() == card.message_id)
            .expect("card message present");
        match msg {
            Message::TestRun { run, .. } => {
                assert_eq!(run.current_stage.as_deref(), Some("stage-2-progress"));
            }
            other => panic!("expected testRun card message, got {other:?}"),
        }
    }

    counts
}

#[test]
fn single_nonterminal_delta_keeps_history_cut_card_sync_and_compaction_bounded() {
    let one = measure_single_nonterminal_delta(1);
    let two = measure_single_nonterminal_delta(2);
    assert_eq!(
        one, two,
        "single non-terminal delta costs must stay invariant as unrelated historical runs grow (1 vs 2)"
    );
    assert_eq!(one.compaction_candidates_examined, 0);
    assert_eq!(one.rescan_compaction_population, 0);
    assert_eq!(one.locked_full_summaries, 0);
    assert_eq!(one.rescan_scanned, 1);
    assert_eq!(one.card_sync_entries_visited, 1);
    assert_eq!(one.history_cut_cloned_rows, 1);
}

fn measure_single_terminal_project_compaction(unrelated_project_b_runs: usize) -> usize {
    let fixture = RunFixture::new(&format!(
        "delta-terminal-compaction-{unrelated_project_b_runs}"
    ));
    fixture.state.ensure_test_run_cards_epoch();
    let owner_a = running_owner(&fixture, &format!("owner-a-{unrelated_project_b_runs}"));
    let (project_b, root_b, runs_dir_b) = create_second_project(&fixture, "project-b");
    let owner_b = create_test_project_session(&fixture.state, Agent::Codex, &project_b, &root_b);

    // Seed Project A with TEST_RUN_TERMINAL_RUNS_PER_PROJECT - 1 safe terminal runs first
    // (one more is added after `finishing_id`'s launcher observation attaches so
    // `observe_test_command_end` does not transiently exceed the per-project limit),
    // plus one active non-terminal Running run (which must not be examined by compaction).
    fill_safe(&fixture, &owner_a, TEST_RUN_TERMINAL_RUNS_PER_PROJECT - 1);
    let running_a_id = "test-proj-a-running";
    let mut running_req = full_request(&fixture.root, "2026-12-14T10:00:00.000Z");
    running_req["runId"] = json!(running_a_id);
    running_req["owner"] = json!(owner_a);
    write_run(
        &fixture.runs_dir(),
        running_a_id,
        running_req,
        Some(running_results(running_a_id, "stage-a")),
    );

    // Seed Project B with 1 vs 2 unrelated historical terminal runs.
    for idx in 0..unrelated_project_b_runs {
        write_settled_passed_run(
            &runs_dir_b,
            &root_b,
            &format!("test-proj-b-hist-{idx}"),
            &owner_b,
            &format!("2026-12-14T08:0{idx}:00.000Z"),
            &format!("2026-12-14T08:0{idx}:30.000Z"),
        );
    }

    // Create one registered run in Project A that starts Running with its unbound
    // launcher observation captured, and will transition to terminal Passed on disk.
    let finishing_id = format!("test-{}", Uuid::new_v4());
    let finishing_key = format!("finishing-obs-{unrelated_project_b_runs}");
    let finishing_cmd = "node scripts/test-launcher.mjs full";
    fixture.state.note_engram_command_started(
        &owner_a,
        &EngramObservationProvenance::Ambient,
        &finishing_key,
        Some(finishing_cmd),
        Some(&fixture.root.to_string_lossy()),
    );
    let mut finishing_req = full_request(
        &fs::canonicalize(&fixture.root).unwrap(),
        &test_run_timestamp(),
    );
    finishing_req["runId"] = json!(finishing_id);
    finishing_req["owner"] = json!(owner_a);
    let finishing_dir = write_run(
        &fixture.runs_dir(),
        &finishing_id,
        finishing_req,
        Some(running_results(&finishing_id, "stage-1")),
    );
    fixture
        .state
        .register_test_run(
            &owner_a,
            registration_request(&finishing_id, &finishing_dir),
        )
        .unwrap();
    let t0 = std::time::Instant::now();
    fixture
        .state
        .refresh_test_runs_from_with_clock("initial", &|| t0);
    fixture.state.note_engram_command_finished_with_capture(
        &owner_a,
        &EngramObservationProvenance::Ambient,
        &finishing_key,
        finishing_cmd,
        &format!("RUN {}", test_run_display_path(&finishing_dir)),
        Some(EngramCommandExit::Code(0)),
        false,
    );
    // Add the TEST_RUN_TERMINAL_RUNS_PER_PROJECT-th safe terminal run in Project A now
    // that `finishing_id`'s observation is merged into the Running artifact.
    let fill_last_key = format!("compact-native-last-{unrelated_project_b_runs}");
    fixture.state.note_engram_command_started(
        &owner_a,
        &EngramObservationProvenance::Ambient,
        &fill_last_key,
        Some("cargo test"),
        Some(&fixture.root.to_string_lossy()),
    );
    fixture.state.observe_test_command_end(
        &owner_a,
        &EngramObservationProvenance::Ambient,
        &fill_last_key,
        Some(EngramCommandExit::Code(0)),
    );
    assert_eq!(compacted_ids(&fixture).len(), 0);
    {
        let inner = fixture.state.inner.lock().unwrap();
        let card = inner
            .test_run_cards
            .get(&finishing_id)
            .expect("finishing run should have a live transcript card before transitioning");
        assert!(
            !card.terminal,
            "card must start non-terminal so its transition exercises card-released compaction scoping"
        );
    }

    // Now transition the single carded registered Project A run to terminal Passed.
    let mut done_results = passed_results();
    done_results["runId"] = json!(finishing_id);
    done_results["ended"] = json!(test_run_timestamp());
    fs::write(finishing_dir.join("results.json"), done_results.to_string()).unwrap();

    TEST_RUN_COMPACTION_CANDIDATES_EXAMINED.with(|c| c.set(0));
    TEST_RUN_LOCKED_FULL_SUMMARIES.with(|c| c.set(0));
    TEST_RUN_CARD_MAP_FULL_SCANS.with(|c| c.set(0));

    fixture
        .state
        .refresh_test_runs_from_with_clock("active", &|| t0 + Duration::from_secs(2));

    assert_eq!(
        TEST_RUN_LOCKED_FULL_SUMMARIES.with(|c| c.get()),
        0,
        "project-scoped terminal compaction must not call test_run_full_summaries_locked"
    );
    assert_eq!(
        TEST_RUN_CARD_MAP_FULL_SCANS.with(|c| c.get()),
        0,
        "carded terminal transition must update attention and card owners without scanning test_run_cards"
    );
    assert!(
        fixture
            .state
            .inner
            .lock()
            .unwrap()
            .test_run_cards
            .get(&finishing_id)
            .is_some_and(|card| card.terminal),
        "finishing run card should transition to terminal"
    );
    assert_eq!(
        compacted_ids(&fixture).len(),
        1,
        "transitioning a terminal safe run past TEST_RUN_TERMINAL_RUNS_PER_PROJECT must compact the oldest eligible run in Project A"
    );
    TEST_RUN_COMPACTION_CANDIDATES_EXAMINED.with(|c| c.get())
}

#[test]
fn single_terminal_delta_scopes_compaction_to_affected_project() {
    let one = measure_single_terminal_project_compaction(1);
    let two = measure_single_terminal_project_compaction(2);
    assert_eq!(
        one, two,
        "terminal delta compaction in Project A must not examine unrelated historical runs in Project B (1 vs 2)"
    );
    assert!(
        one <= TEST_RUN_TERMINAL_RUNS_PER_PROJECT + 2,
        "only the terminal runs in Project A (plus the finishing run's merged observation, excluding Project B and Project A's non-terminal Running run) should be examined; got {one}"
    );
}

fn measure_localized_registration_delta(unrelated_history_count: usize) -> (usize, usize) {
    let fixture = RunFixture::new(&format!("delta-reg-update-{unrelated_history_count}"));
    let owner = running_owner(
        &fixture,
        &format!("delta-reg-owner-{unrelated_history_count}"),
    );
    for idx in 0..unrelated_history_count {
        write_settled_passed_run(
            &fixture.runs_dir(),
            &fixture.root,
            &format!("test-reg-hist-{idx}"),
            &owner,
            &format!("2026-12-14T09:0{idx}:00.000Z"),
            &format!("2026-12-14T09:0{idx}:30.000Z"),
        );
    }
    let (target_id, _, target_dir) = registered_alias(
        &fixture,
        &owner,
        &format!("target-reg-{unrelated_history_count}"),
    );
    let mut results = passed_results();
    results["runId"] = json!(target_id);
    fs::write(target_dir.join("results.json"), results.to_string()).unwrap();

    let t0 = std::time::Instant::now();
    fixture
        .state
        .refresh_test_runs_from_with_clock("initial", &|| t0);

    // Mutate only the target run's registration without touching disk.
    {
        let mut inner = fixture.state.inner.lock().unwrap();
        inner.test_run_registrations.update(&target_id, |reg| {
            reg.stage_names = vec!["localized-stage".to_owned()];
        });
    }

    TEST_RUN_COLLECT_SCANNED_OFF_LOCK.with(|c| c.set(0));
    fixture
        .state
        .refresh_test_runs_from_with_clock("active", &|| t0 + Duration::from_secs(2));

    let full_off_lock = TEST_RUN_COLLECT_SCANNED_OFF_LOCK.with(|c| c.get());
    let (traces, _) = fixture.state.test_run_phase_traces.recent_rescans(1);
    let scanned = traces[0].rescan.as_ref().unwrap().scanned;

    let updated = fixture
        .summaries()
        .into_iter()
        .find(|run| run.run_id == target_id)
        .expect("target run present");
    assert_eq!(
        updated.registration.planned_stage_names,
        vec!["localized-stage".to_owned()]
    );
    (full_off_lock, scanned)
}

#[test]
fn localized_registration_update_reprojects_only_affected_indexed_run() {
    let one = measure_localized_registration_delta(1);
    let two = measure_localized_registration_delta(2);
    assert_eq!(one, (0, 1));
    assert_eq!(two, (0, 1));
}

fn measure_concurrent_registration_during_delta_scan(
    unrelated_history_count: usize,
) -> (usize, usize) {
    let fixture = RunFixture::new(&format!(
        "delta-concurrent-registration-{unrelated_history_count}"
    ));
    let owner = running_owner(
        &fixture,
        &format!("delta-concurrent-reg-owner-{unrelated_history_count}"),
    );

    // Seed 1 vs 2 unrelated historical runs + ambient observations to verify
    // neither partial-cut validation nor late dirty-run projection walks all
    // historical entries/observations under StateInner.
    for idx in 0..unrelated_history_count {
        write_settled_passed_run(
            &fixture.runs_dir(),
            &fixture.root,
            &format!("test-conc-hist-{idx}"),
            &owner,
            &format!("2026-12-14T08:0{idx}:00.000Z"),
            &format!("2026-12-14T08:0{idx}:30.000Z"),
        );
        let obs_key = format!("conc-hist-obs-{unrelated_history_count}-{idx}");
        fixture.state.note_engram_command_started(
            &owner,
            &EngramObservationProvenance::Ambient,
            &obs_key,
            Some("cargo test"),
            Some(&fixture.root.to_string_lossy()),
        );
        fixture.state.observe_test_command_end(
            &owner,
            &EngramObservationProvenance::Ambient,
            &obs_key,
            Some(EngramCommandExit::Code(0)),
        );
    }

    let run_a_id = format!("test-{}", Uuid::new_v4());
    let mut req_a = full_request(
        &fs::canonicalize(&fixture.root).unwrap(),
        &test_run_timestamp(),
    );
    req_a["runId"] = json!(run_a_id);
    req_a["owner"] = json!(owner);
    let dir_a = write_run(
        &fixture.runs_dir(),
        &run_a_id,
        req_a,
        Some(running_results(&run_a_id, "stage-1")),
    );

    let run_b_id = format!("test-{}", Uuid::new_v4());
    let mut req_b = full_request(
        &fs::canonicalize(&fixture.root).unwrap(),
        &test_run_timestamp(),
    );
    req_b["runId"] = json!(run_b_id);
    req_b["owner"] = json!(owner);
    let dir_b = write_run(
        &fixture.runs_dir(),
        &run_b_id,
        req_b,
        Some(running_results(&run_b_id, "stage-b1")),
    );

    let t0 = std::time::Instant::now();
    fixture
        .state
        .refresh_test_runs_from_with_clock("initial", &|| t0);
    assert_eq!(
        fixture
            .summary(&run_b_id)
            .registration
            .registration_state
            .as_deref(),
        Some("discovered"),
        "run B starts unregistered"
    );

    // Update only run A on disk so the delta scan selects only run A (different
    // byte length than stage-1 so the file stamp changes even on equal mtime).
    fs::write(
        dir_a.join("results.json"),
        running_results(&run_a_id, "stage-2-progress").to_string(),
    )
    .unwrap();

    // Complete run B's registration AND start an unrelated host observation
    // after run A's delta cut is prepared and before run A commits, using the
    // delta-preserving hook so the delta branch genuinely executes.
    let state_clone = fixture.state.clone();
    let owner_clone = owner.clone();
    let root_str = fixture.root.to_string_lossy().into_owned();
    let run_b_clone = run_b_id.clone();
    let dir_b_clone = dir_b.clone();
    TEST_RUN_DELTA_PROJECTION_PREPARED.with(|slot| {
        *slot.borrow_mut() = Some(Box::new(move || {
            state_clone
                .register_test_run(
                    &owner_clone,
                    registration_request(&run_b_clone, &dir_b_clone),
                )
                .unwrap();
            state_clone.note_engram_command_started(
                &owner_clone,
                &EngramObservationProvenance::Ambient,
                "concurrent-unrelated-obs",
                Some("cargo test"),
                Some(&root_str),
            );
        }));
    });

    TEST_RUN_COLLECT_SCANNED_OFF_LOCK.with(|c| c.set(0));
    TEST_PROJECTION_CUT_ROW_CHECKS.with(|c| c.set(0));
    TEST_TEST_RUN_ASSOCIATION_VISITS.with(|c| c.set(0));

    fixture
        .state
        .refresh_test_runs_from_with_clock("active", &|| t0 + Duration::from_secs(2));

    assert_eq!(
        TEST_RUN_COLLECT_SCANNED_OFF_LOCK.with(|c| c.get()),
        0,
        "concurrent registration test must execute the delta scan path"
    );
    let (traces, _) = fixture.state.test_run_phase_traces.recent_rescans(1);
    assert_eq!(
        traces[0].rescan.as_ref().unwrap().scanned,
        1,
        "delta scan must initially scan only run A"
    );
    let cut_row_checks = TEST_PROJECTION_CUT_ROW_CHECKS.with(|c| c.get());
    let assoc_visits = TEST_TEST_RUN_ASSOCIATION_VISITS.with(|c| c.get());

    // Run B's concurrent registration must already be published immediately
    // by A's delta commit (before any follow-up tick).
    assert_eq!(
        fixture
            .summary(&run_b_id)
            .registration
            .registration_state
            .as_deref(),
        Some("registered"),
        "concurrent registration of run B during run A's delta scan must be projected and published"
    );
    assert_eq!(
        fixture.summary(&run_a_id).current_stage.as_deref(),
        Some("stage-2-progress")
    );
    // Run one unchanged follow-up tick to confirm the baseline stays sound.
    fixture
        .state
        .refresh_test_runs_from_with_clock("active", &|| t0 + Duration::from_secs(4));
    assert_eq!(
        fixture
            .summary(&run_b_id)
            .registration
            .registration_state
            .as_deref(),
        Some("registered")
    );
    (cut_row_checks, assoc_visits)
}

#[test]
fn concurrent_registration_during_delta_scan_is_not_swallowed_by_baseline() {
    let one = measure_concurrent_registration_during_delta_scan(1);
    let two = measure_concurrent_registration_during_delta_scan(2);
    assert_eq!(
        one, two,
        "partial-cut validation and late dirty-run projection must stay bounded as unrelated history grows (1 vs 2)"
    );
}

#[test]
fn history_overlay_preserves_scanned_once_and_first_registration_project() {
    // Part 1: scanned_once false -> true on a retained-only history (empty overlay)
    // must refresh the history cut rather than project a stale base with scanned_once=false.
    {
        let fixture = RunFixture::new("delta-overlay-scanned-once");
        let run_id = format!("test-{}", Uuid::new_v4());
        let retained_dir = fixture.runs_dir().join(&run_id);
        let summary = TestRunSummary {
            registration: TestRunRegistrationView::default(),
            run_id: run_id.clone(),
            project_id: Some(fixture.project_id.clone()),
            worktree: test_run_display_path(&fixture.root),
            run_dir: test_run_display_path(&retained_dir),
            preset: TestRunPreset::Full,
            command: None,
            command_truncated: false,
            detached: Some(false),
            state: TestRunState::Running,
            unknown_reason: None,
            interrupted: false,
            current_stage: Some("stage-1".to_owned()),
            stages: Vec::new(),
            owner_session_id: None,
            notify_to: None,
            notify_session_id: None,
            started_at: Some(test_run_timestamp()),
            ended_at: None,
            exit_code: None,
            error: None,
            detail_version: None,
        };
        {
            let mut inner = fixture.state.inner.lock().unwrap();
            inner.test_runs.scanned_once = false;
            inner.test_run_compacted.insert(
                run_id.clone(),
                TestRunCompacted {
                    compacted: false,
                    request_identity: None,
                    request_stamp: None,
                    results_stamp: None,
                    registration: None,
                    observations: Vec::new(),
                    artifact_unavailable: false,
                    artifact_conflict: false,
                    summary: test_run_minimal_summary(summary),
                    reason: "retained before first scan".to_owned(),
                },
            );
            // Warm the history projection before the initial scan.
            let before_cut = fixture.state.test_run_history_projection_locked(&inner);
            let before_run = before_cut
                .value()
                .runs
                .iter()
                .find(|r| r.run_id == run_id)
                .expect("retained run visible before scan");
            assert_eq!(before_run.state, TestRunState::Running);
        }

        // Initial scan finds no artifact on disk and flips scanned_once false -> true.
        let t0 = std::time::Instant::now();
        fixture
            .state
            .refresh_test_runs_from_with_clock("initial", &|| t0);

        let after_cut = {
            let inner = fixture.state.inner.lock().unwrap();
            assert!(inner.test_runs.scanned_once);
            fixture.state.test_run_history_projection_locked(&inner)
        };
        let after_run = after_cut
            .value()
            .runs
            .iter()
            .find(|r| r.run_id == run_id)
            .expect("retained run visible after scan");
        assert_eq!(
            after_run.state,
            TestRunState::Unknown,
            "retained missing-artifact run must flip to Unknown once scanned_once is true"
        );
        assert_eq!(
            after_run.unknown_reason,
            Some(TestRunUnknownReason::ResultsUnreadable)
        );
    }

    // Part 2: first registration for an existing project P (not referenced by any
    // registration when the base history cut was warmed) on a linked worktree
    // discovered under project B must resolve to authoritative project P in the
    // overlaid history projection and overview, matching the live index.
    {
        let fixture = RunFixture::new("delta-overlay-first-project-reg");
        // Create a linked worktree under the same Git common dir as `fixture.root`,
        // and register a second project P rooted at that linked worktree.
        let linked_root = fixture.root.parent().unwrap().join("linked-worktree-p");
        let git_wt_dir = fixture.root.join(".git").join("worktrees").join("wt-p");
        fs::create_dir_all(&linked_root).unwrap();
        fs::create_dir_all(git_wt_dir.join("review-runs")).unwrap();
        fs::write(
            git_wt_dir.join("gitdir"),
            format!("{}\n", linked_root.join(".git").display()),
        )
        .unwrap();
        fs::write(git_wt_dir.join("commondir"), "../..\n").unwrap();
        fs::write(
            linked_root.join(".git"),
            format!("gitdir: {}\n", git_wt_dir.display()),
        )
        .unwrap();
        let project_p = fixture
            .state
            .create_project(CreateProjectRequest {
                name: Some("project-p".to_owned()),
                root_path: linked_root.to_string_lossy().into_owned(),
                remote_id: default_local_remote_id(),
            })
            .unwrap()
            .project_id;
        let owner_p =
            create_test_project_session(&fixture.state, Agent::Codex, &project_p, &linked_root);

        // Initial scan + warm base history cut BEFORE project P has any registration.
        let t0 = std::time::Instant::now();
        fixture
            .state
            .refresh_test_runs_from_with_clock("initial", &|| t0);
        {
            let inner = fixture.state.inner.lock().unwrap();
            let _ = fixture.state.test_run_history_projection_locked(&inner);
        }

        // Write a run in the main repo's review-runs (discovered under fixture.project_id)
        // and register it from owner_p (project_p), admitted via shared Git common dir.
        let run_id = format!("test-{}", Uuid::new_v4());
        let mut req = full_request(
            &fs::canonicalize(&fixture.root).unwrap(),
            &test_run_timestamp(),
        );
        req["runId"] = json!(run_id);
        req["owner"] = json!(owner_p);
        let run_dir = write_run(
            &fixture.runs_dir(),
            &run_id,
            req,
            Some(running_results(&run_id, "stage-1")),
        );
        fixture
            .state
            .register_test_run(&owner_p, registration_request(&run_id, &run_dir))
            .unwrap();
        fixture
            .state
            .refresh_test_runs_from_with_clock("active", &|| t0 + Duration::from_secs(2));

        let live_summary = fixture.summary(&run_id);
        assert_eq!(live_summary.project_id.as_deref(), Some(project_p.as_str()));

        let cut = {
            let inner = fixture.state.inner.lock().unwrap();
            fixture.state.test_run_history_projection_locked(&inner)
        };
        let value = cut.value();
        let history_run = value
            .runs
            .iter()
            .find(|r| r.run_id == run_id)
            .expect("overlaid run present in history projection");
        assert_eq!(
            history_run.project_id.as_deref(),
            Some(project_p.as_str()),
            "overlaid history cut must keep authoritative registered project P"
        );
        assert!(
            value
                .overview
                .projects
                .iter()
                .any(
                    |bucket| bucket.project_id.as_deref() == Some(project_p.as_str())
                        && bucket.counts.running == 1
                ),
            "overview project bucket must agree with live index for newly registered project P"
        );
    }
}

fn measure_removed_artifact_fallback_visits(unrelated_project_b_obs: usize) -> usize {
    let fixture = RunFixture::new(&format!("delta-fallback-visits-{unrelated_project_b_obs}"));
    let owner_a = running_owner(&fixture, &format!("owner-a-{unrelated_project_b_obs}"));
    let (project_b, root_b, _runs_dir_b) = create_second_project(&fixture, "project-b");
    let owner_b = create_test_project_session(&fixture.state, Agent::Codex, &project_b, &root_b);

    // Seed 1 vs 2 unrelated terminal observations in Project B.
    for idx in 0..unrelated_project_b_obs {
        let key = format!("proj-b-obs-{idx}");
        fixture.state.note_engram_command_started(
            &owner_b,
            &EngramObservationProvenance::Ambient,
            &key,
            Some("cargo test"),
            Some(&root_b.to_string_lossy()),
        );
        fixture.state.observe_test_command_end(
            &owner_b,
            &EngramObservationProvenance::Ambient,
            &key,
            Some(EngramCommandExit::Code(0)),
        );
    }

    // Create a validated unbound registered run in Project A, then remove its
    // artifact directory so compaction resolves its execution alias via the
    // removed-artifact fallback.
    let (removed_id, _, removed_dir) = registered_alias(
        &fixture,
        &owner_a,
        &format!("removed-artifact-{unrelated_project_b_obs}"),
    );
    fs::remove_dir_all(&removed_dir).unwrap();

    // Also add one running run in Project A that will transition to terminal Passed.
    let finishing_id = format!("test-{}", Uuid::new_v4());
    let mut finishing_req = full_request(
        &fs::canonicalize(&fixture.root).unwrap(),
        &test_run_timestamp(),
    );
    finishing_req["runId"] = json!(finishing_id);
    finishing_req["owner"] = json!(owner_a);
    let finishing_dir = write_run(
        &fixture.runs_dir(),
        &finishing_id,
        finishing_req,
        Some(running_results(&finishing_id, "stage-1")),
    );

    let t0 = std::time::Instant::now();
    fixture
        .state
        .refresh_test_runs_from_with_clock("initial", &|| t0);
    // Confirm the removed artifact is no longer indexed while its registration
    // and observation remain retained.
    assert!(
        fixture
            .state
            .inner
            .lock()
            .unwrap()
            .test_runs
            .entries
            .with_run_id(&removed_id)
            .next()
            .is_none()
    );

    // Transition finishing_id to terminal Passed to trigger Project A scoped compaction.
    let mut done_results = passed_results();
    done_results["runId"] = json!(finishing_id);
    done_results["ended"] = json!(test_run_timestamp());
    fs::write(finishing_dir.join("results.json"), done_results.to_string()).unwrap();

    TEST_TEST_RUN_ASSOCIATION_VISITS.with(|c| c.set(0));
    fixture
        .state
        .refresh_test_runs_from_with_clock("active", &|| t0 + Duration::from_secs(2));
    TEST_TEST_RUN_ASSOCIATION_VISITS.with(|c| c.get())
}

#[test]
fn scoped_compaction_removed_artifact_fallback_bounds_observation_visits() {
    let one = measure_removed_artifact_fallback_visits(1);
    let two = measure_removed_artifact_fallback_visits(2);
    assert_eq!(
        one, two,
        "removed-artifact fallback during scoped compaction must not scan unrelated Project B observations (1 vs 2)"
    );
}

#[test]
fn compacted_run_card_is_tracked_for_incremental_pruning() {
    let fixture = RunFixture::new("delta-compacted-card-prune");
    fixture.state.ensure_test_run_cards_epoch();
    let owner = running_owner(&fixture, "delta-compacted-card-owner");

    // Create a carded terminal registered run that will be the oldest eligible
    // run when we exceed TEST_RUN_TERMINAL_RUNS_PER_PROJECT.
    let (oldest_id, _, oldest_dir) = registered_alias(&fixture, &owner, "oldest-carded-run");
    // Ensure it starts after the card epoch and has a terminal card.
    let mut oldest_results = passed_results();
    oldest_results["runId"] = json!(oldest_id);
    oldest_results["ended"] = json!("2026-12-14T00:00:01.000Z");
    fs::write(oldest_dir.join("results.json"), oldest_results.to_string()).unwrap();

    let t0 = std::time::Instant::now();
    fixture
        .state
        .refresh_test_runs_from_with_clock("initial", &|| t0);
    assert!(
        fixture
            .state
            .inner
            .lock()
            .unwrap()
            .test_run_cards
            .get(&oldest_id)
            .is_some_and(|card| card.terminal),
        "oldest run must have a terminal card before compaction"
    );

    // Push past TEST_RUN_TERMINAL_RUNS_PER_PROJECT with newer safe runs so
    // `oldest_id` gets compacted.
    fill_safe(&fixture, &owner, TEST_RUN_TERMINAL_RUNS_PER_PROJECT);
    fixture
        .state
        .refresh_test_runs_from_with_clock("active", &|| t0 + Duration::from_secs(2));

    let inner = fixture.state.inner.lock().unwrap();
    assert!(
        inner.test_run_compacted.contains_key(&oldest_id),
        "oldest carded run should be compacted"
    );
    assert!(
        inner.test_runs.unindexed_card_ids.contains(&oldest_id),
        "compacting a carded run must register its card in unindexed_card_ids for incremental pruning"
    );
}

#[test]
fn empty_overlay_history_cut_rebuilds_live_project_ids_after_project_creation() {
    let fixture = RunFixture::new("delta-overlay-new-project-after-warm");
    let t0 = std::time::Instant::now();
    fixture
        .state
        .refresh_test_runs_from_with_clock("initial", &|| t0);
    // Warm an empty-overlay history cut BEFORE project P exists.
    {
        let inner = fixture.state.inner.lock().unwrap();
        let _ = fixture.state.test_run_history_projection_locked(&inner);
    }

    // Create a linked-worktree project P sharing fixture.root's Git common dir.
    let linked_root = fixture
        .root
        .parent()
        .unwrap()
        .join("linked-worktree-late-p");
    let git_wt_dir = fixture
        .root
        .join(".git")
        .join("worktrees")
        .join("wt-late-p");
    fs::create_dir_all(&linked_root).unwrap();
    fs::create_dir_all(git_wt_dir.join("review-runs")).unwrap();
    fs::write(
        git_wt_dir.join("gitdir"),
        format!("{}\n", linked_root.join(".git").display()),
    )
    .unwrap();
    fs::write(git_wt_dir.join("commondir"), "../..\n").unwrap();
    fs::write(
        linked_root.join(".git"),
        format!("gitdir: {}\n", git_wt_dir.display()),
    )
    .unwrap();
    let project_p = fixture
        .state
        .create_project(CreateProjectRequest {
            name: Some("project-late-p".to_owned()),
            root_path: linked_root.to_string_lossy().into_owned(),
            remote_id: default_local_remote_id(),
        })
        .unwrap()
        .project_id;
    let owner_p =
        create_test_project_session(&fixture.state, Agent::Codex, &project_p, &linked_root);

    // Capture history after creating P (no registrations for P yet): the empty
    // overlay must rebuild `live_project_ids` instead of certifying the new
    // project stamp with the old project set.
    {
        let inner = fixture.state.inner.lock().unwrap();
        let _ = fixture.state.test_run_history_projection_locked(&inner);
    }

    // Register P's first run in fixture.runs_dir() (discovered under fixture.project_id).
    let run_id = format!("test-{}", Uuid::new_v4());
    let mut req = full_request(
        &fs::canonicalize(&fixture.root).unwrap(),
        &test_run_timestamp(),
    );
    req["runId"] = json!(run_id);
    req["owner"] = json!(owner_p);
    let run_dir = write_run(
        &fixture.runs_dir(),
        &run_id,
        req,
        Some(running_results(&run_id, "stage-1")),
    );
    fixture
        .state
        .register_test_run(&owner_p, registration_request(&run_id, &run_dir))
        .unwrap();
    fixture
        .state
        .refresh_test_runs_from_with_clock("active", &|| t0 + Duration::from_secs(2));

    let live_summary = fixture.summary(&run_id);
    assert_eq!(live_summary.project_id.as_deref(), Some(project_p.as_str()));
    let cut = {
        let inner = fixture.state.inner.lock().unwrap();
        fixture.state.test_run_history_projection_locked(&inner)
    };
    let value = cut.value();
    let history_run = value
        .runs
        .iter()
        .find(|r| r.run_id == run_id)
        .expect("run present in history projection");
    assert_eq!(
        history_run.project_id.as_deref(),
        Some(project_p.as_str()),
        "history projection must retain authoritative project P created after initial cut"
    );
}

#[test]
fn full_rescan_fallback_invalidates_stale_exact_reference_baseline() {
    let fixture = RunFixture::new("delta-full-fallback-stale-exact-ref");
    let original_owner = running_owner(&fixture, "original-owner-session");
    let other_session = running_owner(&fixture, "other-session");

    let run_id = format!("test-{}", Uuid::new_v4());
    let mut req = full_request(
        &fs::canonicalize(&fixture.root).unwrap(),
        "2026-12-14T08:00:00.000Z",
    );
    req["runId"] = json!(run_id);
    req["owner"] = json!(original_owner);
    let mut results = passed_results();
    results["runId"] = json!(run_id);
    results["ended"] = json!("2026-12-14T08:01:00.000Z");
    write_run(&fixture.runs_dir(), &run_id, req, Some(results));

    let t0 = std::time::Instant::now();
    // Run a forced full rescan while removing `original_owner` after the full
    // cut is prepared and before commit, so `matches` is false and the live
    // fallback resolves `owner_session_id` to `None`.
    let state_clone = fixture.state.clone();
    let removed_id = original_owner.clone();
    TEST_RUN_PROJECTION_PREPARED.with(|slot| {
        *slot.borrow_mut() = Some(Box::new(move || {
            let mut inner = state_clone.inner.lock().unwrap();
            let idx = inner.find_session_index(&removed_id).unwrap();
            inner.sessions.remove(idx);
        }));
    });
    fixture
        .state
        .refresh_test_runs_from_with_clock("direct", &|| t0);
    assert_eq!(
        fixture.summary(&run_id).owner_session_id,
        None,
        "live fallback leaves owner unresolved after original session removal"
    );

    // Rename `other_session` to the old `original_owner` string; the next
    // unchanged tick must NOT fast-commit stale `all_refs_exact_ids = true`
    // and must resolve the owner by name to `other_session`.
    {
        let mut inner = fixture.state.inner.lock().unwrap();
        let idx = inner.find_session_index(&other_session).unwrap();
        inner.session_mut_by_index(idx).unwrap().session.name = original_owner.clone();
    }
    fixture
        .state
        .refresh_test_runs_from_with_clock("active", &|| t0 + Duration::from_secs(2));
    assert_eq!(
        fixture.summary(&run_id).owner_session_id.as_deref(),
        Some(other_session.as_str()),
        "stale exact-ref baseline from a failed full cut must not suppress name resolution"
    );
}

fn measure_scoped_compaction_intersection_visits(
    unrelated_project_b_terminal_runs: usize,
) -> usize {
    let fixture = RunFixture::new(&format!(
        "delta-compaction-intersection-{unrelated_project_b_terminal_runs}"
    ));
    let owner_a = running_owner(
        &fixture,
        &format!("owner-a-{unrelated_project_b_terminal_runs}"),
    );
    let (project_b, root_b, runs_dir_b) = create_second_project(&fixture, "project-b");
    let owner_b = create_test_project_session(&fixture.state, Agent::Codex, &project_b, &root_b);

    // Give Project A more registrations (4) than total terminal artifact runs
    // across all projects, so the old global terminal_artifact_runs branch
    // would have walked Project B's terminal artifact runs.
    for idx in 0..4 {
        let reg_id = format!("test-{}", Uuid::new_v4());
        let mut req = full_request(
            &fs::canonicalize(&fixture.root).unwrap(),
            &test_run_timestamp(),
        );
        req["runId"] = json!(reg_id);
        req["owner"] = json!(owner_a);
        let dir = write_run(
            &fixture.runs_dir(),
            &reg_id,
            req,
            Some(running_results(&reg_id, &format!("stage-a-{idx}"))),
        );
        fixture
            .state
            .register_test_run(&owner_a, registration_request(&reg_id, &dir))
            .unwrap();
    }

    // Seed 1 vs 2 unrelated registered terminal artifact runs in Project B.
    for idx in 0..unrelated_project_b_terminal_runs {
        let b_id = format!("test-{}", Uuid::new_v4());
        let b_key = format!("proj-b-term-art-{unrelated_project_b_terminal_runs}-{idx}");
        let cmd = "node scripts/test-launcher.mjs full";
        fixture.state.note_engram_command_started(
            &owner_b,
            &EngramObservationProvenance::Ambient,
            &b_key,
            Some(cmd),
            Some(&root_b.to_string_lossy()),
        );
        let mut req = full_request(&fs::canonicalize(&root_b).unwrap(), &test_run_timestamp());
        req["runId"] = json!(b_id);
        req["owner"] = json!(owner_b);
        let mut results = passed_results();
        results["runId"] = json!(b_id);
        results["ended"] = json!(test_run_timestamp());
        let dir = write_run(&runs_dir_b, &b_id, req, Some(results));
        fixture
            .state
            .register_test_run(&owner_b, registration_request(&b_id, &dir))
            .unwrap();
        fixture.state.note_engram_command_finished_with_capture(
            &owner_b,
            &EngramObservationProvenance::Ambient,
            &b_key,
            cmd,
            &format!("RUN {}", test_run_display_path(&dir)),
            Some(EngramCommandExit::Code(0)),
            false,
        );
    }

    // Add one running run in Project A that will transition to terminal Passed.
    let finishing_id = format!("test-{}", Uuid::new_v4());
    let mut finishing_req = full_request(
        &fs::canonicalize(&fixture.root).unwrap(),
        &test_run_timestamp(),
    );
    finishing_req["runId"] = json!(finishing_id);
    finishing_req["owner"] = json!(owner_a);
    let finishing_dir = write_run(
        &fixture.runs_dir(),
        &finishing_id,
        finishing_req,
        Some(running_results(&finishing_id, "stage-1")),
    );

    let t0 = std::time::Instant::now();
    fixture
        .state
        .refresh_test_runs_from_with_clock("initial", &|| t0);

    // Transition Project A's run to terminal Passed to trigger scoped compaction.
    let mut done_results = passed_results();
    done_results["runId"] = json!(finishing_id);
    done_results["ended"] = json!(test_run_timestamp());
    fs::write(finishing_dir.join("results.json"), done_results.to_string()).unwrap();

    TEST_RUN_COMPACTION_INTERSECTION_VISITS.with(|c| c.set(0));
    fixture
        .state
        .refresh_test_runs_from_with_clock("active", &|| t0 + Duration::from_secs(2));
    TEST_RUN_COMPACTION_INTERSECTION_VISITS.with(|c| c.get())
}

#[test]
fn scoped_compaction_intersection_bounds_visits_when_project_a_has_more_registrations() {
    let one = measure_scoped_compaction_intersection_visits(1);
    let two = measure_scoped_compaction_intersection_visits(2);
    assert_eq!(
        one, two,
        "project-scoped compaction intersection must not visit unrelated Project B terminal artifact runs (1 vs 2)"
    );
}

fn measure_indexed_artifact_removal_work(unrelated_count: usize) -> (usize, usize, usize, usize) {
    let mut fixture = RunFixture::new(&format!(
        "delta-remove-terminal-fallback-compaction-{unrelated_count}"
    ));
    fixture.state.state_broadcast_mailbox = Some(Arc::new(StateBroadcastMailbox::default()));
    let owner = running_owner(
        &fixture,
        &format!("delta-remove-fallback-owner-{unrelated_count}"),
    );
    let (project_b, root_b, runs_dir_b) =
        create_second_project(&fixture, &format!("remove-proj-b-{unrelated_count}"));
    let owner_b = create_test_project_session(&fixture.state, Agent::Codex, &project_b, &root_b);

    // Seed unrelated indexed runs and unrelated observations in Project B so
    // any full observation scan or full entry-table scan during removal
    // fallback or alias restoration scales with `unrelated_count`.
    for idx in 0..unrelated_count {
        write_settled_passed_run(
            &runs_dir_b,
            &root_b,
            &format!("test-remove-b-{unrelated_count}-{idx}"),
            &owner_b,
            &format!("2026-12-14T06:0{idx}:00.000Z"),
            &format!("2026-12-14T06:0{idx}:30.000Z"),
        );
        let obs_key = format!("remove-b-obs-{unrelated_count}-{idx}");
        fixture.state.note_engram_command_started(
            &owner_b,
            &EngramObservationProvenance::Ambient,
            &obs_key,
            Some("cargo test"),
            Some(&root_b.to_string_lossy()),
        );
        fixture.state.observe_test_command_end(
            &owner_b,
            &EngramObservationProvenance::Ambient,
            &obs_key,
            Some(EngramCommandExit::Code(0)),
        );
    }

    // Create a durable unbound registered run with a matching terminal
    // observation whose terminal_digest is retained.
    let (target_id, _, target_dir) = registered_alias(
        &fixture,
        &owner,
        &format!("remove-terminal-fallback-obs-{unrelated_count}"),
    );
    // Also create a second indexed artifact with a live merged observation
    // alias so removing it exercises delta alias restoration without scanning
    // unrelated indexed entries.
    let (merged_id, merged_obs_id, merged_dir) = registered_alias(
        &fixture,
        &owner,
        &format!("remove-merged-alias-obs-{unrelated_count}"),
    );
    let t0 = std::time::Instant::now();
    fixture
        .state
        .refresh_test_runs_from_with_clock("initial", &|| t0);
    assert_eq!(
        fixture.summary(&merged_id).registration.superseded_run_ids,
        [merged_obs_id.clone()],
        "merged_id must supersede its observation before removal"
    );

    // Replace target_dir's results.json with a non-terminal running payload
    // and scan with `writer_alive = false` (`fixture.refresh(&[])`) so the
    // indexed entry settles to Unknown with a non-matching detail_version (its
    // terminal observation with a retained terminal_digest becomes separate
    // and counts toward the per-project cap).
    fs::write(
        target_dir.join("results.json"),
        running_results(&target_id, "stage-1").to_string(),
    )
    .unwrap();
    fixture.refresh(&[]);
    assert_eq!(fixture.summary(&target_id).state, TestRunState::Unknown);
    assert!(
        fixture
            .state
            .inner
            .lock()
            .unwrap()
            .test_runs
            .entries
            .with_run_id(&target_id)
            .next()
            .is_some(),
        "non-terminal dead-writer results.json must keep target_id indexed as Unknown before directory removal"
    );

    // Fill Project A to exactly TEST_RUN_TERMINAL_RUNS_PER_PROJECT eligible
    // terminal rows (the separated target observation + merged_id + N - 2 safe runs).
    fill_safe(&fixture, &owner, TEST_RUN_TERMINAL_RUNS_PER_PROJECT - 2);
    fixture
        .state
        .refresh_test_runs_from_with_clock("active", &|| t0 + Duration::from_secs(4));
    assert_eq!(compacted_ids(&fixture).len(), 0);

    // Remove both artifact directories in one delta scan:
    // - `target_dir` publishes its durable unbound registered fallback as
    //   terminal Passed, adding Project A to `compaction_affected_projects`
    //   and compacting 1 run;
    // - `merged_dir` loses its exact artifact correlation and restores its
    //   merged alias check without scanning unrelated indexed entries.
    fs::remove_dir_all(&target_dir).unwrap();
    fs::remove_dir_all(&merged_dir).unwrap();
    TEST_TEST_RUN_ASSOCIATION_VISITS.with(|c| c.set(0));
    TEST_RUN_FALLBACK_OBSERVATION_VISITS.with(|c| c.set(0));
    TEST_RUN_ALIAS_RESTORE_ENTRY_VISITS.with(|c| c.set(0));
    TEST_RUN_COMPACTION_RETIRE_PARSED_VISITS.with(|c| c.set(0));
    TEST_RUN_ENTRY_INSTALL_VISITS.with(|c| c.set(0));
    fixture
        .state
        .refresh_test_runs_from_with_clock("active", &|| t0 + Duration::from_secs(6));
    let assoc_visits = TEST_TEST_RUN_ASSOCIATION_VISITS.with(|c| c.get());
    let fallback_obs_visits = TEST_RUN_FALLBACK_OBSERVATION_VISITS.with(|c| c.get());
    let alias_entry_visits = TEST_RUN_ALIAS_RESTORE_ENTRY_VISITS.with(|c| c.get());
    let retire_parsed_visits = TEST_RUN_COMPACTION_RETIRE_PARSED_VISITS.with(|c| c.get());
    let entry_install_visits = TEST_RUN_ENTRY_INSTALL_VISITS.with(|c| c.get());
    let compacted = compacted_ids(&fixture);
    assert_eq!(
        compacted.len(),
        2,
        "removing target_dir and merged_dir publishes both terminal registered fallbacks (plus restored alias) and triggers project-scoped compaction"
    );
    assert!(
        compacted.contains(&target_id) || compacted.contains(&merged_id),
        "compaction must retire at least one removed-artifact registered fallback (compacted={compacted:?})"
    );
    assert_eq!(
        retire_parsed_visits, 0,
        "retiring a terminal registered fallback after its artifact directory disappeared must not visit unrelated parse-cache entries"
    );
    assert!(
        entry_install_visits > 0,
        "removing indexed artifacts must record container entry visits"
    );
    fixture
        .state
        .inner
        .lock()
        .unwrap()
        .test_runs
        .entries
        .assert_matches_from_scratch("after indexed artifact removal");
    (
        assoc_visits,
        fallback_obs_visits,
        alias_entry_visits,
        entry_install_visits,
    )
}

#[test]
fn removing_indexed_artifact_publishes_terminal_fallback_and_triggers_compaction() {
    let small = measure_indexed_artifact_removal_work(1);
    let large = measure_indexed_artifact_removal_work(3);
    assert_eq!(
        small, large,
        "indexed artifact removal fallback and alias restoration must not scale with unrelated observations or indexed entries (1 vs 3)"
    );
}

fn measure_scanner_terminal_retention_work(
    unrelated_project_b_runs: usize,
) -> (usize, usize, usize) {
    let fixture = RunFixture::new(&format!(
        "delta-scanner-terminal-retention-{unrelated_project_b_runs}"
    ));
    let owner_a = running_owner(
        &fixture,
        &format!("delta-scanner-retain-a-{unrelated_project_b_runs}"),
    );
    let (project_b, root_b, runs_dir_b) = create_second_project(
        &fixture,
        &format!("retain-proj-b-{unrelated_project_b_runs}"),
    );
    let owner_b = create_test_project_session(&fixture.state, Agent::Codex, &project_b, &root_b);

    // Seed unrelated Project B terminal runs and unrelated observations so any
    // unscoped compaction or full projection scales with `unrelated_project_b_runs`.
    for idx in 0..unrelated_project_b_runs {
        write_settled_passed_run(
            &runs_dir_b,
            &root_b,
            &format!("test-retain-b-{unrelated_project_b_runs}-{idx}"),
            &owner_b,
            &format!("2026-12-14T07:{idx:02}:00.000Z"),
            &format!("2026-12-14T07:{idx:02}:30.000Z"),
        );
        let obs_key = format!("retain-b-obs-{unrelated_project_b_runs}-{idx}");
        fixture.state.note_engram_command_started(
            &owner_b,
            &EngramObservationProvenance::Ambient,
            &obs_key,
            Some("cargo test"),
            Some(&root_b.to_string_lossy()),
        );
        fixture.state.observe_test_command_end(
            &owner_b,
            &EngramObservationProvenance::Ambient,
            &obs_key,
            Some(EngramCommandExit::Code(0)),
        );
    }

    // Fill Project A to exactly TEST_RUN_TERMINAL_RUNS_PER_PROJECT safe runs so
    // completing one more Project A run triggers compaction of 1 run in Project A.
    fill_safe(&fixture, &owner_a, TEST_RUN_TERMINAL_RUNS_PER_PROJECT);

    // Start a running launcher run in Project A whose provider observation is
    // still unfinished (launcher writes terminal results before provider ends).
    let command = "node scripts/test-launcher.mjs full";
    let key = format!("scanner-retain-live-{unrelated_project_b_runs}");
    fixture.state.note_engram_command_started(
        &owner_a,
        &EngramObservationProvenance::Ambient,
        &key,
        Some(command),
        Some(&fixture.root.to_string_lossy()),
    );
    let obs_id = fixture
        .state
        .inner
        .lock()
        .unwrap()
        .test_run_observations
        .values()
        .find(|row| row.tool_identity == sha256_hex(key.as_bytes()))
        .unwrap()
        .execution_id
        .clone();
    let run_id = format!("test-{}", Uuid::new_v4());
    let mut req = full_request(
        &fs::canonicalize(&fixture.root).unwrap(),
        &test_run_timestamp(),
    );
    req["runId"] = json!(run_id);
    req["owner"] = json!(owner_a);
    let run_dir = write_run(
        &fixture.runs_dir(),
        &run_id,
        req,
        Some(running_results(&run_id, "stage-1")),
    );
    fixture
        .state
        .register_test_run(&owner_a, registration_request(&run_id, &run_dir))
        .unwrap();
    fixture.state.observe_test_command_artifact(
        &owner_a,
        &EngramObservationProvenance::Ambient,
        &key,
        command,
        &format!("RUN {}", test_run_display_path(&run_dir)),
        false,
    );

    let t0 = std::time::Instant::now();
    fixture
        .state
        .refresh_test_runs_from_with_clock("initial", &|| t0);
    assert!(
        fixture
            .state
            .inner
            .lock()
            .unwrap()
            .test_run_observations
            .get(&obs_id)
            .expect("observation present")
            .summary
            .ended_at
            .is_none(),
        "provider observation must remain unfinished before launcher writes terminal results"
    );
    assert_eq!(compacted_ids(&fixture).len(), 0);

    // Launcher writes terminal results before the provider reports completion.
    let mut done = passed_results();
    done["runId"] = json!(run_id);
    done["ended"] = json!(test_run_timestamp());
    fs::write(run_dir.join("results.json"), done.to_string()).unwrap();

    TEST_TEST_RUN_FULL_PROJECTIONS.with(|c| c.set(0));
    TEST_RUN_LOCKED_FULL_SUMMARIES.with(|c| c.set(0));
    TEST_TEST_RUN_IDENTITY_CANDIDATES.with(|c| c.set(0));
    TEST_RUN_COMPACTION_CANDIDATES_EXAMINED.with(|c| c.set(0));
    TEST_TEST_RUN_TERMINAL_RETENTION_VISITS.with(|c| c.set(0));
    fixture
        .state
        .refresh_test_runs_from_with_clock("active", &|| t0 + Duration::from_secs(2));

    let full_projections = TEST_TEST_RUN_FULL_PROJECTIONS.with(|c| c.get());
    let locked_full_summaries = TEST_RUN_LOCKED_FULL_SUMMARIES.with(|c| c.get());
    let identity_candidates = TEST_TEST_RUN_IDENTITY_CANDIDATES.with(|c| c.get());
    let compaction_candidates = TEST_RUN_COMPACTION_CANDIDATES_EXAMINED.with(|c| c.get());
    let retention_visits = TEST_TEST_RUN_TERMINAL_RETENTION_VISITS.with(|c| c.get());
    assert!(
        retention_visits >= 1,
        "scanner must retain the unfinished artifact observation when terminal results arrive"
    );
    assert!(
        identity_candidates >= 1,
        "scanner terminal retention must publish via targeted TestRunIdentityIndex"
    );
    {
        let inner = fixture.state.inner.lock().unwrap();
        let retained = inner
            .test_run_observations
            .get(&obs_id)
            .expect("retained observation present");
        assert!(retained.summary.ended_at.is_some());
        assert!(
            retained
                .artifact
                .as_ref()
                .and_then(|artifact| artifact.terminal_digest.as_ref())
                .is_some()
        );
    }
    assert!(
        compaction_candidates >= TEST_RUN_TERMINAL_RUNS_PER_PROJECT,
        "scanner-driven terminal retention must still run Project A scoped compaction (candidates={compaction_candidates})"
    );
    (
        full_projections,
        locked_full_summaries,
        compaction_candidates,
    )
}

#[test]
fn scanner_terminal_retention_keeps_publication_and_compaction_scoped() {
    let small = measure_scanner_terminal_retention_work(1);
    let large = measure_scanner_terminal_retention_work(4);
    assert_eq!(
        small.1, 0,
        "scanner terminal retention must not call test_run_full_summaries_locked"
    );
    assert!(
        small.0 <= 1,
        "scanner terminal retention must not run an extra full projection beyond the single test-mode transport state serialization (got {})",
        small.0
    );
    assert_eq!(
        small, large,
        "scanner terminal retention publication and compaction must not scale with unrelated Project B runs (1 vs 4)"
    );
}

fn measure_background_observation_fence_compaction_candidates(
    unrelated_project_b_runs: usize,
) -> (usize, usize, usize) {
    let mut fixture = RunFixture::new(&format!(
        "delta-bg-obs-fence-compaction-{unrelated_project_b_runs}"
    ));
    let owner_a = running_owner(
        &fixture,
        &format!("delta-bg-fence-a-{unrelated_project_b_runs}"),
    );
    let (project_b, root_b, runs_dir_b) = create_second_project(
        &fixture,
        &format!("bg-fence-proj-b-{unrelated_project_b_runs}"),
    );
    let owner_b = create_test_project_session(&fixture.state, Agent::Codex, &project_b, &root_b);

    // Seed unrelated Project B terminal runs so any unscoped compaction pass
    // after observation-fence OR compaction-proof-fence settlement scales with
    // `unrelated_project_b_runs`.
    for idx in 0..unrelated_project_b_runs {
        write_settled_passed_run(
            &runs_dir_b,
            &root_b,
            &format!("test-bg-fence-b-{unrelated_project_b_runs}-{idx}"),
            &owner_b,
            &format!("2026-12-14T07:{idx:02}:00.000Z"),
            &format!("2026-12-14T07:{idx:02}:30.000Z"),
        );
    }

    // Fill Project A to exactly TEST_RUN_TERMINAL_RUNS_PER_PROJECT safe runs so
    // the next eligible Project A terminal run pushes Project A past the cap
    // and queues a `TestRunCompaction` proof fence.
    fill_safe(&fixture, &owner_a, TEST_RUN_TERMINAL_RUNS_PER_PROJECT);

    let command = "node scripts/test-launcher.mjs full";
    let key = format!("bg-fence-retain-live-{unrelated_project_b_runs}");
    fixture.state.note_engram_command_started(
        &owner_a,
        &EngramObservationProvenance::Ambient,
        &key,
        Some(command),
        Some(&fixture.root.to_string_lossy()),
    );
    let obs_id = fixture
        .state
        .inner
        .lock()
        .unwrap()
        .test_run_observations
        .values()
        .find(|row| row.tool_identity == sha256_hex(key.as_bytes()))
        .unwrap()
        .execution_id
        .clone();
    let run_id = format!("test-{}", Uuid::new_v4());
    let mut req = full_request(
        &fs::canonicalize(&fixture.root).unwrap(),
        &test_run_timestamp(),
    );
    req["runId"] = json!(run_id);
    req["owner"] = json!(owner_a);
    let run_dir = write_run(
        &fixture.runs_dir(),
        &run_id,
        req,
        Some(running_results(&run_id, "stage-1")),
    );
    fixture
        .state
        .register_test_run(&owner_a, registration_request(&run_id, &run_dir))
        .unwrap();

    let t0 = std::time::Instant::now();
    fixture
        .state
        .refresh_test_runs_from_with_clock("initial", &|| t0);
    assert_eq!(compacted_ids(&fixture).len(), 0);

    // Install a live background persistence channel so completing the terminal
    // observation and subsequently compacting Project A's oldest run both queue
    // real `PersistRequest::Fence` fences.
    let (persist_tx, persist_rx) = std::sync::mpsc::channel::<PersistRequest>();
    fixture.state.persist_tx = persist_tx;

    let mut done = passed_results();
    done["runId"] = json!(run_id);
    done["ended"] = json!(test_run_timestamp());
    fs::write(run_dir.join("results.json"), done.to_string()).unwrap();

    fixture.state.note_engram_command_finished_with_capture(
        &owner_a,
        &EngramObservationProvenance::Ambient,
        &key,
        command,
        &format!("RUN {}", test_run_display_path(&run_dir)),
        Some(EngramCommandExit::Code(0)),
        false,
    );
    fixture
        .state
        .refresh_test_runs_from_with_clock("active", &|| t0 + Duration::from_secs(2));

    // Complete the queued observation PersistFence as the background worker would.
    let mut completed_obs_fence = false;
    while let Ok(request) = persist_rx.try_recv() {
        if let PersistRequest::Fence(fence) = request {
            if matches!(&fence.target, PersistFenceTarget::TestRunObservation(_)) {
                completed_obs_fence = true;
            }
            fence.finish(Ok(()));
        }
    }
    assert!(
        completed_obs_fence,
        "terminal observation save under background persistence must enqueue an observation PersistFence"
    );
    assert!(
        !fixture
            .state
            .inner
            .lock()
            .unwrap()
            .test_runs
            .observations_durable
            .contains(&obs_id),
        "observation must stay pending until step_test_command_observation_persistence settles the fence"
    );

    // Step 1: settle the observation fence and run `step_test_run_compaction`.
    // Project A's 51st eligible run must trigger a scoped compaction proof fence
    // without visiting Project B.
    fixture.state.step_test_command_observation_persistence();
    {
        let inner = fixture.state.inner.lock().unwrap();
        assert!(
            inner.test_runs.observations_durable.contains(&obs_id),
            "settled observation fence must mark the observation durable"
        );
        assert!(
            inner.test_runs.compaction_examined_revision.is_some(),
            "settling a single observation fence must preserve compaction_examined_revision and queue scoped project compaction instead"
        );
        assert!(
            !inner.test_runs.pending_compaction_projects.is_empty(),
            "settling an observation fence must queue its affected project(s) for scoped compaction"
        );
    }

    TEST_RUN_COMPACTION_CANDIDATES_EXAMINED.with(|c| c.set(0));
    fixture.state.step_test_run_compaction();
    let pass1_candidates = TEST_RUN_COMPACTION_CANDIDATES_EXAMINED.with(|c| c.get());
    assert!(
        pass1_candidates >= TEST_RUN_TERMINAL_RUNS_PER_PROJECT,
        "first step_test_run_compaction must run scoped compaction for Project A (candidates={pass1_candidates})"
    );
    assert!(
        fixture
            .state
            .inner
            .lock()
            .unwrap()
            .test_runs
            .pending_compaction_projects
            .is_empty(),
        "first step_test_run_compaction must drain pending_compaction_projects"
    );

    // Complete the queued compaction-proof PersistFence produced by pass 1.
    let mut fenced_compaction: Option<(String, Vec<String>)> = None;
    while let Ok(request) = persist_rx.try_recv() {
        if let PersistRequest::Fence(fence) = request {
            if let PersistFenceTarget::TestRunCompaction(compacted) = &fence.target {
                fenced_compaction = Some((
                    compacted.summary.run_id.clone(),
                    compacted
                        .observations
                        .iter()
                        .map(|row| row.execution_id.clone())
                        .collect(),
                ));
            }
            fence.finish(Ok(()));
        }
    }
    let (fenced_run_id, fenced_obs_ids) = fenced_compaction.expect(
        "scoped compaction over Project A's limit must enqueue a TestRunCompaction proof fence",
    );
    assert!(
        !fixture
            .state
            .inner
            .lock()
            .unwrap()
            .test_runs
            .compactions_durable
            .contains(&fenced_run_id),
        "compaction proof must stay non-durable until step_test_run_compaction settles its fence"
    );

    // Warm the history projection base cut before settling the compaction
    // proof fence so we also verify standalone retirement + publication do not
    // force a full locked history capture under StateInner.
    let entries_stamp_before_retire = {
        let inner = fixture.state.inner.lock().unwrap();
        let _ = fixture.state.test_run_history_projection_locked(&inner);
        inner.test_runs.entries.stamp()
    };

    // Step 2: settle the compaction proof fence in `step_test_run_compaction`.
    // The durable proof must retire the fenced standalone observation's detail
    // without touching `entries` or scanning `parsed`, and keep both follow-up
    // selection and history cut publication bounded (never revisiting Project B).
    TEST_RUN_COMPACTION_CANDIDATES_EXAMINED.with(|c| c.set(0));
    TEST_RUN_COMPACTION_RETIRE_PARSED_VISITS.with(|c| c.set(0));
    TEST_RUN_HISTORY_CUT_CLONED_ROWS.with(|c| c.set(0));
    fixture.state.step_test_run_compaction();
    let pass2_candidates = TEST_RUN_COMPACTION_CANDIDATES_EXAMINED.with(|c| c.get());
    let retire_parsed_visits = TEST_RUN_COMPACTION_RETIRE_PARSED_VISITS.with(|c| c.get());
    let retire_history_cloned_rows = {
        let inner = fixture.state.inner.lock().unwrap();
        let _ = fixture.state.test_run_history_projection_locked(&inner);
        TEST_RUN_HISTORY_CUT_CLONED_ROWS.with(|c| c.get())
    };
    assert!(
        pass2_candidates >= TEST_RUN_TERMINAL_RUNS_PER_PROJECT,
        "second step_test_run_compaction must run follow-up scoped selection for Project A (candidates={pass2_candidates})"
    );
    assert_eq!(
        retire_parsed_visits, 0,
        "retiring a standalone host observation must not visit the parsed launcher cache"
    );
    {
        let inner = fixture.state.inner.lock().unwrap();
        assert_eq!(
            inner.test_runs.entries.stamp(),
            entries_stamp_before_retire,
            "retiring a standalone host observation must not mutate or restamp TestRunEntries"
        );
        assert!(
            inner.test_runs.compactions_durable.contains(&fenced_run_id),
            "settling the compaction proof fence must mark the fenced run's proof durable"
        );
        assert!(
            !inner.test_run_observations.contains_key(&fenced_run_id),
            "settling the compaction proof fence must retire the fenced standalone observation detail"
        );
        for obs_id in &fenced_obs_ids {
            assert!(
                !inner.test_run_observations.contains_key(obs_id),
                "settling the compaction proof fence must retire observation {obs_id}"
            );
        }
    }
    assert_eq!(
        compacted_ids(&fixture).len(),
        1,
        "settling the compaction proof fence must leave Project A's over-limit run durably compacted"
    );
    (
        pass1_candidates,
        pass2_candidates,
        retire_history_cloned_rows,
    )
}

#[test]
fn background_observation_fence_settlement_keeps_compaction_scoped_to_affected_project() {
    let small = measure_background_observation_fence_compaction_candidates(1);
    let large = measure_background_observation_fence_compaction_candidates(4);
    assert_eq!(
        small, large,
        "settling background observation and compaction-proof fences must keep both step_test_run_compaction passes and post-retirement history publication bounded to Project A without scaling with unrelated Project B runs (1 vs 4)"
    );
}

#[test]
fn background_compaction_fence_retires_registered_launcher_registration_and_observation() {
    let mut fixture = RunFixture::new("delta-bg-fence-retire-registered-launcher");
    let owner = running_owner(&fixture, "delta-bg-retire-launcher-owner");

    // Seed an oldest registered launcher run whose registration, merged
    // observation, and indexed entry are all live before fence settlement.
    let (oldest_id, oldest_obs_id, oldest_dir) =
        registered_alias(&fixture, &owner, "bg-retire-oldest-launcher");
    let mut oldest_results = passed_results();
    oldest_results["runId"] = json!(oldest_id);
    oldest_results["ended"] = json!("2026-12-14T00:00:01.000Z");
    fs::write(oldest_dir.join("results.json"), oldest_results.to_string()).unwrap();
    // Re-sync the observation's terminal_digest and ended_at with the updated
    // earliest timestamp so the launcher run remains eligible and oldest.
    fixture.refresh(&[]);
    {
        let mut inner = fixture.state.inner.lock().unwrap();
        let digest = inner
            .test_runs
            .entries
            .with_run_id(&oldest_id)
            .next()
            .and_then(|e| e.summary.detail_version.as_deref())
            .and_then(|v| v.strip_prefix("sha256:"))
            .unwrap()
            .to_owned();
        inner.test_run_observations.update(&oldest_obs_id, |row| {
            row.summary.ended_at = Some("2026-12-14T00:00:01.000Z".to_owned());
            if let Some(artifact) = &mut row.artifact {
                artifact.terminal_digest = Some(digest);
            }
            let terminal_identity = test_run_final_unbound_identity(row).unwrap();
            if let Some(proof) = &mut row.final_unbound_proof {
                proof.terminal_identity = terminal_identity;
            }
        });
    }

    // Fill Project A with TEST_RUN_TERMINAL_RUNS_PER_PROJECT - 1 newer safe
    // runs (total == TEST_RUN_TERMINAL_RUNS_PER_PROJECT), then switch to
    // background persistence before adding the over-limit run.
    fill_safe(&fixture, &owner, TEST_RUN_TERMINAL_RUNS_PER_PROJECT - 1);
    let t0 = std::time::Instant::now();
    fixture
        .state
        .refresh_test_runs_from_with_clock("initial", &|| t0);
    let oldest_native_dir = {
        let inner = fixture.state.inner.lock().unwrap();
        assert!(
            inner.test_run_registrations.contains_key(&oldest_id),
            "oldest launcher registration must be live before compaction settlement"
        );
        assert!(
            inner.test_run_observations.contains_key(&oldest_obs_id),
            "oldest launcher merged observation must be live before compaction settlement"
        );
        let native_dir = inner
            .test_runs
            .entries
            .with_run_id(&oldest_id)
            .next()
            .expect("oldest launcher entry must be indexed before compaction settlement")
            .disk
            .run_dir
            .clone();
        assert!(
            inner.test_runs.parsed.contains_key(&native_dir),
            "oldest launcher native run_dir must be present in parsed cache before compaction settlement"
        );
        native_dir
    };

    let (persist_tx, persist_rx) = std::sync::mpsc::channel::<PersistRequest>();
    fixture.state.persist_tx = persist_tx;

    // Add one newer safe run so Project A exceeds the cap and queues a
    // compaction proof fence for `oldest_id`.
    fixture.state.note_engram_command_started(
        &owner,
        &EngramObservationProvenance::Ambient,
        "bg-retire-over-limit",
        Some("cargo test"),
        Some(&fixture.root.to_string_lossy()),
    );
    fixture.state.observe_test_command_end(
        &owner,
        &EngramObservationProvenance::Ambient,
        "bg-retire-over-limit",
        Some(EngramCommandExit::Code(0)),
    );
    while let Ok(request) = persist_rx.try_recv() {
        if let PersistRequest::Fence(fence) = request {
            fence.finish(Ok(()));
        }
    }
    fixture.state.step_test_command_observation_persistence();
    fixture.state.step_test_run_compaction();

    let mut fenced_id = None;
    while let Ok(request) = persist_rx.try_recv() {
        if let PersistRequest::Fence(fence) = request {
            if let PersistFenceTarget::TestRunCompaction(compacted) = &fence.target {
                fenced_id = Some(compacted.summary.run_id.clone());
            }
            fence.finish(Ok(()));
        }
    }
    assert_eq!(
        fenced_id.as_deref(),
        Some(oldest_id.as_str()),
        "scoped compaction must fence the oldest registered launcher run"
    );

    TEST_RUN_COMPACTION_RETIRE_PARSED_VISITS.with(|c| c.set(0));
    fixture.state.step_test_run_compaction();
    assert_eq!(
        TEST_RUN_COMPACTION_RETIRE_PARSED_VISITS.with(|c| c.get()),
        1,
        "retiring an indexed launcher run must evict only its own native run_dir without scanning unrelated parsed cache entries"
    );
    let inner = fixture.state.inner.lock().unwrap();
    assert!(
        inner.test_runs.compactions_durable.contains(&oldest_id),
        "settling the proof fence must mark oldest_id durably compacted"
    );
    assert!(
        !inner.test_run_registrations.contains_key(&oldest_id),
        "settling the proof fence must retire oldest_id's live registration"
    );
    assert!(
        !inner.test_run_observations.contains_key(&oldest_obs_id),
        "settling the proof fence must retire oldest_id's live merged observation"
    );
    assert!(
        !inner.test_runs.entries.contains_run_id(&oldest_id),
        "settling the proof fence must remove oldest_id from TestRunEntries"
    );
    assert!(
        !inner.test_runs.parsed.contains_key(&oldest_native_dir),
        "settling the proof fence must evict oldest_id's native run_dir from the parsed cache"
    );
}

#[test]
fn scanner_terminal_retention_cross_project_merged_observation_does_not_queue_session_project() {
    let fixture = RunFixture::new("delta-retain-cross-project-merged");
    let project_a = fixture.project_id.clone();
    let root_b = fixture
        .root
        .parent()
        .unwrap()
        .join("retain-cross-merged-proj-b");
    fs::create_dir_all(&root_b).unwrap();
    init_run_fixture_git_repo(&root_b);
    let runs_dir_b = root_b.join(".git").join("review-runs");
    fs::create_dir_all(&runs_dir_b).unwrap();
    let project_b = create_test_project(&fixture.state, &root_b, "retain-cross-merged-proj-b");
    let owner_a = create_test_project_session(&fixture.state, Agent::Codex, &project_a, &root_b);
    let (runtime, _commands) = test_codex_runtime_handle("delta-retain-cross-owner-a");
    {
        let mut inner = fixture.state.inner.lock().unwrap();
        let index = inner.find_session_index(&owner_a).unwrap();
        inner.sessions[index].runtime = SessionRuntime::Codex(runtime);
    }

    // Session in Project A launches an unregistered launcher check in Project B's
    // worktree: the observation carries Project A's session project while the
    // launcher artifact belongs to Project B.
    let command = "node scripts/test-launcher.mjs full";
    let key = "cross-project-merged-retain";
    fixture.state.note_engram_command_started(
        &owner_a,
        &EngramObservationProvenance::Ambient,
        key,
        Some(command),
        Some(&root_b.to_string_lossy()),
    );
    let obs_id = fixture
        .state
        .inner
        .lock()
        .unwrap()
        .test_run_observations
        .values()
        .find(|row| row.tool_identity == sha256_hex(key.as_bytes()))
        .unwrap()
        .execution_id
        .clone();
    assert_eq!(
        fixture
            .state
            .inner
            .lock()
            .unwrap()
            .test_run_observations
            .get(&obs_id)
            .unwrap()
            .summary
            .project_id,
        Some(project_a.clone()),
        "observation starts with its owning session's Project A"
    );

    let run_id = format!("test-{}", Uuid::new_v4());
    let mut req = full_request(&fs::canonicalize(&root_b).unwrap(), &test_run_timestamp());
    req["runId"] = json!(run_id);
    req["owner"] = json!(owner_a);
    let mut done = passed_results();
    done["runId"] = json!(run_id);
    done["ended"] = json!(test_run_timestamp());
    let run_dir = write_run(&runs_dir_b, &run_id, req, Some(done));
    fixture.state.observe_test_command_artifact(
        &owner_a,
        &EngramObservationProvenance::Ambient,
        key,
        command,
        &format!("RUN {}", test_run_display_path(&run_dir)),
        false,
    );
    assert!(
        fixture
            .state
            .inner
            .lock()
            .unwrap()
            .test_run_observations
            .get(&obs_id)
            .unwrap()
            .artifact
            .is_some(),
        "observe_test_command_artifact must attach the Project B artifact to Project A's observation"
    );

    // Index the Project B artifact without running terminal retention yet by
    // calling an initial scan, then verify retention on a fresh unfinished row
    // queues ONLY Project B (never Project A's unrelated session project).
    let t0 = std::time::Instant::now();
    fixture
        .state
        .refresh_test_runs_from_with_clock("initial", &|| t0);
    {
        let mut inner = fixture.state.inner.lock().unwrap();
        // Reset the observation back to unfinished with its exact artifact
        // request_identity intact so we directly observe the project set queued
        // by `retain_test_command_artifact_terminals_for_projects_locked`.
        inner.test_run_observations.update(&obs_id, |row| {
            row.summary.state = TestRunState::Running;
            row.summary.ended_at = None;
            row.summary.detail_version = None;
            if let Some(artifact) = &mut row.artifact {
                artifact.terminal_digest = None;
            }
        });
        inner.test_runs.pending_compaction_projects.clear();
        inner.test_runs.pending_compaction_runs.clear();
        fixture
            .state
            .retain_test_command_artifact_terminals_for_runs_locked(&mut inner);
        assert!(
            inner.test_runs.pending_compaction_projects.is_empty(),
            "run-scoped terminal retention must not queue project-wide compaction"
        );
        assert_eq!(
            inner.test_runs.pending_compaction_runs,
            HashSet::from([obs_id.clone(), run_id.clone()]),
            "merged cross-project terminal retention must mark only the execution and its launcher run"
        );
        // Verify that Project A is not touched when those run marks execute:
        // obs_id is merged (no standalone summary) and run_id belongs to Project B.
        assert!(test_run_compaction_summary(&inner, &obs_id).is_none());
        assert_eq!(
            test_run_compaction_summary(&inner, &run_id).and_then(|s| s.project_id),
            Some(project_b),
            "merged cross-project terminal retention must resolve only to Project B and never Project A ({project_a})"
        );
    }
}

#[test]
fn observation_fence_settlement_skips_nonterminal_and_uses_canonical_project() {
    let mut fixture = RunFixture::new("delta-obs-fence-canonical-project");
    let owner_a = running_owner(&fixture, "delta-obs-fence-owner-a");
    let project_a = fixture.project_id.clone();
    let (project_b, root_b, runs_dir_b) = create_second_project(&fixture, "obs-fence-proj-b");
    let owner_b = create_test_project_session(&fixture.state, Agent::Codex, &project_b, &root_b);
    write_settled_passed_run(
        &runs_dir_b,
        &root_b,
        "test-obs-fence-b-0",
        &owner_b,
        "2026-12-14T07:00:00.000Z",
        "2026-12-14T07:00:30.000Z",
    );

    let t0 = std::time::Instant::now();
    fixture
        .state
        .refresh_test_runs_from_with_clock("initial", &|| t0);

    let (persist_tx, persist_rx) = std::sync::mpsc::channel::<PersistRequest>();
    fixture.state.persist_tx = persist_tx;

    // 1. Artifact-free Running host observation settling a background fence
    // must NOT queue any project for compaction.
    fixture.state.note_engram_command_started(
        &owner_a,
        &EngramObservationProvenance::Ambient,
        "running-artifact-free-fence",
        Some("cargo test"),
        Some(&fixture.root.to_string_lossy()),
    );
    while let Ok(request) = persist_rx.try_recv() {
        if let PersistRequest::Fence(fence) = request {
            fence.finish(Ok(()));
        }
    }
    fixture.state.step_test_command_observation_persistence();
    assert!(
        fixture
            .state
            .inner
            .lock()
            .unwrap()
            .test_runs
            .pending_compaction_projects
            .is_empty(),
        "settling an artifact-free Running host observation must not queue any project for compaction"
    );
    TEST_RUN_COMPACTION_CANDIDATES_EXAMINED.with(|c| c.set(0));
    fixture.state.step_test_run_compaction();
    assert_eq!(
        TEST_RUN_COMPACTION_CANDIDATES_EXAMINED.with(|c| c.get()),
        0,
        "step_test_run_compaction must examine 0 candidates after an artifact-free Running settlement"
    );

    // 2. Terminal artifact-linked observation registered to Project A whose
    // indexed entry carries an overlapping worktree's `discovered_project_id`
    // for Project B must queue ONLY canonical Project A (never Project B).
    let command = "node scripts/test-launcher.mjs full";
    let key = "overlap-canonical-proj-a";
    fixture.state.note_engram_command_started(
        &owner_a,
        &EngramObservationProvenance::Ambient,
        key,
        Some(command),
        Some(&fixture.root.to_string_lossy()),
    );
    let run_id = format!("test-{}", Uuid::new_v4());
    let mut req = full_request(
        &fs::canonicalize(&fixture.root).unwrap(),
        &test_run_timestamp(),
    );
    req["runId"] = json!(run_id);
    req["owner"] = json!(owner_a);
    let mut done = passed_results();
    done["runId"] = json!(run_id);
    done["ended"] = json!(test_run_timestamp());
    let run_dir = write_run(&fixture.runs_dir(), &run_id, req, Some(done));
    fixture.state.persist_tx = std::sync::mpsc::channel::<PersistRequest>().0;
    fixture
        .state
        .register_test_run(&owner_a, registration_request(&run_id, &run_dir))
        .unwrap();
    fixture
        .state
        .refresh_test_runs_from_with_clock("active", &|| t0 + Duration::from_secs(2));
    // Simulate overlapping-worktree scanner fallback pointing to Project B
    // while the durable registration owns canonical Project A.
    {
        let mut inner = fixture.state.inner.lock().unwrap();
        assert!(
            inner.test_runs.entries.contains_run_id(&run_id),
            "indexed entry present"
        );
        inner.test_runs.entries.update_by_run_id(&run_id, |entry| {
            entry.discovered_project_id = Some(project_b.clone());
        });
        let entry = inner
            .test_runs
            .entries
            .with_run_id(&run_id)
            .next()
            .expect("indexed entry present");
        assert_eq!(
            test_run_effective_project_id(&inner, entry),
            Some(project_a.clone())
        );
    }

    let (persist_tx2, persist_rx2) = std::sync::mpsc::channel::<PersistRequest>();
    fixture.state.persist_tx = persist_tx2;
    fixture.state.note_engram_command_finished_with_capture(
        &owner_a,
        &EngramObservationProvenance::Ambient,
        key,
        command,
        &format!("RUN {}", test_run_display_path(&run_dir)),
        Some(EngramCommandExit::Code(0)),
        false,
    );
    while let Ok(request) = persist_rx2.try_recv() {
        if let PersistRequest::Fence(fence) = request {
            fence.finish(Ok(()));
        }
    }
    fixture.state.step_test_command_observation_persistence();
    let queued = fixture
        .state
        .inner
        .lock()
        .unwrap()
        .test_runs
        .pending_compaction_projects
        .clone();
    assert_eq!(
        queued,
        HashSet::from([Some(project_a)]),
        "terminal observation linked to a Project A registration must queue only canonical Project A and never overlapping discovered Project B"
    );
}

fn measure_settled_orphan_card_visits(orphan_count: usize) -> usize {
    let fixture = RunFixture::new(&format!("delta-settled-orphans-{orphan_count}"));
    assert!(fixture.state.ensure_test_run_cards_epoch());
    let owner = running_owner(&fixture, &format!("delta-orphan-owner-{orphan_count}"));
    let orphan_owner = running_owner(
        &fixture,
        &format!("delta-orphan-dedicated-owner-{orphan_count}"),
    );

    let mut orphan_ids = Vec::new();
    let mut orphan_dirs = Vec::new();
    for idx in 0..orphan_count {
        let orphan_id = format!("test-{}", Uuid::new_v4());
        let mut req = full_request(
            &fs::canonicalize(&fixture.root).unwrap(),
            &test_run_timestamp(),
        );
        req["runId"] = json!(orphan_id);
        req["owner"] = json!(orphan_owner);
        let dir = write_run(
            &fixture.runs_dir(),
            &orphan_id,
            req,
            Some(running_results(&orphan_id, &format!("orphan-stage-{idx}"))),
        );
        orphan_ids.push(orphan_id);
        orphan_dirs.push(dir);
    }

    let live_id = format!("test-{}", Uuid::new_v4());
    let mut live_req = full_request(
        &fs::canonicalize(&fixture.root).unwrap(),
        &test_run_timestamp(),
    );
    live_req["runId"] = json!(live_id);
    live_req["owner"] = json!(owner);
    let live_dir = write_run(
        &fixture.runs_dir(),
        &live_id,
        live_req,
        Some(running_results(&live_id, "stage-1")),
    );

    let t0 = std::time::Instant::now();
    fixture
        .state
        .refresh_test_runs_from_with_clock("initial", &|| t0);
    for orphan_id in &orphan_ids {
        assert!(
            fixture
                .state
                .inner
                .lock()
                .unwrap()
                .test_run_cards
                .contains_key(orphan_id),
            "orphan run must start with a live card"
        );
    }

    // Remove orphan directories and let their cards settle to Unknown(NotIndexed).
    for dir in &orphan_dirs {
        fs::remove_dir_all(dir).unwrap();
    }
    fixture
        .state
        .refresh_test_runs_from_with_clock("active", &|| t0 + Duration::from_secs(2));

    // Now advance the unrelated running run to stage-2-progress (different byte
    // length than stage-1) and verify zero settled orphan cards are visited in
    // card sync or pending-work checks.
    fs::write(
        live_dir.join("results.json"),
        running_results(&live_id, "stage-2-progress").to_string(),
    )
    .unwrap();
    TEST_RUN_ORPHAN_CARD_VISITS.with(|c| c.set(0));
    fixture
        .state
        .refresh_test_runs_from_with_clock("active", &|| t0 + Duration::from_secs(4));
    let visits = TEST_RUN_ORPHAN_CARD_VISITS.with(|c| c.get());
    assert_eq!(
        fixture.summary(&live_id).current_stage.as_deref(),
        Some("stage-2-progress")
    );

    // Verify rediscovery of an orphaned run still wakes and updates its card.
    let first_orphan = &orphan_ids[0];
    let mut revive_req = full_request(
        &fs::canonicalize(&fixture.root).unwrap(),
        &test_run_timestamp(),
    );
    revive_req["runId"] = json!(first_orphan);
    revive_req["owner"] = json!(orphan_owner);
    write_run(
        &fixture.runs_dir(),
        first_orphan,
        revive_req,
        Some(running_results(first_orphan, "revived-stage")),
    );
    fixture
        .state
        .refresh_test_runs_from_with_clock("active", &|| t0 + Duration::from_secs(6));
    assert_eq!(
        fixture.summary(first_orphan).current_stage.as_deref(),
        Some("revived-stage")
    );

    // Verify removing the owner session still wakes and removes any remaining
    // settled orphan cards owned by that session.
    if orphan_ids.len() > 1 {
        {
            let mut inner = fixture.state.inner.lock().unwrap();
            let idx = inner.find_session_index(&orphan_owner).unwrap();
            inner.sessions.remove(idx);
        }
        fixture
            .state
            .refresh_test_runs_from_with_clock("active", &|| t0 + Duration::from_secs(8));
        assert!(
            !fixture
                .state
                .inner
                .lock()
                .unwrap()
                .test_run_cards
                .contains_key(&orphan_ids[1]),
            "removing owner session must wake and remove its settled orphan card"
        );
    }

    visits
}

#[test]
fn settled_orphan_cards_are_not_revisited_on_unrelated_stage_updates() {
    let one = measure_settled_orphan_card_visits(1);
    let two = measure_settled_orphan_card_visits(2);
    assert_eq!(one, 0);
    assert_eq!(two, 0);
}

#[test]
fn replacing_warmed_history_projection_defers_drop_until_off_lock_drain() {
    let fixture = RunFixture::new("delta-defer-history-projection-drop");
    let owner = running_owner(&fixture, "delta-defer-drop-owner");
    let runs_dir = fixture.runs_dir();
    for idx in 0..3 {
        write_settled_passed_run(
            &runs_dir,
            &fixture.root,
            &format!("test-defer-drop-hist-{idx}"),
            &owner,
            &format!("2026-12-14T08:0{idx}:00.000Z"),
            &format!("2026-12-14T08:0{idx}:30.000Z"),
        );
    }
    let t0 = std::time::Instant::now();
    fixture
        .state
        .refresh_test_runs_from_with_clock("initial", &|| t0);

    // Warm p1 off-lock and drop the caller's Arc so `cache.test_runs` is the
    // sole owner of the materialized projection.
    let p1 = {
        let inner = fixture.state.inner.lock().unwrap();
        fixture.state.test_run_history_projection_locked(&inner)
    };
    let _ = p1.value();
    let weak_p1 = Arc::downgrade(&p1);
    drop(p1);
    assert_eq!(
        weak_p1.strong_count(),
        1,
        "projection cache must be the sole owner of the warmed projection"
    );

    // Trigger a single-run mutation and replace `cache.test_runs` while still
    // holding `StateInner`: p1 must stay alive until off-lock drain.
    let p2 = {
        let mut inner = fixture.state.inner.lock().unwrap();
        inner
            .test_runs
            .registered
            .insert("test-defer-drop-hist-0".to_owned());
        let next = fixture.state.test_run_history_projection_locked(&inner);
        assert_eq!(
            weak_p1.strong_count(),
            1,
            "replacing cache.test_runs under StateInner must not synchronously drop the previous materialized projection"
        );
        next
    };

    // A second unmaterialized replacement carries p1 forward without dropping
    // it under StateInner, and off-lock `value()` / `drain_retired_off_lock()`
    // releases p1 outside the lock.
    let p3 = {
        let mut inner = fixture.state.inner.lock().unwrap();
        inner
            .test_runs
            .registered
            .insert("test-defer-drop-hist-1".to_owned());
        let next = fixture.state.test_run_history_projection_locked(&inner);
        assert_eq!(
            weak_p1.strong_count(),
            1,
            "consecutive replacements under StateInner must keep retired materialized projections alive until off-lock drain"
        );
        next
    };
    drop(p2);
    let _ = p3.value();
    assert_eq!(
        weak_p1.strong_count(),
        0,
        "materializing or draining p3 off-lock must release the retired projection"
    );
}

fn measure_cold_failed_card_excerpt_probes(cold_failed_count: usize) -> usize {
    let fixture = RunFixture::new(&format!("delta-cold-excerpt-probes-{cold_failed_count}"));
    assert!(fixture.state.ensure_test_run_cards_epoch());
    let failed_owner = running_owner(
        &fixture,
        &format!("delta-cold-excerpt-failed-owner-{cold_failed_count}"),
    );
    let live_owner = running_owner(
        &fixture,
        &format!("delta-cold-excerpt-live-owner-{cold_failed_count}"),
    );
    let runs_dir = fixture.runs_dir();
    let mut failed_runs = Vec::new();
    for idx in 0..cold_failed_count {
        let run_id = format!("test-cold-failed-{cold_failed_count}-{idx}");
        let mut req = full_request(
            &fs::canonicalize(&fixture.root).unwrap(),
            &test_run_timestamp(),
        );
        req["runId"] = json!(run_id);
        req["owner"] = json!(failed_owner);
        let dir = write_run(
            &runs_dir,
            &run_id,
            req,
            Some(running_results(&run_id, &format!("cold-start-{idx}"))),
        );
        failed_runs.push((run_id, dir));
    }

    let live_id = format!("test-cold-excerpt-live-{cold_failed_count}");
    let mut live_req = full_request(
        &fs::canonicalize(&fixture.root).unwrap(),
        &test_run_timestamp(),
    );
    live_req["runId"] = json!(live_id);
    live_req["owner"] = json!(live_owner);
    let live_dir = write_run(
        &runs_dir,
        &live_id,
        live_req,
        Some(running_results(&live_id, "stage-1")),
    );

    let t0 = std::time::Instant::now();
    fixture
        .state
        .refresh_test_runs_from_with_clock("initial", &|| t0);

    // Move all cards outside the owner's in-memory transcript window (`Cold`),
    // then transition each run from Running to Failed while its card is Cold so
    // every cold failed card has a stale `failure_detail_version` (`None`).
    let (first_failed_id, _) = &failed_runs[0];
    let saved_first_msg = {
        let mut inner = fixture.state.inner.lock().unwrap();
        let first_msg_id = inner
            .test_run_cards
            .get(first_failed_id)
            .expect("first failed run must have a card")
            .message_id
            .clone();
        let idx = inner.find_session_index(&failed_owner).unwrap();
        let total = inner.sessions[idx].session.messages.len();
        assert!(
            total >= cold_failed_count,
            "failed owner must have created cards for all failed runs"
        );
        let saved = inner.sessions[idx]
            .session
            .messages
            .iter()
            .find(|msg| msg.id() == first_msg_id)
            .cloned()
            .expect("first failed card message must be present before trim");
        inner.sessions[idx].message_start_index = total;
        inner.sessions[idx].session.messages.clear();
        inner.sessions[idx].message_positions =
            build_message_positions(&inner.sessions[idx].session.messages);
        saved
    };
    for (idx, (run_id, dir)) in failed_runs.iter().enumerate() {
        fs::write(
            dir.join("results.json"),
            json!({
                "runId": run_id,
                "state": "failed",
                "started": test_run_timestamp(),
                "ended": test_run_timestamp(),
                "exitCode": 1,
                "stages": [{
                    "name": "focused",
                    "state": "failed",
                    "code": 1
                }],
                "diagnostics": {
                    "text": format!("updated cold failure excerpt payload {idx} with longer text")
                }
            })
            .to_string(),
        )
        .unwrap();
    }
    fixture
        .state
        .refresh_test_runs_from_with_clock("active", &|| t0 + Duration::from_secs(2));
    {
        let inner = fixture.state.inner.lock().unwrap();
        assert!(
            inner.test_runs.cards_needing_excerpt.is_empty(),
            "cold failed cards with stale excerpts must not stay in active cards_needing_excerpt"
        );
        assert_eq!(
            inner.test_runs.cold_excerpt_owner_by_run.len(),
            cold_failed_count,
            "all cold failed cards with stale excerpts must be tracked by owner transcript epoch"
        );
    }

    // Advance the unrelated running run and verify zero pending-excerpt probes
    // run for dormant cold failed cards under StateInner.
    fs::write(
        live_dir.join("results.json"),
        running_results(&live_id, "stage-2-progress").to_string(),
    )
    .unwrap();
    TEST_RUN_PENDING_EXCERPT_PROBES.with(|c| c.set(0));
    fixture
        .state
        .refresh_test_runs_from_with_clock("active", &|| t0 + Duration::from_secs(4));
    let probes = TEST_RUN_PENDING_EXCERPT_PROBES.with(|c| c.get());
    assert_eq!(
        fixture.summary(&live_id).current_stage.as_deref(),
        Some("stage-2-progress")
    );

    // Reload the failed owner's transcript window (restoring the first card
    // message back to Resident) and confirm the woken cold card refreshes its
    // failure excerpt.
    let expected_digest = {
        let inner = fixture.state.inner.lock().unwrap();
        inner
            .test_runs
            .entries
            .with_run_id(first_failed_id)
            .next()
            .unwrap()
            .disk
            .results
            .as_ref()
            .unwrap()
            .digest
            .clone()
    };
    {
        let mut inner = fixture.state.inner.lock().unwrap();
        let idx = inner.find_session_index(&failed_owner).unwrap();
        inner.sessions[idx].message_start_index = 0;
        push_message_on_record(&mut inner.sessions[idx], saved_first_msg);
    }
    fixture
        .state
        .refresh_test_runs_from_with_clock("active", &|| t0 + Duration::from_secs(6));
    {
        let inner = fixture.state.inner.lock().unwrap();
        let card = inner.test_run_cards.get(first_failed_id).unwrap();
        assert_eq!(
            card.failure_detail_version.as_deref(),
            Some(expected_digest.as_str()),
            "reloading the failed owner's transcript window must wake and refresh the cold failed card's excerpt"
        );
    }

    probes
}

#[test]
fn cold_failed_cards_with_stale_excerpts_are_not_probed_on_unrelated_stage_deltas() {
    let one = measure_cold_failed_card_excerpt_probes(1);
    let four = measure_cold_failed_card_excerpt_probes(4);
    assert_eq!(one, 0);
    assert_eq!(four, 0);
}

fn seed_durable_compacted_run(
    fixture: &RunFixture,
    session: &str,
    key: &str,
) -> (
    String,
    String,
    PathBuf,
    TestRunRegistration,
    TestRunCommandObservation,
) {
    let (run_id, obs_id, dir) = registered_alias(fixture, session, key);
    let (reg, obs) = {
        let mut inner = fixture.state.inner.lock().unwrap();
        let reg = inner.test_run_registrations.remove(&run_id).unwrap();
        let obs = inner.test_run_observations.remove(&obs_id).unwrap();
        inner.test_runs.entries.remove_run_id(&run_id);
        let summary = TestRunSummary {
            registration: TestRunRegistrationView::default(),
            run_id: run_id.clone(),
            project_id: Some(fixture.project_id.clone()),
            worktree: test_run_display_path(&fixture.root),
            run_dir: test_run_display_path(&dir),
            preset: TestRunPreset::Full,
            command: None,
            command_truncated: false,
            detached: Some(false),
            state: TestRunState::Passed,
            unknown_reason: None,
            interrupted: false,
            current_stage: None,
            stages: Vec::new(),
            owner_session_id: Some(session.to_owned()),
            notify_to: None,
            notify_session_id: None,
            started_at: Some("2026-12-14T08:00:00.000Z".to_owned()),
            ended_at: Some("2026-12-14T08:01:00.000Z".to_owned()),
            exit_code: Some(0),
            error: None,
            detail_version: None,
        };
        inner.test_run_compacted.insert(
            run_id.clone(),
            TestRunCompacted {
                compacted: true,
                request_identity: None,
                request_stamp: test_run_file_stamp(&dir.join("request.json")),
                results_stamp: test_run_file_stamp(&dir.join("results.json")),
                registration: Some(reg.clone()),
                observations: vec![obs.clone()],
                artifact_unavailable: false,
                artifact_conflict: false,
                summary: test_run_minimal_summary(summary),
                reason: "seeded durable compacted target".to_owned(),
            },
        );
        inner.test_runs.compactions_durable.insert(run_id.clone());
        (reg, obs)
    };
    (run_id, obs_id, dir, reg, obs)
}

fn measure_refresh_uninstalled_visits(extra_population: usize) -> (usize, usize) {
    let fixture = RunFixture::new(&format!("delta-uninstalled-visits-{extra_population}"));
    let owner = running_owner(&fixture, "uninstalled-visits-owner");

    // Seed 1 + extra_population durable compacted targets.
    let compacted_count = 1 + extra_population;
    for idx in 0..compacted_count {
        let _ = seed_durable_compacted_run(&fixture, &owner, &format!("compacted-key-{idx}"));
    }

    // Seed extra unrelated uncompacted runs, registrations, and observations.
    for idx in 0..extra_population {
        let _ = registered_alias(&fixture, &owner, &format!("unrelated-registered-{idx}"));
        let settled_id = format!("test-unrelated-settled-{extra_population}-{idx}");
        write_settled_passed_run(
            &fixture.runs_dir(),
            &fixture.root,
            &settled_id,
            &owner,
            "2026-12-14T09:00:00.000Z",
            "2026-12-14T09:01:00.000Z",
        );
    }

    // Seed 1 active running run whose stage will advance twice.
    let live_id = format!("test-uninstalled-live-{extra_population}");
    let mut live_req = full_request(&fixture.root, &test_run_timestamp());
    live_req["runId"] = json!(live_id);
    live_req["owner"] = json!(owner);
    let live_dir = write_run(
        &fixture.runs_dir(),
        &live_id,
        live_req,
        Some(running_results(&live_id, "stage-1")),
    );

    let t0 = std::time::Instant::now();
    fixture
        .state
        .refresh_test_runs_from_with_clock("initial", &|| t0);
    {
        let inner = fixture.state.inner.lock().unwrap();
        assert_eq!(
            inner.test_runs.compacted_targets_cache.targets.len(),
            compacted_count,
            "all durable compacted targets must be cached before measuring stage deltas"
        );
        assert!(
            inner
                .test_runs
                .compacted_targets_cache
                .uninstalled_run_ids
                .is_empty(),
            "durable compacted targets must start installed"
        );
    }

    // First running-stage update (distinct byte length for reliable stamp delta).
    fs::write(
        live_dir.join("results.json"),
        running_results(&live_id, "stage-2-progress").to_string(),
    )
    .unwrap();
    TEST_RUN_COMPACTED_UNINSTALLED_VISITS.with(|c| c.set(0));
    fixture
        .state
        .refresh_test_runs_from_with_clock("active", &|| t0 + Duration::from_secs(2));
    let visits_1 = TEST_RUN_COMPACTED_UNINSTALLED_VISITS.with(|c| c.get());
    assert_eq!(
        fixture.summary(&live_id).current_stage.as_deref(),
        Some("stage-2-progress")
    );

    // Second consecutive running-stage update with compacted targets still present:
    // the previous delta commit moved entries.stamp(), so refresh_uninstalled_if_needed
    // must enter its incremental dirty-key path and still visit 0 entries/regs/obs.
    let stamp_before_second = {
        let inner = fixture.state.inner.lock().unwrap();
        let current_stamp = inner.test_runs.entries.stamp();
        assert_ne!(
            inner
                .test_runs
                .compacted_targets_cache
                .uninstalled_entries_stamp
                .as_ref(),
            Some(&current_stamp),
            "stage update 1 must have advanced entries.stamp() past compacted_targets_cache"
        );
        current_stamp
    };
    fs::write(
        live_dir.join("results.json"),
        running_results(&live_id, "stage-3-finalizing-work").to_string(),
    )
    .unwrap();
    TEST_RUN_COMPACTED_UNINSTALLED_VISITS.with(|c| c.set(0));
    fixture
        .state
        .refresh_test_runs_from_with_clock("active", &|| t0 + Duration::from_secs(4));
    let visits_2 = TEST_RUN_COMPACTED_UNINSTALLED_VISITS.with(|c| c.get());
    assert_eq!(
        fixture.summary(&live_id).current_stage.as_deref(),
        Some("stage-3-finalizing-work")
    );
    {
        let inner = fixture.state.inner.lock().unwrap();
        assert_eq!(
            inner
                .test_runs
                .compacted_targets_cache
                .uninstalled_entries_stamp,
            Some(stamp_before_second),
            "stage update 2 must have reconciled the moved entries stamp incrementally"
        );
    }

    (visits_1, visits_2)
}

#[test]
fn refresh_uninstalled_does_not_scan_population_on_unrelated_stage_updates() {
    let small = measure_refresh_uninstalled_visits(0);
    let large = measure_refresh_uninstalled_visits(3);
    assert_eq!(small, (0, 0));
    assert_eq!(large, (0, 0));
    assert_eq!(small, large);
}

#[test]
fn refresh_uninstalled_reflects_real_installed_state_transitions_incrementally() {
    let fixture = RunFixture::new("delta-uninstalled-transitions");
    let owner = running_owner(&fixture, "uninstalled-transitions-owner");
    let (c1_id, _c1_obs_id, c1_dir, c1_reg, _c1_obs) =
        seed_durable_compacted_run(&fixture, &owner, "compacted-transition-1");
    let (c2_id, c2_obs_id, _c2_dir, _c2_reg, c2_obs) =
        seed_durable_compacted_run(&fixture, &owner, "compacted-transition-2");
    let expected_parent = normalize_user_facing_path(c1_dir.parent().unwrap());

    // Add unrelated entries/registrations/observations so incremental refresh
    // must touch only the changed compacted run.
    let mut sample_entry_template = None;
    for idx in 0..3 {
        let (unrel_id, _, _) = registered_alias(&fixture, &owner, &format!("unrel-trans-{idx}"));
        if idx == 0 {
            sample_entry_template = Some(unrel_id);
        }
    }

    let t0 = std::time::Instant::now();
    fixture
        .state
        .refresh_test_runs_from_with_clock("initial", &|| t0);

    let c1_dir_key = test_run_path_key(&test_run_display_path(&c1_dir));
    let mut cache = {
        let inner = fixture.state.inner.lock().unwrap();
        let cache = inner.test_runs.compacted_targets_cache.clone();
        assert_eq!(cache.targets.len(), 2);
        assert!(cache.uninstalled_run_ids.is_empty());
        assert!(cache.uninstalled_dirs.is_empty());
        cache
    };
    cache.reconcile_parent_dirs.clear();
    cache.prune_run_ids.clear();

    // 1. Re-inserting c1's registration marks c1 uninstalled and queues its parent.
    {
        let mut inner = fixture.state.inner.lock().unwrap();
        inner
            .test_run_registrations
            .insert(c1_id.clone(), c1_reg.clone());
        TEST_RUN_COMPACTED_UNINSTALLED_VISITS.with(|c| c.set(0));
        cache.refresh_uninstalled_if_needed(&inner);
        let visits = TEST_RUN_COMPACTED_UNINSTALLED_VISITS.with(|c| c.get());
        assert!(
            visits <= 3,
            "expected O(1) visits for 1 dirty registration, got {visits}"
        );
        assert!(!cache.is_installed(&cache.targets[&c1_dir_key]));
        assert!(cache.uninstalled_run_ids.contains(&c1_id));
        assert!(!cache.uninstalled_run_ids.contains(&c2_id));
        assert!(cache.uninstalled_dirs.contains(&expected_parent));
        assert!(cache.reconcile_parent_dirs.contains(&expected_parent));
    }

    // 2. Re-inserting c2's observation also marks c2 uninstalled (shared parent refcount = 2).
    {
        let mut inner = fixture.state.inner.lock().unwrap();
        inner
            .test_run_observations
            .insert(c2_obs_id.clone(), c2_obs.clone());
        cache.refresh_uninstalled_if_needed(&inner);
        assert!(cache.uninstalled_run_ids.contains(&c1_id));
        assert!(cache.uninstalled_run_ids.contains(&c2_id));
        assert_eq!(cache.uninstalled_dir_counts.get(&expected_parent), Some(&2));
        assert!(cache.uninstalled_dirs.contains(&expected_parent));
    }

    // 3. Removing c1's registration re-installs c1 (queues prune_run_ids),
    // while c2 keeps the shared parent in uninstalled_dirs (refcount = 1).
    cache.prune_run_ids.clear();
    {
        let mut inner = fixture.state.inner.lock().unwrap();
        inner.test_run_registrations.remove(&c1_id);
        cache.refresh_uninstalled_if_needed(&inner);
        assert!(cache.is_installed(&cache.targets[&c1_dir_key]));
        assert!(!cache.uninstalled_run_ids.contains(&c1_id));
        assert!(cache.uninstalled_run_ids.contains(&c2_id));
        assert!(cache.prune_run_ids.contains(&c1_id));
        assert_eq!(cache.uninstalled_dir_counts.get(&expected_parent), Some(&1));
        assert!(cache.uninstalled_dirs.contains(&expected_parent));
    }

    // 4. Removing c2's observation re-installs c2 and drops the parent from uninstalled_dirs.
    cache.prune_run_ids.clear();
    {
        let mut inner = fixture.state.inner.lock().unwrap();
        inner.test_run_observations.remove(&c2_obs_id);
        cache.refresh_uninstalled_if_needed(&inner);
        assert!(cache.uninstalled_run_ids.is_empty());
        assert!(cache.uninstalled_dirs.is_empty());
        assert!(cache.uninstalled_dir_counts.is_empty());
        assert!(cache.prune_run_ids.contains(&c2_id));
    }

    // 5. Inserting and removing an entry for c1 toggles uninstalled state via entries dirty log,
    // and whole-store replacement falls back cleanly via DirtyKeyLog log_id.
    let template_id = sample_entry_template.unwrap();
    let mut c1_entry = {
        let inner = fixture.state.inner.lock().unwrap();
        inner
            .test_runs
            .entries
            .with_run_id(&template_id)
            .next()
            .unwrap()
            .clone()
    };
    c1_entry.summary.run_id = c1_id.clone();

    cache.prune_run_ids.clear();
    cache.reconcile_parent_dirs.clear();
    {
        let mut inner = fixture.state.inner.lock().unwrap();
        inner.test_runs.entries.push(c1_entry.clone());
        cache.refresh_uninstalled_if_needed(&inner);
        assert!(cache.uninstalled_run_ids.contains(&c1_id));
        assert!(cache.reconcile_parent_dirs.contains(&expected_parent));

        assert!(inner.test_runs.entries.remove_run_id(&c1_id));
        cache.refresh_uninstalled_if_needed(&inner);
        assert!(!cache.uninstalled_run_ids.contains(&c1_id));
        assert!(cache.prune_run_ids.contains(&c1_id));

        // Whole-store replacement produces a fresh DirtyKeyLog (new log_id),
        // triggering a sound fallback refresh.
        inner.test_runs.entries = vec![c1_entry].into();
        cache.refresh_uninstalled_if_needed(&inner);
        assert!(cache.uninstalled_run_ids.contains(&c1_id));
        assert!(cache.uninstalled_dirs.contains(&expected_parent));
    }
}

fn measure_single_compaction_cache_reconcile(
    extra_population: usize,
) -> ((usize, usize), (usize, usize)) {
    let fixture = RunFixture::new(&format!("delta-f2-compacted-reconcile-{extra_population}"));
    let owner = running_owner(&fixture, "f2-reconcile-owner");

    // Seed 1 + extra_population durable compacted targets and unrelated live history.
    let initial_compacted = 1 + extra_population;
    for idx in 0..initial_compacted {
        let _ = seed_durable_compacted_run(&fixture, &owner, &format!("f2-compacted-{idx}"));
    }
    for idx in 0..extra_population {
        let _ = registered_alias(&fixture, &owner, &format!("f2-unrel-reg-{idx}"));
        let settled_id = format!("test-f2-unrel-settled-{extra_population}-{idx}");
        write_settled_passed_run(
            &fixture.runs_dir(),
            &fixture.root,
            &settled_id,
            &owner,
            "2026-12-14T09:00:00.000Z",
            "2026-12-14T09:01:00.000Z",
        );
    }

    // Prepare one candidate run that will be compacted after initial warm-up.
    let (candidate_id, candidate_obs_id, candidate_dir) =
        registered_alias(&fixture, &owner, "f2-newly-compacted-candidate");

    let t0 = std::time::Instant::now();
    fixture
        .state
        .refresh_test_runs_from_with_clock("initial", &|| t0);
    {
        let inner = fixture.state.inner.lock().unwrap();
        assert_eq!(
            inner.test_runs.compacted_targets_cache.targets.len(),
            initial_compacted
        );
    }

    // 1. Artifact-free proof compaction (empty run_dir): must visit only the
    // 1 dirty compacted key and 0 live entries/registrations/observations.
    let proof_id = format!("test-f2-artifact-free-proof-{extra_population}");
    {
        let mut inner = fixture.state.inner.lock().unwrap();
        let proof_summary = TestRunSummary {
            registration: TestRunRegistrationView::default(),
            run_id: proof_id.clone(),
            project_id: Some(fixture.project_id.clone()),
            worktree: test_run_display_path(&fixture.root),
            run_dir: String::new(),
            preset: TestRunPreset::Focused,
            command: None,
            command_truncated: false,
            detached: Some(false),
            state: TestRunState::Passed,
            unknown_reason: None,
            interrupted: false,
            current_stage: None,
            stages: Vec::new(),
            owner_session_id: Some(owner.clone()),
            notify_to: None,
            notify_session_id: None,
            started_at: Some("2026-12-14T09:30:00.000Z".to_owned()),
            ended_at: Some("2026-12-14T09:31:00.000Z".to_owned()),
            exit_code: Some(0),
            error: None,
            detail_version: None,
        };
        inner.test_run_compacted.insert(
            proof_id.clone(),
            TestRunCompacted {
                compacted: true,
                request_identity: None,
                request_stamp: None,
                results_stamp: None,
                registration: None,
                observations: Vec::new(),
                artifact_unavailable: false,
                artifact_conflict: false,
                summary: test_run_minimal_summary(proof_summary),
                reason: "artifact-free standalone proof".to_owned(),
            },
        );
        inner.test_runs.compactions_durable.insert(proof_id.clone());
    }
    TEST_RUN_LOCK_COMPACTED_SCANS.with(|c| c.set(0));
    TEST_RUN_COMPACTED_UNINSTALLED_VISITS.with(|c| c.set(0));
    fixture
        .state
        .refresh_test_runs_from_with_clock("active", &|| t0 + Duration::from_secs(2));
    let proof_scans = TEST_RUN_LOCK_COMPACTED_SCANS.with(|c| c.get());
    let proof_uninstalled_visits = TEST_RUN_COMPACTED_UNINSTALLED_VISITS.with(|c| c.get());
    {
        let inner = fixture.state.inner.lock().unwrap();
        assert_eq!(
            inner.test_runs.compacted_targets_cache.targets.len(),
            initial_compacted,
            "artifact-free proof must not add a directory target"
        );
    }

    // 2. Ordinary launcher-directory compaction of one run: must visit only
    // that 1 compacted key and bounded O(1) uninstalled lookups (independent of
    // live and compacted population size).
    {
        let mut inner = fixture.state.inner.lock().unwrap();
        let reg = inner.test_run_registrations.remove(&candidate_id).unwrap();
        let obs = inner
            .test_run_observations
            .remove(&candidate_obs_id)
            .unwrap();
        inner.test_runs.entries.remove_run_id(&candidate_id);
        let summary = TestRunSummary {
            registration: TestRunRegistrationView::default(),
            run_id: candidate_id.clone(),
            project_id: Some(fixture.project_id.clone()),
            worktree: test_run_display_path(&fixture.root),
            run_dir: test_run_display_path(&candidate_dir),
            preset: TestRunPreset::Full,
            command: None,
            command_truncated: false,
            detached: Some(false),
            state: TestRunState::Passed,
            unknown_reason: None,
            interrupted: false,
            current_stage: None,
            stages: Vec::new(),
            owner_session_id: Some(owner.clone()),
            notify_to: None,
            notify_session_id: None,
            started_at: Some("2026-12-14T09:40:00.000Z".to_owned()),
            ended_at: Some("2026-12-14T09:41:00.000Z".to_owned()),
            exit_code: Some(0),
            error: None,
            detail_version: None,
        };
        inner.test_run_compacted.insert(
            candidate_id.clone(),
            TestRunCompacted {
                compacted: true,
                request_identity: None,
                request_stamp: None,
                results_stamp: None,
                registration: Some(reg),
                observations: vec![obs],
                artifact_unavailable: false,
                artifact_conflict: false,
                summary: test_run_minimal_summary(summary),
                reason: "ordinary launcher compaction".to_owned(),
            },
        );
        inner
            .test_runs
            .compactions_durable
            .insert(candidate_id.clone());
    }
    TEST_RUN_LOCK_COMPACTED_SCANS.with(|c| c.set(0));
    TEST_RUN_COMPACTED_UNINSTALLED_VISITS.with(|c| c.set(0));
    fixture
        .state
        .refresh_test_runs_from_with_clock("active", &|| t0 + Duration::from_secs(4));
    let dir_scans = TEST_RUN_LOCK_COMPACTED_SCANS.with(|c| c.get());
    let dir_uninstalled_visits = TEST_RUN_COMPACTED_UNINSTALLED_VISITS.with(|c| c.get());
    {
        let inner = fixture.state.inner.lock().unwrap();
        let cache = &inner.test_runs.compacted_targets_cache;
        assert_eq!(cache.targets.len(), initial_compacted + 1);
        let dir_key = test_run_path_key(&test_run_display_path(&candidate_dir));
        assert!(cache.is_installed(&cache.targets[&dir_key]));
        assert!(cache.audit_order.contains(&dir_key));
    }

    (
        (proof_scans, proof_uninstalled_visits),
        (dir_scans, dir_uninstalled_visits),
    )
}

#[test]
fn single_compaction_reconciles_compacted_cache_incrementally_across_population_sizes() {
    let small = measure_single_compaction_cache_reconcile(0);
    let large = measure_single_compaction_cache_reconcile(3);
    assert_eq!(small.0, (1, 0));
    assert_eq!(large.0, (1, 0));
    assert_eq!(small.1, large.1);
    assert_eq!(small.1.0, 1);
    assert!(
        small.1.1 <= 6,
        "expected O(1) uninstalled lookups for 1 newly compacted target, got {}",
        small.1.1
    );
}

#[test]
fn compacted_cache_incremental_reconcile_handles_removal_durability_flip_and_store_replacement() {
    let fixture = RunFixture::new("delta-f2-compacted-transitions");
    let owner = running_owner(&fixture, "f2-trans-owner");
    let (c1_id, _c1_obs_id, c1_dir, _c1_reg, _c1_obs) =
        seed_durable_compacted_run(&fixture, &owner, "f2-trans-1");
    let (c2_id, _c2_obs_id, c2_dir, _c2_reg, _c2_obs) =
        seed_durable_compacted_run(&fixture, &owner, "f2-trans-2");
    let expected_parent = normalize_user_facing_path(c1_dir.parent().unwrap());
    let c1_key = test_run_path_key(&test_run_display_path(&c1_dir));
    let c2_key = test_run_path_key(&test_run_display_path(&c2_dir));

    let t0 = std::time::Instant::now();
    fixture
        .state
        .refresh_test_runs_from_with_clock("initial", &|| t0);
    let mut cache = {
        let inner = fixture.state.inner.lock().unwrap();
        inner.test_runs.compacted_targets_cache.clone()
    };
    cache.reconcile_parent_dirs.clear();
    cache.prune_run_ids.clear();

    // 1. Dropping durability for c1 removes only c1 in O(1) and queues parent reconcile.
    {
        let mut inner = fixture.state.inner.lock().unwrap();
        inner.test_runs.compactions_durable.remove(&c1_id);
        TEST_RUN_LOCK_COMPACTED_SCANS.with(|c| c.set(0));
        cache.reconcile_or_rebuild(&inner);
        assert_eq!(TEST_RUN_LOCK_COMPACTED_SCANS.with(|c| c.get()), 1);
        assert!(!cache.targets.contains_key(&c1_key));
        assert!(cache.targets.contains_key(&c2_key));
        assert!(!cache.audit_order.contains(&c1_key));
        assert!(cache.reconcile_parent_dirs.contains(&expected_parent));
    }

    // 2. Restoring durability for c1 re-adds c1 in O(1) and queues prune_run_ids.
    cache.reconcile_parent_dirs.clear();
    cache.prune_run_ids.clear();
    {
        let mut inner = fixture.state.inner.lock().unwrap();
        inner.test_runs.compactions_durable.insert(c1_id.clone());
        TEST_RUN_LOCK_COMPACTED_SCANS.with(|c| c.set(0));
        cache.reconcile_or_rebuild(&inner);
        assert_eq!(TEST_RUN_LOCK_COMPACTED_SCANS.with(|c| c.get()), 1);
        assert!(cache.targets.contains_key(&c1_key));
        assert!(cache.audit_order.contains(&c1_key));
        assert!(cache.prune_run_ids.contains(&c1_id));
    }

    // 3. Removing c2 from test_run_compacted removes only c2 in O(1).
    cache.reconcile_parent_dirs.clear();
    {
        let mut inner = fixture.state.inner.lock().unwrap();
        let removed_c2 = inner.test_run_compacted.remove(&c2_id).unwrap();
        TEST_RUN_LOCK_COMPACTED_SCANS.with(|c| c.set(0));
        cache.reconcile_or_rebuild(&inner);
        assert_eq!(TEST_RUN_LOCK_COMPACTED_SCANS.with(|c| c.get()), 1);
        assert!(!cache.targets.contains_key(&c2_key));
        assert!(cache.targets.contains_key(&c1_key));
        assert!(cache.reconcile_parent_dirs.contains(&expected_parent));

        // 4. Whole-store replacement (new DirtyKeyLog log_id) falls back cleanly to full rebuild.
        let mut replacement = TestRunCompactedStore::default();
        replacement.insert(c2_id.clone(), removed_c2);
        inner.test_run_compacted = replacement;
        cache.reconcile_or_rebuild(&inner);
        assert!(!cache.targets.contains_key(&c1_key));
        assert!(cache.targets.contains_key(&c2_key));
        assert_eq!(cache.targets.len(), 1);
    }
}

fn seed_f1_population(
    name: &str,
    population: usize,
) -> (
    RunFixture,
    String,
    std::time::Instant,
    Vec<(String, PathBuf)>,
) {
    let mut fixture = RunFixture::new(name);
    fixture.state.state_broadcast_mailbox = Some(Arc::new(StateBroadcastMailbox::default()));
    let owner = running_owner(&fixture, &format!("{name}-owner"));
    let mut runs = Vec::with_capacity(population);
    for idx in 0..population {
        let id = format!("test-f1-{population}-{idx:03}");
        let started_at = format!("2026-12-14T08:{:02}:{:02}.000Z", idx / 60, idx % 60);
        let ended_at = format!("2026-12-14T09:{:02}:{:02}.000Z", idx / 60, idx % 60);
        let dir = write_settled_passed_run(
            &fixture.runs_dir(),
            &fixture.root,
            &id,
            &owner,
            &started_at,
            &ended_at,
        );
        runs.push((id, dir));
    }
    let t0 = std::time::Instant::now();
    fixture
        .state
        .refresh_test_runs_from_with_clock("initial", &|| t0);
    assert_eq!(
        fixture.state.inner.lock().unwrap().test_runs.entries.len(),
        population
    );
    (fixture, owner, t0, runs)
}

fn measure_f1_add_newest_visits(population: usize) -> usize {
    let (fixture, owner, t0, _runs) =
        seed_f1_population(&format!("f1-add-newest-{population}"), population);
    let newest_id = format!("test-f1-newest-{population}");
    write_settled_passed_run(
        &fixture.runs_dir(),
        &fixture.root,
        &newest_id,
        &owner,
        "2026-12-14T23:59:59.000Z",
        "2026-12-14T23:59:59.500Z",
    );
    TEST_RUN_ENTRY_INSTALL_VISITS.with(|c| c.set(0));
    fixture
        .state
        .refresh_test_runs_from_with_clock("active", &|| t0 + Duration::from_secs(2));
    let visits = TEST_RUN_ENTRY_INSTALL_VISITS.with(|c| c.get());
    let inner = fixture.state.inner.lock().unwrap();
    assert_eq!(inner.test_runs.entries.len(), population + 1);
    assert_eq!(
        inner
            .test_runs
            .entries
            .iter()
            .next()
            .unwrap()
            .summary
            .run_id,
        newest_id,
        "newly added newest run must land at the front of canonical list order"
    );
    inner
        .test_runs
        .entries
        .assert_matches_from_scratch("f1 add newest");
    assert!(visits > 0);
    visits
}

fn measure_f1_remove_one_visits(population: usize) -> usize {
    let (fixture, _owner, t0, runs) =
        seed_f1_population(&format!("f1-remove-one-{population}"), population);
    let (removed_id, removed_dir) = &runs[0];
    fs::remove_dir_all(removed_dir).unwrap();
    TEST_RUN_ENTRY_INSTALL_VISITS.with(|c| c.set(0));
    fixture
        .state
        .refresh_test_runs_from_with_clock("active", &|| t0 + Duration::from_secs(2));
    let visits = TEST_RUN_ENTRY_INSTALL_VISITS.with(|c| c.get());
    let inner = fixture.state.inner.lock().unwrap();
    assert_eq!(inner.test_runs.entries.len(), population - 1);
    assert!(!inner.test_runs.entries.contains_run_id(removed_id));
    inner
        .test_runs
        .entries
        .assert_matches_from_scratch("f1 remove one");
    assert!(visits > 0);
    visits
}

fn measure_f1_reorder_one_visits(population: usize) -> usize {
    let (fixture, owner, t0, _runs) =
        seed_f1_population(&format!("f1-reorder-one-{population}"), population);
    let reordered_id = format!("test-f1-reorder-{population}");
    let mut initial_request = full_request(&fixture.root, "2026-12-14T00:00:00.000Z");
    initial_request["runId"] = json!(&reordered_id);
    initial_request["owner"] = json!(&owner);
    let mut initial_results = running_results(&reordered_id, "stage-1");
    initial_results["started"] = json!("2026-12-14T00:00:00.000Z");
    let reordered_dir = write_run(
        &fixture.runs_dir(),
        &reordered_id,
        initial_request,
        Some(initial_results),
    );
    fixture
        .state
        .refresh_test_runs_from_with_clock("active", &|| t0 + Duration::from_secs(2));
    assert_ne!(
        fixture
            .state
            .inner
            .lock()
            .unwrap()
            .test_runs
            .entries
            .iter()
            .next()
            .unwrap()
            .summary
            .run_id,
        reordered_id,
        "oldest running run must start behind newer settled runs before reorder"
    );

    // Update the running run's started_at to the newest timestamp (with changed
    // payload size so file_stamp changes deterministically on coarse clocks).
    let mut updated_request = full_request(&fixture.root, "2026-12-14T23:59:59.000Z");
    updated_request["runId"] = json!(&reordered_id);
    updated_request["owner"] = json!(&owner);
    updated_request["label"] = json!("reordered-request-payload");
    let mut updated_results = running_results(&reordered_id, "stage-2-reordered");
    updated_results["started"] = json!("2026-12-14T23:59:59.000Z");
    fs::write(
        reordered_dir.join("request.json"),
        updated_request.to_string(),
    )
    .unwrap();
    fs::write(
        reordered_dir.join("results.json"),
        updated_results.to_string(),
    )
    .unwrap();

    TEST_RUN_ENTRY_INSTALL_VISITS.with(|c| c.set(0));
    fixture
        .state
        .refresh_test_runs_from_with_clock("active", &|| t0 + Duration::from_secs(4));
    let visits = TEST_RUN_ENTRY_INSTALL_VISITS.with(|c| c.get());
    let inner = fixture.state.inner.lock().unwrap();
    assert_eq!(inner.test_runs.entries.len(), population + 1);
    assert_eq!(
        inner
            .test_runs
            .entries
            .iter()
            .next()
            .unwrap()
            .summary
            .run_id,
        reordered_id,
        "reordered run with newer started_at must move to the front of canonical list order"
    );
    inner
        .test_runs
        .entries
        .assert_matches_from_scratch("f1 reorder one");
    assert!(visits > 0);
    visits
}

fn measure_f1_compact_one_visits(unrelated_project_b_runs: usize) -> usize {
    let mut fixture = RunFixture::new(&format!("f1-compact-one-{unrelated_project_b_runs}"));
    fixture.state.state_broadcast_mailbox = Some(Arc::new(StateBroadcastMailbox::default()));
    let owner_a = running_owner(
        &fixture,
        &format!("f1-compact-a-{unrelated_project_b_runs}"),
    );
    let (project_b, root_b, runs_dir_b) = create_second_project(
        &fixture,
        &format!("f1-compact-b-{unrelated_project_b_runs}"),
    );
    let owner_b = create_test_project_session(&fixture.state, Agent::Codex, &project_b, &root_b);
    for idx in 0..unrelated_project_b_runs {
        write_settled_passed_run(
            &runs_dir_b,
            &root_b,
            &format!("test-f1-b-{unrelated_project_b_runs}-{idx:03}"),
            &owner_b,
            &format!("2026-12-14T07:{:02}:{:02}.000Z", idx / 60, idx % 60),
            &format!("2026-12-14T07:{:02}:{:02}.500Z", idx / 60, idx % 60),
        );
    }
    // Seed 1 oldest durable unbound registered disk run in Project A (indexed
    // in `entries`, `restart_would_void_evidence == Some(false)`) plus N - 1
    // safe runs so Project A starts right at TEST_RUN_TERMINAL_RUNS_PER_PROJECT.
    let (oldest_a_id, _, _) = registered_alias(
        &fixture,
        &owner_a,
        &format!("f1-compact-oldest-{unrelated_project_b_runs}"),
    );
    fill_safe(&fixture, &owner_a, TEST_RUN_TERMINAL_RUNS_PER_PROJECT - 1);
    let t0 = std::time::Instant::now();
    fixture
        .state
        .refresh_test_runs_from_with_clock("initial", &|| t0);
    // Guarantee deterministic oldest ordering against same-tick `fill_safe` runs.
    fixture
        .state
        .inner
        .lock()
        .unwrap()
        .test_runs
        .entries
        .update_by_run_id(&oldest_a_id, |entry| {
            entry.summary.ended_at = Some("2026-01-01T00:00:10.000Z".to_owned());
        });
    assert_eq!(compacted_ids(&fixture).len(), 0);
    assert!(
        fixture
            .state
            .inner
            .lock()
            .unwrap()
            .test_runs
            .entries
            .contains_run_id(&oldest_a_id),
        "oldest Project A registered disk run must be indexed before compaction"
    );

    assert_eq!(
        fixture
            .summary(&oldest_a_id)
            .registration
            .restart_would_void_evidence,
        Some(false),
        "oldest Project A registered disk run must be compaction-eligible"
    );

    // Add 1 newer safe observation in Project A (no `entries` mutation) and
    // run compaction directly through `step_test_run_compaction`, retiring
    // `oldest_a_id` via compaction.rs:728 (`index.entries.remove_run_id(id)`).
    let trigger_key = format!("f1-compact-trigger-{unrelated_project_b_runs}");
    fixture.state.note_engram_command_started(
        &owner_a,
        &EngramObservationProvenance::Ambient,
        &trigger_key,
        Some("cargo test"),
        Some(&fixture.root.to_string_lossy()),
    );
    TEST_RUN_ENTRY_INSTALL_VISITS.with(|c| c.set(0));
    fixture.state.observe_test_command_end(
        &owner_a,
        &EngramObservationProvenance::Ambient,
        &trigger_key,
        Some(EngramCommandExit::Code(0)),
    );
    fixture.state.step_test_run_compaction();
    let visits = TEST_RUN_ENTRY_INSTALL_VISITS.with(|c| c.get());
    let compacted = compacted_ids(&fixture);
    assert_eq!(compacted, vec![oldest_a_id.clone()]);
    let inner = fixture.state.inner.lock().unwrap();
    assert!(!inner.test_runs.entries.contains_run_id(&oldest_a_id));
    assert_eq!(inner.test_runs.entries.len(), unrelated_project_b_runs);
    inner
        .test_runs
        .entries
        .assert_matches_from_scratch("f1 compact one");
    assert_eq!(
        visits, 1,
        "retiring 1 compacted run via compaction.rs:728 must perform exactly 1 entry visit regardless of population size"
    );
    visits
}

#[test]
fn test_run_entries_single_run_add_remove_reorder_and_compaction_stay_bounded_across_population_sizes()
 {
    assert_eq!(
        measure_f1_add_newest_visits(4),
        measure_f1_add_newest_visits(16),
        "adding 1 newest run (front of list) must not scale with indexed population size"
    );
    assert_eq!(
        measure_f1_remove_one_visits(4),
        measure_f1_remove_one_visits(16),
        "removing 1 indexed run must not scale with indexed population size"
    );
    assert_eq!(
        measure_f1_reorder_one_visits(4),
        measure_f1_reorder_one_visits(16),
        "reordering 1 indexed run (started_at change) must not scale with indexed population size"
    );
    assert_eq!(
        measure_f1_compact_one_visits(2),
        measure_f1_compact_one_visits(12),
        "compacting 1 run through compaction.rs:729 must not scale with indexed population size"
    );
}

#[test]
fn test_run_entries_batch_duplicates_overlap_order_separation_and_stamp_discipline() {
    let fixture = RunFixture::new("f1-container-invariants");
    let owner = running_owner(&fixture, "f1-inv-owner");
    write_settled_passed_run(
        &fixture.runs_dir(),
        &fixture.root,
        "test-inv-a",
        &owner,
        "2026-12-14T10:00:00.000Z",
        "2026-12-14T10:00:10.000Z",
    );
    write_settled_passed_run(
        &fixture.runs_dir(),
        &fixture.root,
        "test-inv-b",
        &owner,
        "2026-12-14T09:00:00.000Z",
        "2026-12-14T09:00:10.000Z",
    );
    let t0 = std::time::Instant::now();
    fixture
        .state
        .refresh_test_runs_from_with_clock("initial", &|| t0);

    let mut entries = fixture
        .state
        .inner
        .lock()
        .unwrap()
        .test_runs
        .entries
        .clone();
    let entry_a = entries.with_run_id("test-inv-a").next().unwrap().clone();
    let entry_b = entries.with_run_id("test-inv-b").next().unwrap().clone();
    entries.assert_matches_from_scratch("initial");

    // C5: unchanged early exit takes no mutable borrow and records no dirty key.
    let stamp_before = entries.stamp();
    let epoch_before = entries.dirty_epoch();
    assert!(!entries.apply_delta_entries(vec![entry_a.clone()], &[]));
    assert_eq!(entries.stamp(), stamp_before);
    assert_eq!(entries.dirty_keys_since(epoch_before), Ok(None));

    // C5: absent remove_run_id and absent removed in apply_delta_entries take no mutable borrow.
    assert!(!entries.remove_run_id("test-inv-absent"));
    assert!(!entries.apply_delta_entries(Vec::new(), &["test-inv-absent".to_owned()]));
    assert_eq!(entries.stamp(), stamp_before);
    assert_eq!(entries.dirty_keys_since(epoch_before), Ok(None));

    // C4: id present in both updated (unchanged) and removed ends as the updated entry.
    assert!(!entries.apply_delta_entries(vec![entry_a.clone()], &["test-inv-a".to_owned()]));
    assert!(entries.contains_run_id("test-inv-a"));
    assert_eq!(entries.stamp(), stamp_before);

    // C4: id present in both updated (reordered) and removed ends as the updated entry.
    let mut entry_b_newer = entry_b.clone();
    let mut disk_b_newer = (*entry_b_newer.disk).clone();
    disk_b_newer.started_at = Some("2026-12-14T11:00:00.000Z".to_owned());
    entry_b_newer.disk = Arc::new(disk_b_newer);
    entry_b_newer.summary.started_at = Some("2026-12-14T11:00:00.000Z".to_owned());
    assert!(entries.apply_delta_entries(vec![entry_b_newer.clone()], &["test-inv-b".to_owned()],));
    assert_eq!(entries.iter().next().unwrap().summary.run_id, "test-inv-b");
    assert_ne!(entries.stamp(), stamp_before);
    entries.assert_matches_from_scratch("overlap updated+removed");

    // C4 + C3 + C2: two updated entries sharing summary.run_id are both kept
    // in disk list order (never overwriting the first), with summary.run_id
    // lookup kept separate from disk order fields.
    let mut dup_older = entry_a.clone();
    let mut dup_older_disk = (*dup_older.disk).clone();
    dup_older_disk.started_at = Some("2026-12-14T08:00:00.000Z".to_owned());
    dup_older_disk.run_id = "disk-order-z".to_owned();
    dup_older.disk = Arc::new(dup_older_disk);
    dup_older.summary.started_at = Some("2026-12-14T08:00:00.000Z".to_owned());

    let mut dup_newer = entry_a.clone();
    let mut dup_newer_disk = (*dup_newer.disk).clone();
    dup_newer_disk.started_at = Some("2026-12-14T12:00:00.000Z".to_owned());
    dup_newer_disk.run_id = "disk-order-a".to_owned();
    dup_newer.disk = Arc::new(dup_newer_disk);
    dup_newer.summary.started_at = Some("2026-12-14T12:00:00.000Z".to_owned());

    // Pass older before newer in `updated` to verify C3 list-order iteration
    // independent of insertion order.
    assert!(entries.apply_delta_entries(vec![dup_older, dup_newer], &[]));
    let dup_disk_ids: Vec<&str> = entries
        .with_run_id("test-inv-a")
        .map(|entry| entry.disk.run_id.as_str())
        .collect();
    assert_eq!(
        dup_disk_ids,
        vec!["disk-order-a", "disk-order-z"],
        "with_run_id must preserve both duplicates in canonical disk list order"
    );
    assert!(!entries.has_unique_run_ids());
    entries.assert_matches_from_scratch("duplicate updated batch");

    // C7 canaries: whole-container replace_all, From<Vec>, and Clone all
    // charge TEST_RUN_ENTRY_INSTALL_VISITS proportionally to entry count.
    let current_vec = entries.to_vec();
    let expected_replace_visits = entries.len() + current_vec.len();
    TEST_RUN_ENTRY_INSTALL_VISITS.with(|c| c.set(0));
    entries.replace_all(current_vec.clone());
    assert_eq!(
        TEST_RUN_ENTRY_INSTALL_VISITS.with(|c| c.get()),
        expected_replace_visits,
        "replace_all must count every dropped and inserted entry in TEST_RUN_ENTRY_INSTALL_VISITS"
    );
    TEST_RUN_ENTRY_INSTALL_VISITS.with(|c| c.set(0));
    let built = TestRunEntries::from(current_vec);
    assert_eq!(
        TEST_RUN_ENTRY_INSTALL_VISITS.with(|c| c.get()),
        built.len(),
        "From<Vec<TestRunEntry>> must charge every constructed entry"
    );
    TEST_RUN_ENTRY_INSTALL_VISITS.with(|c| c.set(0));
    let cloned = built.clone();
    assert_eq!(
        TEST_RUN_ENTRY_INSTALL_VISITS.with(|c| c.get()),
        cloned.len(),
        "Clone must charge every cloned entry"
    );
    entries.assert_matches_from_scratch("after replace_all");
}

fn assert_compacted_cache_matches_rebuild(
    actual: &TestRunCompactedTargetsCache,
    inner: &StateInner,
    label: &str,
) {
    let mut expected = TestRunCompactedTargetsCache::default();
    expected.rebuild(inner);
    assert_eq!(
        actual.targets.len(),
        expected.targets.len(),
        "targets.len mismatch at {label}"
    );
    for (key, expected_target) in &expected.targets {
        let actual_target = actual
            .targets
            .get(key)
            .unwrap_or_else(|| panic!("missing target key {key} at {label}"));
        assert_eq!(
            actual_target.run_id, expected_target.run_id,
            "target run_id mismatch for {key} at {label}"
        );
        assert_eq!(
            actual_target.run_dir, expected_target.run_dir,
            "target run_dir mismatch for {key} at {label}"
        );
        assert_eq!(
            actual_target.observation_ids, expected_target.observation_ids,
            "target observation_ids mismatch for {key} at {label}"
        );
        assert_eq!(
            actual_target.artifact_unavailable, expected_target.artifact_unavailable,
            "target artifact_unavailable mismatch for {key} at {label}"
        );
        assert_eq!(
            actual_target.artifact_conflict, expected_target.artifact_conflict,
            "target artifact_conflict mismatch for {key} at {label}"
        );
    }
    assert_eq!(
        actual.dir_key_by_run_id, expected.dir_key_by_run_id,
        "dir_key_by_run_id mismatch at {label}"
    );
    assert_eq!(
        actual.audit_order, expected.audit_order,
        "audit_order mismatch at {label}"
    );
    assert_eq!(
        actual.by_parent, expected.by_parent,
        "by_parent mismatch at {label}"
    );
    assert_eq!(
        actual.by_observation_id, expected.by_observation_id,
        "by_observation_id mismatch at {label}"
    );
    assert_eq!(
        actual.uninstalled_run_ids, expected.uninstalled_run_ids,
        "uninstalled_run_ids mismatch at {label}"
    );
}

#[test]
fn compacted_cache_collision_fallback_matches_rebuild_for_batch_and_existing_collisions() {
    let fixture = RunFixture::new("delta-f2-collision-fallback");
    let owner = running_owner(&fixture, "f2-collision-owner");
    let (base_id, _base_obs, _base_dir, _base_reg, _base_obs_row) =
        seed_durable_compacted_run(&fixture, &owner, "f2-col-base");
    let t0 = std::time::Instant::now();
    fixture
        .state
        .refresh_test_runs_from_with_clock("initial", &|| t0);

    let mut cache = {
        let inner = fixture.state.inner.lock().unwrap();
        inner.test_runs.compacted_targets_cache.clone()
    };
    let shared_dir = fixture.runs_dir().join("test-f2-shared-collision-dir");
    let shared_display = test_run_display_path(&shared_dir);
    let shared_key = test_run_path_key(&shared_display);

    // Shape 1: two dirty runs newly claiming the same normalized directory key
    // in one batch must fall back to full rebuild (deterministic winner by
    // BTreeMap run_id order, no stale loser observations).
    {
        let mut inner = fixture.state.inner.lock().unwrap();
        let template = inner.test_run_compacted.get(&base_id).unwrap().clone();
        for (run_id, obs_id) in [
            ("test-f2-col-a", "obs-f2-col-a"),
            ("test-f2-col-b", "obs-f2-col-b"),
        ] {
            let mut row = template.clone();
            row.summary.run_id = run_id.to_owned();
            row.summary.run_dir = shared_display.clone();
            if let Some(obs) = row.observations.first_mut() {
                obs.execution_id = obs_id.to_owned();
                obs.summary.run_id = obs_id.to_owned();
            }
            inner.test_run_compacted.insert(run_id.to_owned(), row);
            inner
                .test_runs
                .compactions_durable
                .insert(run_id.to_owned());
        }
        cache.reconcile_or_rebuild(&inner);
        assert_eq!(
            cache.targets.get(&shared_key).map(|t| t.run_id.as_str()),
            Some("test-f2-col-b"),
            "batch collision must fall back to rebuild with deterministic BTreeMap winner"
        );
        assert_compacted_cache_matches_rebuild(&cache, &inner, "two dirty claimants in one batch");
    }

    // Shape 2: removing the winning run of an already-existing collision must
    // fall back to full rebuild and restore the surviving run `test-f2-col-a`
    // as the owner of `shared_key` in targets, audit_order, by_parent, and
    // by_observation_id.
    {
        let mut inner = fixture.state.inner.lock().unwrap();
        inner.test_runs.compactions_durable.remove("test-f2-col-b");
        cache.reconcile_or_rebuild(&inner);
        assert_eq!(
            cache.targets.get(&shared_key).map(|t| t.run_id.as_str()),
            Some("test-f2-col-a"),
            "removing winner of existing collision must restore surviving run via rebuild"
        );
        assert_compacted_cache_matches_rebuild(&cache, &inner, "existing collision winner removed");
    }
}

#[test]
fn compacted_audit_flag_writeback_advances_dirty_epoch_without_replaying_on_next_compaction() {
    let fixture = RunFixture::new("delta-f2-audit-writeback-epoch");
    let owner = running_owner(&fixture, "f2-audit-epoch-owner");
    let (c1_id, _c1_obs, c1_dir, _c1_reg, _c1_obs_row) =
        seed_durable_compacted_run(&fixture, &owner, "f2-audit-c1");
    let (_c2_id, _c2_obs, _c2_dir, _c2_reg, _c2_obs_row) =
        seed_durable_compacted_run(&fixture, &owner, "f2-audit-c2");
    let (cand_id, cand_obs_id, cand_dir) = registered_alias(&fixture, &owner, "f2-audit-cand");

    let t0 = std::time::Instant::now();
    fixture
        .state
        .refresh_test_runs_from_with_clock("initial", &|| t0);
    assert!(
        !fixture
            .state
            .inner
            .lock()
            .unwrap()
            .test_run_compacted
            .get(&c1_id)
            .unwrap()
            .artifact_unavailable
    );

    // Delete c1's directory on disk and run a forced audit scan so audit
    // writeback flips `c1.artifact_unavailable` to true and advances both
    // `compacted_stamp` and `compacted_dirty`.
    fs::remove_dir_all(&c1_dir).unwrap();
    fixture
        .state
        .refresh_test_runs_from_with_clock("direct", &|| t0 + Duration::from_secs(2));
    assert!(
        fixture
            .state
            .inner
            .lock()
            .unwrap()
            .test_run_compacted
            .get(&c1_id)
            .unwrap()
            .artifact_unavailable,
        "audit scan must flip c1 artifact_unavailable to true"
    );

    // Now compact `cand_id` (1 new compacted run). Reconciling the cache must
    // visit ONLY `cand_id` (1 scan), without replaying already-applied `c1_id`.
    {
        let mut inner = fixture.state.inner.lock().unwrap();
        let reg = inner.test_run_registrations.remove(&cand_id).unwrap();
        let obs = inner.test_run_observations.remove(&cand_obs_id).unwrap();
        inner.test_runs.entries.remove_run_id(&cand_id);
        let template = inner.test_run_compacted.get(&c1_id).unwrap().clone();
        let mut row = template;
        row.summary.run_id = cand_id.clone();
        row.summary.run_dir = test_run_display_path(&cand_dir);
        row.registration = Some(reg);
        row.observations = vec![obs];
        row.artifact_unavailable = false;
        row.artifact_conflict = false;
        inner.test_run_compacted.insert(cand_id.clone(), row);
        inner.test_runs.compactions_durable.insert(cand_id.clone());
    }
    TEST_RUN_LOCK_COMPACTED_SCANS.with(|c| c.set(0));
    fixture
        .state
        .refresh_test_runs_from_with_clock("active", &|| t0 + Duration::from_secs(4));
    assert_eq!(
        TEST_RUN_LOCK_COMPACTED_SCANS.with(|c| c.get()),
        1,
        "next compaction after audit writeback must reconcile only the 1 newly compacted run, not replay c1"
    );
}
