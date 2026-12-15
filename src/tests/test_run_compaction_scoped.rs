// Test-only child of src/tests/test_run_compaction.rs.
// Owns run-scoped compaction, per-project kept-set maintenance, merged-wait
// subject resolution, pending-fence bounds, and compaction fence failure
// recovery regression tests.
use super::delta_bounds::{
    compacted_ids, create_second_project, running_results, write_settled_passed_run,
};
use super::*;

fn unscoped_compaction_selection_for_project(
    inner: &StateInner,
    project_id: &Option<String>,
) -> (BTreeSet<String>, BTreeSet<String>) {
    let candidate_ids = collect_unscoped_compaction_candidates(inner);
    let mut runs = Vec::new();
    for run_id in candidate_ids {
        if let Some(run) = test_run_compaction_summary(inner, &run_id)
            && &run.project_id == project_id
        {
            runs.push(run);
        }
    }
    runs.sort_by(|a, b| {
        b.ended_at
            .cmp(&a.ended_at)
            .then_with(|| a.run_id.cmp(&b.run_id))
    });
    let mut retained = BTreeSet::new();
    let mut to_compact = BTreeSet::new();
    for run in runs {
        if !test_run_compaction_eligible(inner, &run) {
            continue;
        }
        if retained.len() < TEST_RUN_TERMINAL_RUNS_PER_PROJECT {
            retained.insert(run.run_id);
        } else {
            to_compact.insert(run.run_id);
        }
    }
    (retained, to_compact)
}

fn live_eligible_retained_ids_for_project(
    inner: &StateInner,
    project_id: &Option<String>,
) -> BTreeSet<String> {
    let (retained, to_compact) = unscoped_compaction_selection_for_project(inner, project_id);
    assert!(
        to_compact.is_empty(),
        "no eligible run should remain uncompacted after the scoped pass; leftover: {to_compact:?}"
    );
    retained
}

/// Seeds `count` valid, compaction-eligible terminal observation rows for
/// `session` in `workdir` using one real template command lifecycle plus a
/// single batch commit (instead of `2 * count` synchronous SQLite saves).
fn seed_safe_observations_batch(
    fixture: &RunFixture,
    session: &str,
    workdir: &FsPath,
    prefix: &str,
    count: usize,
) {
    assert!(count > 0 && count <= 60);
    let template_key = format!("{prefix}-0");
    fixture.state.note_engram_command_started(
        session,
        &EngramObservationProvenance::Ambient,
        &template_key,
        Some("cargo test"),
        Some(&workdir.to_string_lossy()),
    );
    fixture.state.observe_test_command_end(
        session,
        &EngramObservationProvenance::Ambient,
        &template_key,
        Some(EngramCommandExit::Code(0)),
    );
    let template_tool = sha256_hex(template_key.as_bytes());
    let mut inner = fixture.state.inner.lock().unwrap();
    let template = inner
        .test_run_observations
        .values()
        .find(|row| row.tool_identity == template_tool)
        .expect("template observation must exist")
        .clone();
    assert!(
        test_run_final_unbound_valid(&template),
        "template observation must carry valid final-unbound proof"
    );
    // Give the template row itself a controlled timestamp so filler ordering
    // never depends on the host wall clock.
    let template_id = template.execution_id.clone();
    inner.test_run_observations.update(&template_id, |row| {
        row.summary.started_at = Some("2026-12-14T08:00:00.000Z".to_owned());
        row.summary.ended_at = Some("2026-12-14T08:00:30.000Z".to_owned());
        row.final_unbound_proof = test_run_final_unbound_identity(row).map(|terminal_identity| {
            TestRunFinalUnboundProof {
                version: 1,
                terminal_identity,
            }
        });
        assert!(test_run_final_unbound_valid(row));
    });
    for idx in 1..count {
        let mut row = template.clone();
        let key = format!("{prefix}-{idx}");
        let tool_identity = sha256_hex(key.as_bytes());
        let exec_id = format!(
            "observed-{}",
            sha256_hex(format!("{session}:{idx}:{tool_identity}").as_bytes())
        );
        row.execution_id = exec_id.clone();
        row.tool_identity = tool_identity;
        row.summary.run_id = exec_id.clone();
        row.summary.started_at = Some(format!("2026-12-14T08:{idx:02}:00.000Z"));
        row.summary.ended_at = Some(format!("2026-12-14T08:{idx:02}:30.000Z"));
        row.final_unbound_proof = test_run_final_unbound_identity(&row).map(|terminal_identity| {
            TestRunFinalUnboundProof {
                version: 1,
                terminal_identity,
            }
        });
        assert!(test_run_final_unbound_valid(&row));
        inner.test_run_observations.insert(exec_id.clone(), row);
        inner.test_runs.observations_durable.insert(exec_id);
    }
    inner.test_runs.compaction_examined_revision = None;
    fixture.state.commit_locked(&mut inner).unwrap();
}

fn measure_within_project_terminal_delta_compaction(ineligible_history_count: usize) -> usize {
    let fixture = RunFixture::new(&format!(
        "delta-within-project-terminal-{ineligible_history_count}"
    ));
    let owner = running_owner(
        &fixture,
        &format!("owner-within-proj-t1-{ineligible_history_count}"),
    );
    let project_id = {
        let inner = fixture.state.inner.lock().unwrap();
        inner
            .find_session_index(&owner)
            .and_then(|idx| inner.sessions[idx].session.project_id.clone())
    };

    // Seed `ineligible_history_count` ineligible terminal runs inside the SAME project
    // (unregistered disk runs have restart_would_void_evidence != Some(false)).
    for idx in 0..ineligible_history_count {
        write_settled_passed_run(
            &fixture.runs_dir(),
            &fixture.root,
            &format!("test-ineligible-t1-{idx}"),
            &owner,
            &format!("2026-12-14T06:{idx:02}:00.000Z"),
            &format!("2026-12-14T06:{idx:02}:30.000Z"),
        );
    }

    // Create one Running registered run with a merged ambient observation that
    // will transition via the real scanner path, then seed the project's kept
    // set to TEST_RUN_TERMINAL_RUNS_PER_PROJECT valid terminal filler rows in
    // one batch.
    let finishing_id = format!("test-{}", Uuid::new_v4());
    let finishing_key = format!("finishing-within-proj-{ineligible_history_count}");
    let finishing_cmd = "node scripts/test-launcher.mjs full";
    fixture.state.note_engram_command_started(
        &owner,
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
    finishing_req["owner"] = json!(owner);
    let finishing_dir = write_run(
        &fixture.runs_dir(),
        &finishing_id,
        finishing_req,
        Some(running_results(&finishing_id, "stage-1")),
    );
    fixture
        .state
        .register_test_run(&owner, registration_request(&finishing_id, &finishing_dir))
        .unwrap();
    let t0 = std::time::Instant::now();
    fixture
        .state
        .refresh_test_runs_from_with_clock("initial", &|| t0);
    fixture.state.note_engram_command_finished_with_capture(
        &owner,
        &EngramObservationProvenance::Ambient,
        &finishing_key,
        finishing_cmd,
        &format!("RUN {}", test_run_display_path(&finishing_dir)),
        Some(EngramCommandExit::Code(0)),
        false,
    );
    seed_safe_observations_batch(
        &fixture,
        &owner,
        &fixture.root,
        &format!("t1-filler-{ineligible_history_count}"),
        TEST_RUN_TERMINAL_RUNS_PER_PROJECT,
    );
    fixture.state.step_test_run_compaction();
    assert!(compacted_ids(&fixture).is_empty());

    // Capture the expected pre-step retained set (with finishing_id added as newest
    // terminal run, the oldest of the full kept set must compact).
    let expected_oldest_kept = {
        let inner = fixture.state.inner.lock().unwrap();
        let (kept_before, to_compact_before) =
            unscoped_compaction_selection_for_project(&inner, &project_id);
        assert_eq!(kept_before.len(), TEST_RUN_TERMINAL_RUNS_PER_PROJECT);
        assert!(to_compact_before.is_empty());
        let mut sorted: Vec<_> = kept_before
            .iter()
            .filter_map(|id| test_run_compaction_summary(&inner, id))
            .collect();
        sorted.sort_by(|a, b| {
            b.ended_at
                .cmp(&a.ended_at)
                .then_with(|| a.run_id.cmp(&b.run_id))
        });
        let oldest = sorted.last().unwrap().run_id.clone();
        let mut expected_retained: BTreeSet<String> = kept_before;
        expected_retained.remove(&oldest);
        expected_retained.insert(finishing_id.clone());
        (expected_retained, BTreeSet::from([oldest]))
    };

    // Transition finishing_id to terminal Passed with a newer timestamp.
    let mut done_results = passed_results();
    done_results["runId"] = json!(finishing_id);
    done_results["ended"] = json!("2099-01-01T00:00:00.000Z");
    fs::write(finishing_dir.join("results.json"), done_results.to_string()).unwrap();

    TEST_RUN_COMPACTION_CANDIDATES_EXAMINED.with(|c| c.set(0));
    fixture
        .state
        .refresh_test_runs_from_with_clock("active", &|| t0 + Duration::from_secs(2));
    let examined = TEST_RUN_COMPACTION_CANDIDATES_EXAMINED.with(|c| c.get());

    // T3: retained and compacted run ids must match the unscoped pass selection.
    let actual_compacted: BTreeSet<String> = compacted_ids(&fixture).into_iter().collect();
    let actual_retained = {
        let inner = fixture.state.inner.lock().unwrap();
        live_eligible_retained_ids_for_project(&inner, &project_id)
    };
    assert_eq!(actual_compacted, expected_oldest_kept.1);
    assert_eq!(actual_retained, expected_oldest_kept.0);
    examined
}

#[test]
fn single_terminal_delta_bounds_compaction_candidates_within_one_project() {
    let small = measure_within_project_terminal_delta_compaction(2);
    let large = measure_within_project_terminal_delta_compaction(6);
    assert_eq!(
        small, large,
        "T1: single terminal delta in one project must examine equal compaction candidates regardless of ineligible terminal history size (2 vs 6)"
    );
}

fn measure_consumed_wait_merged_execution_compaction(ineligible_history_count: usize) -> usize {
    let fixture = RunFixture::new(&format!(
        "delta-within-project-wait-merged-{ineligible_history_count}"
    ));
    let owner = running_owner(
        &fixture,
        &format!("owner-within-proj-t2-{ineligible_history_count}"),
    );
    let waiter = running_owner(
        &fixture,
        &format!("waiter-within-proj-t2-{ineligible_history_count}"),
    );
    let project_id = {
        let inner = fixture.state.inner.lock().unwrap();
        inner
            .find_session_index(&owner)
            .and_then(|idx| inner.sessions[idx].session.project_id.clone())
    };

    // Seed `ineligible_history_count` ineligible terminal runs inside the SAME project.
    for idx in 0..ineligible_history_count {
        write_settled_passed_run(
            &fixture.runs_dir(),
            &fixture.root,
            &format!("test-ineligible-t2-{idx}"),
            &owner,
            &format!("2026-12-14T05:{idx:02}:00.000Z"),
            &format!("2026-12-14T05:{idx:02}:30.000Z"),
        );
    }

    // Create older artifact run R with merged execution observation E (E != R).
    let older_r_id = format!("test-{}", Uuid::new_v4());
    let obs_key = format!("older-merged-obs-{ineligible_history_count}");
    let obs_cmd = "node scripts/test-launcher.mjs full";
    fixture.state.note_engram_command_started(
        &owner,
        &EngramObservationProvenance::Ambient,
        &obs_key,
        Some(obs_cmd),
        Some(&fixture.root.to_string_lossy()),
    );
    let older_started = test_run_timestamp();
    let mut older_req = full_request(&fs::canonicalize(&fixture.root).unwrap(), &older_started);
    older_req["runId"] = json!(older_r_id);
    older_req["owner"] = json!(owner);
    let mut older_res = passed_results();
    older_res["runId"] = json!(older_r_id);
    older_res["started"] = json!(older_started);
    older_res["ended"] = json!("2026-12-14T07:00:30.000Z");
    let older_dir = write_run(&fixture.runs_dir(), &older_r_id, older_req, Some(older_res));
    fixture
        .state
        .register_test_run(&owner, registration_request(&older_r_id, &older_dir))
        .unwrap();
    fixture.state.note_engram_command_finished_with_capture(
        &owner,
        &EngramObservationProvenance::Ambient,
        &obs_key,
        obs_cmd,
        &format!("RUN {}", test_run_display_path(&older_dir)),
        Some(EngramCommandExit::Code(0)),
        false,
    );
    let t0 = std::time::Instant::now();
    fixture
        .state
        .refresh_test_runs_from_with_clock("initial", &|| t0);

    let execution_id_e = {
        let inner = fixture.state.inner.lock().unwrap();
        inner
            .test_run_observations
            .iter()
            .find_map(|(exec_id, row)| {
                row.artifact
                    .as_ref()
                    .is_some_and(|art| art.run_id == older_r_id)
                    .then(|| exec_id.clone())
            })
            .expect("merged execution observation E for older artifact run R must exist")
    };
    assert_ne!(execution_id_e, older_r_id);

    // Arm a wait naming ONLY execution id E so it holds R ineligible while R's project
    // holds a full TEST_RUN_TERMINAL_RUNS_PER_PROJECT kept set of newer safe runs.
    {
        let mut inner = fixture.state.inner.lock().unwrap();
        inner.test_run_waits.push(TestRunWaitRecord {
            id: format!("wait-merged-e-{ineligible_history_count}"),
            session_id: waiter.clone(),
            created_at: test_run_timestamp(),
            title: Some("wait on merged execution E".to_owned()),
            runs: vec![TestRunWaitRunLabel {
                remote: None,
                observation: None,
                run_id: execution_id_e.clone(),
                run_dir: older_dir.to_string_lossy().into_owned(),
                preset: TestRunPreset::Full,
                worktree: fixture.root.to_string_lossy().into_owned(),
                owner_session_id: Some(owner.clone()),
                started_at: Some("2026-12-14T07:00:00.000Z".to_owned()),
                request_identity: None,
                locator_identity: None,
                registration_backed: false,
                registration_progress: TestRunWaitRegistrationProgress::default(),
            }],
            run_ids: vec![execution_id_e.clone()],
            mode: DelegationWaitMode::All,
        });
    }

    // Fill the project with a full kept set of newer safe terminal runs in one batch.
    seed_safe_observations_batch(
        &fixture,
        &owner,
        &fixture.root,
        &format!("t2-filler-{ineligible_history_count}"),
        TEST_RUN_TERMINAL_RUNS_PER_PROJECT,
    );

    // Establish initial unscoped compaction pass and steady state: R stays uncompacted
    // because the wait on E holds it back.
    fixture
        .state
        .refresh_test_runs_from_with_clock("active", &|| t0 + Duration::from_secs(2));
    fixture.state.step_test_run_compaction();
    assert!(
        compacted_ids(&fixture).is_empty(),
        "wait on merged execution E must hold older artifact run R out of compaction"
    );
    {
        let inner = fixture.state.inner.lock().unwrap();
        assert!(
            test_run_compaction_summary(&inner, &execution_id_e).is_none(),
            "merged execution E must have no standalone compaction summary"
        );
        assert!(
            inner.test_runs.compaction_examined_revision.is_some(),
            "steady state must hold a settled compaction_examined_revision"
        );
    }

    // Consume the wait naming E (nothing else changes), compute the exact unscoped
    // reference selection on this exact post-consumption state, then step compaction.
    {
        let mut inner = fixture.state.inner.lock().unwrap();
        let stopped = consume_test_run_waits_for_stopped_session_locked(&mut inner, &waiter);
        assert_eq!(stopped.len(), 1);
    }
    let (expected_retained, expected_compacted) = {
        let inner = fixture.state.inner.lock().unwrap();
        unscoped_compaction_selection_for_project(&inner, &project_id)
    };
    assert_eq!(
        expected_compacted,
        BTreeSet::from([older_r_id.clone()]),
        "unscoped selection after consuming wait on E must select older artifact run R"
    );

    TEST_RUN_COMPACTION_CANDIDATES_EXAMINED.with(|c| c.set(0));
    fixture.state.step_test_run_compaction();
    let examined = TEST_RUN_COMPACTION_CANDIDATES_EXAMINED.with(|c| c.get());

    // T3: compacted and retained run ids must equal the unscoped pass selection.
    let actual_compacted: BTreeSet<String> = compacted_ids(&fixture).into_iter().collect();
    let actual_retained = {
        let inner = fixture.state.inner.lock().unwrap();
        live_eligible_retained_ids_for_project(&inner, &project_id)
    };
    assert_eq!(actual_compacted, expected_compacted);
    assert_eq!(actual_retained, expected_retained);
    examined
}

#[test]
fn consumed_wait_on_merged_execution_bounds_compaction_candidates_within_one_project() {
    let small = measure_consumed_wait_merged_execution_compaction(2);
    let large = measure_consumed_wait_merged_execution_compaction(6);
    assert_eq!(
        small, large,
        "T2: consumed wait naming merged execution E must examine equal compaction candidates regardless of ineligible terminal history size (2 vs 6)"
    );
}

#[test]
fn run_scoped_compaction_handles_project_change_and_emptying_kept_set() {
    let fixture = RunFixture::new("delta-project-change-empty-kept");
    let owner_a = running_owner(&fixture, "owner-proj-change-a");
    let project_a = {
        let inner = fixture.state.inner.lock().unwrap();
        inner
            .find_session_index(&owner_a)
            .and_then(|idx| inner.sessions[idx].session.project_id.clone())
    };
    let (project_b, root_b, runs_dir_b) = create_second_project(&fixture, "proj-change-b");
    let owner_b = create_test_project_session(&fixture.state, Agent::Codex, &project_b, &root_b);
    {
        let (runtime_b, _commands_b) = test_codex_runtime_handle("owner-proj-change-b");
        let mut inner = fixture.state.inner.lock().unwrap();
        let idx = inner.find_session_index(&owner_b).unwrap();
        inner.sessions[idx].runtime = SessionRuntime::Codex(runtime_b);
    }
    let project_b_opt = Some(project_b.clone());

    // Project A holds a single eligible terminal artifact run (registered with
    // a merged ambient observation, just like T2) that will move to Project B
    // and leave Project A with an empty kept set.
    let moved_id = format!("test-{}", Uuid::new_v4());
    let moved_key = "proj-change-moved-obs";
    let moved_cmd = "node scripts/test-launcher.mjs full";
    fixture.state.note_engram_command_started(
        &owner_a,
        &EngramObservationProvenance::Ambient,
        moved_key,
        Some(moved_cmd),
        Some(&fixture.root.to_string_lossy()),
    );
    let moved_started = test_run_timestamp();
    let mut moved_req = full_request(&fs::canonicalize(&fixture.root).unwrap(), &moved_started);
    moved_req["runId"] = json!(moved_id);
    moved_req["owner"] = json!(owner_a);
    let mut moved_res = passed_results();
    moved_res["runId"] = json!(moved_id);
    moved_res["started"] = json!(moved_started);
    moved_res["ended"] = json!("2099-01-01T00:00:00.000Z");
    let moved_dir = write_run(&fixture.runs_dir(), &moved_id, moved_req, Some(moved_res));
    fixture
        .state
        .register_test_run(&owner_a, registration_request(&moved_id, &moved_dir))
        .unwrap();
    fixture.state.note_engram_command_finished_with_capture(
        &owner_a,
        &EngramObservationProvenance::Ambient,
        moved_key,
        moved_cmd,
        &format!("RUN {}", test_run_display_path(&moved_dir)),
        Some(EngramCommandExit::Code(0)),
        false,
    );

    // Project B holds a full kept set of eligible terminal runs (batch-seeded)
    // plus 3 ineligible terminal runs that must not be examined on a run-scoped pass.
    seed_safe_observations_batch(
        &fixture,
        &owner_b,
        &root_b,
        "proj-change-b-safe",
        TEST_RUN_TERMINAL_RUNS_PER_PROJECT,
    );
    for idx in 0..3 {
        write_settled_passed_run(
            &runs_dir_b,
            &root_b,
            &format!("test-ineligible-proj-b-{idx}"),
            &owner_b,
            &format!("2026-12-14T06:{idx:02}:00.000Z"),
            &format!("2026-12-14T06:{idx:02}:30.000Z"),
        );
    }

    let t0 = std::time::Instant::now();
    fixture
        .state
        .refresh_test_runs_from_with_clock("initial", &|| t0);
    fixture.state.step_test_run_compaction();
    {
        let inner = fixture.state.inner.lock().unwrap();
        assert_eq!(
            inner.test_runs.compaction_kept_by_project.get(&project_a),
            Some(&BTreeSet::from([moved_id.clone()]))
        );
        assert_eq!(
            inner
                .test_runs
                .compaction_kept_by_project
                .get(&project_b_opt)
                .map(BTreeSet::len),
            Some(TEST_RUN_TERMINAL_RUNS_PER_PROJECT)
        );
    }

    // Move `moved_id` from Project A to Project B by updating its durable
    // registration project and driving the real scanner rescan (`index.rs`
    // `record_compaction_affected`), without manual `mark_compaction_run_locked`.
    {
        let mut inner = fixture.state.inner.lock().unwrap();
        inner
            .test_run_registrations
            .update(&moved_id, |row| row.project_id = project_b_opt.clone());
    }
    let (expected_b_retained, expected_b_compacted) = {
        let mut inner = fixture.state.inner.lock().unwrap();
        let orig_entry_proj = inner
            .test_runs
            .entries
            .with_run_id(&moved_id)
            .next()
            .unwrap()
            .summary
            .project_id
            .clone();
        inner
            .test_runs
            .entries
            .update_by_run_id(&moved_id, |entry| {
                entry.summary.project_id = project_b_opt.clone();
            });
        let selection = unscoped_compaction_selection_for_project(&inner, &project_b_opt);
        inner
            .test_runs
            .entries
            .update_by_run_id(&moved_id, |entry| {
                entry.summary.project_id = orig_entry_proj.clone();
            });
        selection
    };
    assert_eq!(expected_b_compacted.len(), 1);
    assert!(expected_b_retained.contains(&moved_id));

    TEST_RUN_COMPACTION_CANDIDATES_EXAMINED.with(|c| c.set(0));
    fixture
        .state
        .refresh_test_runs_from_with_clock("active", &|| t0 + Duration::from_secs(2));
    let examined = TEST_RUN_COMPACTION_CANDIDATES_EXAMINED.with(|c| c.get());
    assert_eq!(
        examined,
        TEST_RUN_TERMINAL_RUNS_PER_PROJECT + 1,
        "run-scoped project change must examine only the moved run plus Project B's kept set, not Project B's 3 ineligible runs"
    );
    let actual_compacted: BTreeSet<String> = compacted_ids(&fixture).into_iter().collect();
    assert_eq!(actual_compacted, expected_b_compacted);
    let inner = fixture.state.inner.lock().unwrap();
    assert_eq!(
        inner.test_runs.compaction_kept_by_project.get(&project_a),
        None,
        "Project A's kept set must be rewritten to empty when its sole kept run leaves"
    );
    assert_eq!(
        inner
            .test_runs
            .compaction_kept_by_project
            .get(&project_b_opt),
        Some(&expected_b_retained)
    );
}

#[test]
fn compaction_fence_enqueue_reports_whether_pending_entry_was_inserted() {
    let mut fixture = RunFixture::new("delta-compaction-fence-bool");
    fixture.state.select_test_scripted_engram_budget_clock();
    let owner = running_owner(&fixture, "owner-fence-bool");
    fill_safe(&fixture, &owner, 1);
    let run_id = fixture
        .state
        .inner
        .lock()
        .unwrap()
        .test_run_observations
        .keys()
        .next()
        .unwrap()
        .clone();
    let sample_row = {
        let inner = fixture.state.inner.lock().unwrap();
        let summary = test_run_compaction_summary(&inner, &run_id).unwrap();
        TestRunCompacted {
            compacted: true,
            request_identity: None,
            request_stamp: None,
            results_stamp: None,
            registration: None,
            observations: Vec::new(),
            artifact_unavailable: false,
            summary: test_run_minimal_summary(summary),
            reason: "test fence enqueue return value".to_owned(),
            artifact_conflict: false,
        }
    };

    // Closed persist channel must return false and leave compaction_persistence empty.
    let (closed_tx, closed_rx) = std::sync::mpsc::channel::<PersistRequest>();
    drop(closed_rx);
    fixture.state.persist_tx = closed_tx;
    {
        let inner = fixture.state.inner.lock().unwrap();
        assert!(
            !fixture
                .state
                .queue_test_run_compaction_fence(&inner, sample_row.clone()),
            "closed persist channel must report false"
        );
        assert!(
            inner.test_runs.compaction_persistence.is_empty(),
            "failed fence send must not insert a pending entry"
        );
    }

    // Open persist channel must return true and insert the pending entry.
    let (open_tx, _open_rx) = std::sync::mpsc::channel::<PersistRequest>();
    fixture.state.persist_tx = open_tx;
    {
        let inner = fixture.state.inner.lock().unwrap();
        assert!(
            fixture
                .state
                .queue_test_run_compaction_fence(&inner, sample_row),
            "open persist channel must report true"
        );
        assert!(
            inner.test_runs.compaction_persistence.contains_key(&run_id),
            "successful fence send must insert the pending entry"
        );
    }
}

fn measure_scoped_compaction_with_unrelated_pending_fences(
    unrelated_pending_count: usize,
) -> (usize, usize) {
    let mut fixture = RunFixture::new(&format!(
        "delta-unrelated-pending-fences-{unrelated_pending_count}"
    ));
    fixture.state.select_test_scripted_engram_budget_clock();
    let owner_a = running_owner(
        &fixture,
        &format!("owner-pending-a-{unrelated_pending_count}"),
    );
    let (project_b, root_b, _runs_dir_b) = create_second_project(
        &fixture,
        &format!("pending-proj-b-{unrelated_pending_count}"),
    );
    let owner_b = create_test_project_session(&fixture.state, Agent::Codex, &project_b, &root_b);
    {
        let (runtime_b, _commands_b) =
            test_codex_runtime_handle(&format!("owner-pending-b-{unrelated_pending_count}"));
        let mut inner = fixture.state.inner.lock().unwrap();
        let idx = inner.find_session_index(&owner_b).unwrap();
        inner.sessions[idx].runtime = SessionRuntime::Codex(runtime_b);
    }
    seed_safe_observations_batch(
        &fixture,
        &owner_a,
        &fixture.root,
        &format!("pending-a-{unrelated_pending_count}"),
        2,
    );
    seed_safe_observations_batch(
        &fixture,
        &owner_b,
        &root_b,
        &format!("pending-b-{unrelated_pending_count}"),
        unrelated_pending_count,
    );
    let t0 = std::time::Instant::now();
    fixture
        .state
        .refresh_test_runs_from_with_clock("initial", &|| t0);
    fixture.state.step_test_run_compaction();

    // Queue `unrelated_pending_count` pending compaction fences in Project B only.
    let (open_tx, _open_rx) = std::sync::mpsc::channel::<PersistRequest>();
    fixture.state.persist_tx = open_tx;
    let project_b_opt = Some(project_b);
    let (target_a_id, b_rows): (String, Vec<TestRunCompacted>) = {
        let inner = fixture.state.inner.lock().unwrap();
        let target_a_id = inner
            .test_run_observations
            .values()
            .find(|row| row.summary.project_id == Some(fixture.project_id.clone()))
            .unwrap()
            .execution_id
            .clone();
        let b_rows = inner
            .test_run_observations
            .values()
            .filter(|row| row.summary.project_id == project_b_opt)
            .map(|row| TestRunCompacted {
                compacted: true,
                request_identity: None,
                request_stamp: None,
                results_stamp: None,
                registration: None,
                observations: Vec::new(),
                artifact_unavailable: false,
                summary: test_run_minimal_summary(row.summary.clone()),
                reason: "unrelated project pending fence".to_owned(),
                artifact_conflict: false,
            })
            .collect();
        (target_a_id, b_rows)
    };
    assert_eq!(b_rows.len(), unrelated_pending_count);
    {
        let mut inner = fixture.state.inner.lock().unwrap();
        for row in b_rows {
            assert!(fixture.state.queue_test_run_compaction_fence(&inner, row));
        }
        mark_compaction_run_locked(&mut inner, &target_a_id);
    }

    TEST_RUN_COMPACTION_CANDIDATES_EXAMINED.with(|c| c.set(0));
    TEST_RUN_COMPACTION_PENDING_VISITS.with(|c| c.set(0));
    let trace = {
        let mut inner = fixture.state.inner.lock().unwrap();
        fixture
            .state
            .run_pending_test_run_compaction_locked(&mut inner, HashSet::new(), HashSet::new())
            .expect("marked Project A run must trigger a scoped compaction pass")
    };
    assert_eq!(
        trace.population, 2,
        "scoped compaction pass must examine only Project A's 2 runs"
    );
    (
        TEST_RUN_COMPACTION_CANDIDATES_EXAMINED.with(|c| c.get()),
        TEST_RUN_COMPACTION_PENDING_VISITS.with(|c| c.get()),
    )
}

#[test]
fn scoped_compaction_ignores_unrelated_project_pending_fences() {
    let one = measure_scoped_compaction_with_unrelated_pending_fences(1);
    let five = measure_scoped_compaction_with_unrelated_pending_fences(5);
    assert_eq!(
        one, five,
        "run-scoped compaction in Project A must not scan or visit unrelated Project B pending fences (1 vs 5)"
    );
}

#[test]
fn failed_compaction_fence_enqueue_rolls_back_and_retries_proof_fallback() {
    let mut fixture = RunFixture::new("delta-compaction-fence-failure-recovery");
    fixture.state.select_test_scripted_engram_budget_clock();
    let owner = running_owner(&fixture, "owner-fence-fail");
    seed_safe_observations_batch(
        &fixture,
        &owner,
        &fixture.root,
        "fence-fail-filler",
        TEST_RUN_TERMINAL_RUNS_PER_PROJECT,
    );
    let t0 = std::time::Instant::now();
    fixture
        .state
        .refresh_test_runs_from_with_clock("initial", &|| t0);
    fixture.state.step_test_run_compaction();
    assert!(compacted_ids(&fixture).is_empty());

    // 1. BackgroundQueued compaction proof save whose fence enqueue fails must
    // roll back `test_run_compacted`, leave `compaction_persistence` empty, and
    // clear `compaction_examined_revision` so the pass retries.
    let (persist_tx, persist_rx) = std::sync::mpsc::channel::<PersistRequest>();
    fixture.state.persist_tx = persist_tx;
    let extra_id = {
        let mut inner = fixture.state.inner.lock().unwrap();
        let template = inner.test_run_observations.values().next().unwrap().clone();
        let mut row = template;
        let tool_identity = sha256_hex(b"fence-fail-extra");
        let exec_id = format!("observed-{}", sha256_hex(b"fence-fail-extra-exec"));
        row.execution_id = exec_id.clone();
        row.tool_identity = tool_identity;
        row.summary.run_id = exec_id.clone();
        row.summary.started_at = Some("2099-01-01T00:00:00.000Z".to_owned());
        row.summary.ended_at = Some("2099-01-01T00:00:30.000Z".to_owned());
        row.final_unbound_proof = test_run_final_unbound_identity(&row).map(|terminal_identity| {
            TestRunFinalUnboundProof {
                version: 1,
                terminal_identity,
            }
        });
        assert!(test_run_final_unbound_valid(&row));
        inner.test_run_observations.insert(exec_id.clone(), row);
        inner.test_runs.observations_durable.insert(exec_id.clone());
        mark_compaction_run_locked(&mut inner, &exec_id);
        exec_id
    };
    TEST_RUN_COMPACTION_FENCE_SEND_FAIL.with(|flag| flag.set(true));
    {
        let mut inner = fixture.state.inner.lock().unwrap();
        let trace = fixture
            .state
            .run_pending_test_run_compaction_locked(&mut inner, HashSet::new(), HashSet::new())
            .expect("51st eligible run must trigger scoped compaction");
        assert_eq!(
            trace.persistence.failed, 1,
            "failed fence enqueue must record a compaction persistence failure"
        );
        assert!(
            inner.test_run_compacted.is_empty(),
            "failed fence enqueue must roll back test_run_compacted"
        );
        assert!(
            inner.test_runs.compaction_persistence.is_empty(),
            "failed fence enqueue must not leave a pending entry"
        );
        assert_eq!(
            inner.test_runs.compaction_examined_revision, None,
            "failed fence enqueue must trigger retry by clearing compaction_examined_revision"
        );
    }

    // 2. On the evidence-batch path (`observations.rs`), if a compacted proof's
    // fence enqueue fails after BackgroundQueued, one synchronous fallback
    // persists and confirms `compactions_durable`, clearing `compactions_revalidating`
    // so an installed compacted row is never stranded in unknown restart risk.
    let installed_row = {
        let inner = fixture.state.inner.lock().unwrap();
        let summary = test_run_compaction_summary(&inner, &extra_id).unwrap();
        TestRunCompacted {
            compacted: true,
            request_identity: None,
            request_stamp: None,
            results_stamp: None,
            registration: None,
            observations: Vec::new(),
            artifact_unavailable: false,
            summary: test_run_minimal_summary(summary),
            reason: "test revalidation fallback".to_owned(),
            artifact_conflict: false,
        }
    };
    TEST_RUN_COMPACTION_FENCE_SEND_FAIL.with(|flag| flag.set(true));
    {
        let mut inner = fixture.state.inner.lock().unwrap();
        inner
            .test_run_compacted
            .insert(extra_id.clone(), installed_row.clone());
        inner
            .test_runs
            .compactions_revalidating
            .insert(extra_id.clone());
        fixture
            .state
            .persist_test_run_evidence_batch_deferring_compaction_locked(
                &mut inner,
                Vec::new(),
                vec![installed_row.clone()],
            );
        assert!(
            inner.test_runs.compactions_durable.contains(&extra_id),
            "synchronous fallback after failed batch fence enqueue must confirm durability"
        );
        assert!(
            !inner.test_runs.compactions_revalidating.contains(&extra_id),
            "synchronous fallback must clear compactions_revalidating"
        );
    }

    // 3. If both fence enqueue AND the synchronous fallback fail (transient
    // storage outage), the exact installed compacted proof stays queued in
    // `compaction_revalidation_retry` with `compactions_revalidating` intact;
    // once storage recovers, `step_test_run_compaction()` retries and confirms
    // it without issuing a second lifecycle read.
    let saved_path = fixture.state.persistence_path.clone();
    let unwritable_dir = fixture.root.join("unwritable-compaction-retry-dir");
    fs::create_dir(&unwritable_dir).unwrap();
    fixture.state.persistence_path = Arc::new(unwritable_dir);
    TEST_RUN_COMPACTION_FENCE_SEND_FAIL.with(|flag| flag.set(true));
    {
        let mut inner = fixture.state.inner.lock().unwrap();
        // Make `extra_id` a genuinely installed, already-durable compacted row
        // (no live observation detail, durable already true) entering revalidation.
        inner.test_run_observations.remove(&extra_id);
        inner.test_runs.observations_durable.remove(&extra_id);
        assert!(test_run_compact_is_installed(&inner, &installed_row));
        inner
            .test_runs
            .compactions_revalidating
            .insert(extra_id.clone());
        fixture
            .state
            .persist_test_run_evidence_batch_deferring_compaction_locked(
                &mut inner,
                Vec::new(),
                vec![installed_row.clone()],
            );
        assert!(
            inner.test_runs.compactions_revalidating.contains(&extra_id),
            "failed synchronous fallback must keep compactions_revalidating set"
        );
        assert_eq!(
            test_run_compacted_summary(&inner, &installed_row)
                .registration
                .restart_would_void_evidence,
            None,
            "revalidating installed proof must report unknown restart risk until confirmed"
        );
        assert!(
            inner
                .test_runs
                .compaction_revalidation_retry
                .contains(&extra_id),
            "failed synchronous fallback must retain the installed proof for step retry"
        );
    }
    // Keep the background persist channel open: tick 1 drains the retry set and
    // enqueues an accepted background compaction fence.
    while persist_rx.try_recv().is_ok() {}
    fixture.state.step_test_run_compaction();
    let mut failed_retry_fence = false;
    while let Ok(request) = persist_rx.try_recv() {
        if let PersistRequest::Fence(fence) = request
            && matches!(&fence.target, PersistFenceTarget::TestRunCompaction(row) if row.summary.run_id == extra_id)
        {
            fence.finish(Err(PersistFenceError::WriteFailed(
                "transient sqlite failure".to_owned(),
            )));
            failed_retry_fence = true;
        }
    }
    assert!(
        failed_retry_fence,
        "first recovery tick must enqueue a background compaction fence for the queued proof"
    );
    // Tick 2 observes the failed accepted background fence and must requeue the
    // installed proof instead of stranding it in unknown restart risk.
    fixture.state.step_test_run_compaction();
    {
        let inner = fixture.state.inner.lock().unwrap();
        assert!(
            inner.test_runs.compactions_revalidating.contains(&extra_id),
            "failed background retry fence must keep compactions_revalidating set"
        );
        assert!(
            inner
                .test_runs
                .compaction_revalidation_retry
                .contains(&extra_id),
            "failed background retry fence must requeue the installed proof for the next tick"
        );
    }

    // 4. Simulate scanner metadata drift (`artifact_unavailable` toggled) while
    // a background retry fence is in flight: completing that stale-snapshot
    // fence with Ok(()) must preserve exact-row confirmation (NOT prematurely
    // clear revalidation) and requeue the current installed row for a fresh
    // fence on the next tick.
    fixture.state.persistence_path = saved_path;
    while persist_rx.try_recv().is_ok() {}
    fixture.state.step_test_run_compaction();
    let mut stale_snapshot_fence = false;
    while let Ok(request) = persist_rx.try_recv() {
        if let PersistRequest::Fence(fence) = request
            && matches!(&fence.target, PersistFenceTarget::TestRunCompaction(row) if row.summary.run_id == extra_id)
        {
            // Scanner toggles artifact_unavailable before the fence completes.
            {
                let mut inner = fixture.state.inner.lock().unwrap();
                let mut updated = inner.test_run_compacted.get(&extra_id).unwrap().clone();
                updated.artifact_unavailable = true;
                inner.test_run_compacted.insert(extra_id.clone(), updated);
            }
            fence.finish(Ok(()));
            stale_snapshot_fence = true;
        }
    }
    assert!(
        stale_snapshot_fence,
        "tick 3 must enqueue a background compaction fence before metadata drift"
    );
    fixture.state.step_test_run_compaction();
    {
        let inner = fixture.state.inner.lock().unwrap();
        assert!(
            inner.test_runs.compactions_revalidating.contains(&extra_id),
            "stale-snapshot fence completion must preserve exact-row guard and keep compactions_revalidating set"
        );
        assert!(
            inner
                .test_runs
                .compaction_revalidation_retry
                .contains(&extra_id),
            "metadata drift during an in-flight fence must requeue the current installed row"
        );
    }

    // Next tick fences the CURRENT updated row (`artifact_unavailable == true`);
    // completing it confirms durability, clears revalidation, and publishes
    // cleared restart risk without a second lifecycle read.
    let mut delta_rx = fixture
        .state
        .state_broadcast_senders
        .delta_events
        .subscribe();
    while persist_rx.try_recv().is_ok() {}
    fixture.state.step_test_run_compaction();
    let mut succeeded_current_fence = false;
    while let Ok(request) = persist_rx.try_recv() {
        if let PersistRequest::Fence(fence) = request
            && matches!(
                &fence.target,
                PersistFenceTarget::TestRunCompaction(row)
                    if row.summary.run_id == extra_id && row.artifact_unavailable
            )
        {
            fence.finish(Ok(()));
            succeeded_current_fence = true;
        }
    }
    assert!(
        succeeded_current_fence,
        "fresh recovery tick must fence the current installed row with updated artifact_unavailable=true"
    );
    fixture.state.step_test_run_compaction();
    {
        let inner = fixture.state.inner.lock().unwrap();
        let current_row = inner.test_run_compacted.get(&extra_id).unwrap();
        assert!(current_row.artifact_unavailable);
        assert!(
            inner.test_runs.compactions_durable.contains(&extra_id),
            "step_test_run_compaction must confirm the retried current installed proof once its fence succeeds"
        );
        assert!(
            !inner.test_runs.compactions_revalidating.contains(&extra_id),
            "step_test_run_compaction must clear compactions_revalidating after current-row confirmation"
        );
        assert_eq!(
            test_run_compacted_summary(&inner, current_row)
                .registration
                .restart_would_void_evidence,
            Some(false),
            "confirmed installed proof must clear unknown restart risk without a second lifecycle read"
        );
        assert!(
            !inner
                .test_runs
                .compaction_revalidation_retry
                .contains(&extra_id),
            "confirmed retry must leave compaction_revalidation_retry"
        );
    }
    let mut published_cleared_risk = false;
    while let Ok(payload) = delta_rx.try_recv() {
        if let Ok(DeltaEvent::TestRunRemoved { run_id, .. }) =
            serde_json::from_str::<DeltaEvent>(&payload)
            && run_id == extra_id
        {
            published_cleared_risk = true;
        }
    }
    assert!(
        published_cleared_risk,
        "confirmed installed proof recovery must publish the cleared restart-risk delta"
    );
}

fn measure_project_wide_intersection_visits_after_run_only_dirty_log_wrap(
    unrelated_project_b_terminal_runs: usize,
) -> usize {
    let fixture = RunFixture::new(&format!(
        "delta-compaction-dirty-log-wrap-{unrelated_project_b_terminal_runs}"
    ));
    let owner_a = running_owner(
        &fixture,
        &format!("owner-dirty-wrap-a-{unrelated_project_b_terminal_runs}"),
    );
    let (project_b, root_b, runs_dir_b) = create_second_project(
        &fixture,
        &format!("dirty-wrap-proj-b-{unrelated_project_b_terminal_runs}"),
    );
    let owner_b = create_test_project_session(&fixture.state, Agent::Codex, &project_b, &root_b);

    // Seed 1 vs 5 unrelated registered terminal artifact runs in Project B.
    // A cache rebuild across the dirty-key log boundary visits every one of them.
    for idx in 0..unrelated_project_b_terminal_runs {
        let b_id = format!("test-{}", Uuid::new_v4());
        let b_key = format!("dirty-wrap-b-{unrelated_project_b_terminal_runs}-{idx}");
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

    // Seed one registered running run in Project A that receives >64 separate
    // registration updates interleaved with run-only compaction passes.
    let notice_run_id = format!("test-{}", Uuid::new_v4());
    let mut req = full_request(
        &fs::canonicalize(&fixture.root).unwrap(),
        &test_run_timestamp(),
    );
    req["runId"] = json!(notice_run_id);
    req["owner"] = json!(owner_a);
    let dir = write_run(
        &fixture.runs_dir(),
        &notice_run_id,
        req,
        Some(running_results(&notice_run_id, "stage-1")),
    );
    fixture
        .state
        .register_test_run(&owner_a, registration_request(&notice_run_id, &dir))
        .unwrap();

    let t0 = std::time::Instant::now();
    fixture
        .state
        .refresh_test_runs_from_with_clock("initial", &|| t0);
    fixture.state.step_test_run_compaction();

    // Cross the 64-entry registration dirty-key log boundary across 65 separate
    // run-only compaction passes without queueing any project-wide pass.
    for step in 0..65usize {
        {
            let mut inner = fixture.state.inner.lock().unwrap();
            assert!(
                inner.test_runs.compaction_examined_revision.is_some(),
                "interleaved run-only updates must keep compaction_examined_revision set"
            );
            inner
                .test_run_registrations
                .update(&notice_run_id, |reg| {
                    reg.registered_at =
                        format!("2026-12-15T00:{:02}:{:02}.000Z", step / 60, step % 60);
                })
                .expect("registered run present");
            mark_compaction_run_locked(&mut inner, &notice_run_id);
        }
        fixture.state.step_test_run_compaction();
    }

    // Now simulate a project-wide observation fence settlement for Project A:
    // the cache cursor must still be current and must not rebuild across
    // unrelated Project B terminal artifact runs.
    TEST_RUN_COMPACTION_INTERSECTION_VISITS.with(|c| c.set(0));
    {
        let mut inner = fixture.state.inner.lock().unwrap();
        inner
            .test_runs
            .pending_compaction_projects
            .insert(Some(fixture.project_id.clone()));
    }
    fixture.state.step_test_run_compaction();
    TEST_RUN_COMPACTION_INTERSECTION_VISITS.with(|c| c.get())
}

#[test]
fn run_only_compaction_passes_keep_intersection_cache_current_across_dirty_log_boundary() {
    let one = measure_project_wide_intersection_visits_after_run_only_dirty_log_wrap(1);
    let five = measure_project_wide_intersection_visits_after_run_only_dirty_log_wrap(5);
    assert_eq!(
        one, five,
        "a project-wide pass after >64 interleaved run-only registration updates must not rebuild across unrelated Project B terminal artifact runs (1 vs 5)"
    );
    assert_eq!(
        one, 0,
        "with the cache cursor kept current across run-only passes, the project-wide pass must perform 0 intersection rebuild visits"
    );
}

fn measure_run_only_intersection_visits_after_burst_dirty_log_overflow(
    unrelated_project_b_terminal_runs: usize,
) -> usize {
    let fixture = RunFixture::new(&format!(
        "delta-compaction-burst-overflow-{unrelated_project_b_terminal_runs}"
    ));
    let owner_a = running_owner(
        &fixture,
        &format!("owner-burst-a-{unrelated_project_b_terminal_runs}"),
    );
    let (project_b, root_b, runs_dir_b) = create_second_project(
        &fixture,
        &format!("burst-proj-b-{unrelated_project_b_terminal_runs}"),
    );
    let owner_b = create_test_project_session(&fixture.state, Agent::Codex, &project_b, &root_b);

    // Seed 1 vs 5 unrelated registered terminal artifact runs in Project B.
    for idx in 0..unrelated_project_b_terminal_runs {
        let b_id = format!("test-{}", Uuid::new_v4());
        let b_key = format!("burst-b-{unrelated_project_b_terminal_runs}-{idx}");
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

    let notice_run_id = format!("test-{}", Uuid::new_v4());
    let mut req = full_request(
        &fs::canonicalize(&fixture.root).unwrap(),
        &test_run_timestamp(),
    );
    req["runId"] = json!(notice_run_id);
    req["owner"] = json!(owner_a);
    let dir = write_run(
        &fixture.runs_dir(),
        &notice_run_id,
        req,
        Some(running_results(&notice_run_id, "stage-1")),
    );
    fixture
        .state
        .register_test_run(&owner_a, registration_request(&notice_run_id, &dir))
        .unwrap();

    let t0 = std::time::Instant::now();
    fixture
        .state
        .refresh_test_runs_from_with_clock("initial", &|| t0);
    fixture.state.step_test_run_compaction();

    // Perform 65 registration writes in a single burst BEFORE any compaction
    // pass runs, overflowing the 64-entry dirty-key log.
    {
        let mut inner = fixture.state.inner.lock().unwrap();
        assert!(
            inner.test_runs.compaction_examined_revision.is_some(),
            "baseline compaction pass must set compaction_examined_revision"
        );
        for step in 0..65usize {
            inner
                .test_run_registrations
                .update(&notice_run_id, |reg| {
                    reg.registered_at =
                        format!("2026-12-15T01:{:02}:{:02}.000Z", step / 60, step % 60);
                })
                .expect("registered run present");
        }
        mark_compaction_run_locked(&mut inner, &notice_run_id);
    }

    TEST_RUN_COMPACTION_INTERSECTION_VISITS.with(|c| c.set(0));
    fixture.state.step_test_run_compaction();
    TEST_RUN_COMPACTION_INTERSECTION_VISITS.with(|c| c.get())
}

#[test]
fn run_only_compaction_skips_intersection_rebuild_after_burst_dirty_log_overflow() {
    let one = measure_run_only_intersection_visits_after_burst_dirty_log_overflow(1);
    let five = measure_run_only_intersection_visits_after_burst_dirty_log_overflow(5);
    assert_eq!(
        one, five,
        "a run-only pass after a 65-write dirty-log overflow burst must not rebuild across unrelated Project B terminal artifact runs (1 vs 5)"
    );
    assert_eq!(
        one, 0,
        "run-only compaction must skip global intersection rebuild when incremental catch-up overflows"
    );
}

#[test]
fn compaction_persistence_bounds_retained_capacity_after_burst_drains() {
    let mut fixture = RunFixture::new("delta-compaction-fence-capacity");
    fixture.state.select_test_scripted_engram_budget_clock();
    let owner = running_owner(&fixture, "owner-fence-cap");
    fill_safe(&fixture, &owner, 1);
    let template_id = fixture
        .state
        .inner
        .lock()
        .unwrap()
        .test_run_observations
        .keys()
        .next()
        .unwrap()
        .clone();
    let template_row = {
        let inner = fixture.state.inner.lock().unwrap();
        let summary = test_run_compaction_summary(&inner, &template_id).unwrap();
        TestRunCompacted {
            compacted: true,
            request_identity: None,
            request_stamp: None,
            results_stamp: None,
            registration: None,
            observations: Vec::new(),
            artifact_unavailable: false,
            summary: test_run_minimal_summary(summary),
            reason: "capacity bound fixture".to_owned(),
            artifact_conflict: false,
        }
    };
    let (open_tx, _open_rx) = std::sync::mpsc::channel::<PersistRequest>();
    fixture.state.persist_tx = open_tx;

    let inner = fixture.state.inner.lock().unwrap();
    for idx in 0..150usize {
        let mut row = template_row.clone();
        row.summary.run_id = format!("burst-fence-{idx}");
        assert!(fixture.state.queue_test_run_compaction_fence(&inner, row));
    }
    let peak_capacity = inner.test_runs.compaction_persistence.capacity();
    assert!(
        peak_capacity >= 150,
        "burst must grow hash capacity before draining (peak={peak_capacity})"
    );
    for idx in 0..149usize {
        inner
            .test_runs
            .compaction_persistence
            .remove(&format!("burst-fence-{idx}"));
    }
    let single_live_capacity = inner.test_runs.compaction_persistence.capacity();
    assert!(
        single_live_capacity < peak_capacity && single_live_capacity <= 64,
        "draining a burst down to 1 live fence must shrink retained capacity (peak={peak_capacity}, after={single_live_capacity})"
    );
    inner
        .test_runs
        .compaction_persistence
        .remove("burst-fence-149");
    assert_eq!(
        inner.test_runs.compaction_persistence.capacity(),
        0,
        "draining all live fences must release retained hash capacity"
    );
}
