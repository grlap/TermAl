// Test-only child of src/tests/test_run_compaction.rs.
// Owns the compaction work a test-run rescan does on unchanged history, the
// eligibility changes made outside a rescan that must still be compacted by
// the next pass, and a pass's own index changes, which select again. Does not
// own compaction proofs, identity or persistence
// (the parent module), nor the idle compaction step's own gating
// (src/tests/idle_state_lock.rs).
use super::*;

/// Ends one safe native command observation in `session` under `key`.
fn finish_safe(fixture: &RunFixture, session: &str, key: &str) {
    fixture.state.note_engram_command_started(
        session,
        &EngramObservationProvenance::Ambient,
        key,
        Some("cargo test"),
        Some(&fixture.root.to_string_lossy()),
    );
    fixture.state.observe_test_command_end(
        session,
        &EngramObservationProvenance::Ambient,
        key,
        Some(EngramCommandExit::Code(0)),
    );
}

fn compacted_ids(fixture: &RunFixture) -> Vec<String> {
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

/// The compaction population the newest rescan built under its commit lock.
fn last_rescan_compaction_population(fixture: &RunFixture) -> usize {
    let (traces, _) = fixture.state.test_run_phase_traces.recent_rescans(1);
    traces[0]
        .rescan
        .as_ref()
        .expect("a rescan trace records its work")
        .compaction_population
}

#[test]
fn an_unchanged_rescan_builds_no_compaction_population() {
    let fixture = RunFixture::new("rescan-compaction-unchanged");
    let session = running_owner(&fixture, "rescan-compaction-unchanged-runtime");
    fill_safe(&fixture, &session, TEST_RUN_TERMINAL_RUNS_PER_PROJECT + 1);
    fixture.refresh(&[]);
    assert_eq!(
        compacted_ids(&fixture).len(),
        1,
        "the history over the per-project limit is compacted first"
    );
    // Nothing changes between these passes: no artifact, observation, wait,
    // registration or card.
    fixture.refresh(&[]);
    let before = compacted_ids(&fixture);
    fixture.refresh(&[]);
    assert_eq!(compacted_ids(&fixture), before);
    assert_eq!(
        last_rescan_compaction_population(&fixture),
        0,
        "an unchanged rescan must not rebuild every terminal summary to select nothing"
    );
}

#[test]
fn a_live_card_removed_with_its_session_is_compacted_by_the_same_rescan() {
    let fixture = RunFixture::new("rescan-compaction-gone-card");
    let session = running_owner(&fixture, "rescan-compaction-gone-card-runtime");
    fill_safe(&fixture, &session, TEST_RUN_TERMINAL_RUNS_PER_PROJECT);
    let carded = {
        let mut inner = fixture.state.inner.lock().unwrap();
        let carded = inner
            .test_run_observations
            .values()
            .find(|row| row.summary.owner_session_id.as_deref() == Some(session.as_str()))
            .unwrap()
            .execution_id
            .clone();
        // A card that is not terminal, in a session that no longer exists.
        inner.test_run_cards.insert(
            carded.clone(),
            TestRunCardRef {
                session_id: "session-deleted".to_owned(),
                message_id: "message-deleted".to_owned(),
                terminal: false,
                failure_detail_version: None,
            },
        );
        carded
    };
    finish_safe(&fixture, &session, "rescan-compaction-over-limit");
    assert!(
        compacted_ids(&fixture).is_empty(),
        "a run with a live card is not eligible, so the history stays within the limit"
    );
    // The index is unchanged; only the card's session is gone.
    fixture.refresh(&[]);
    assert!(
        !fixture
            .state
            .inner
            .lock()
            .unwrap()
            .test_run_cards
            .contains_key(&carded),
        "the rescan drops the card whose session is gone"
    );
    assert_eq!(
        compacted_ids(&fixture).len(),
        1,
        "the dropped card makes the history exceed the limit by one in that pass"
    );
}

#[test]
fn a_stale_observation_fence_removed_by_the_step_is_compacted_by_the_next_rescan() {
    let fixture = RunFixture::new("rescan-compaction-stale-fence");
    let session = running_owner(&fixture, "rescan-compaction-stale-fence-runtime");
    fill_safe(&fixture, &session, TEST_RUN_TERMINAL_RUNS_PER_PROJECT);
    {
        let inner = fixture.state.inner.lock().unwrap();
        let current = inner
            .test_run_observations
            .values()
            .find(|row| row.summary.owner_session_id.as_deref() == Some(session.as_str()))
            .unwrap()
            .clone();
        // An older queued image of the row: the row has since been saved
        // synchronously, so this fence no longer matches it.
        let mut stale = current.clone();
        stale.summary.exit_code = Some(99);
        let (fence, waiter) = PersistFence::new(
            PersistFenceTarget::TestRunObservation(Box::new(stale.clone())),
            std::time::Instant::now() + Duration::from_secs(5),
        );
        // A dropped fence resolves, as when its writer is gone.
        drop(fence);
        inner
            .test_runs
            .observation_persistence
            .0
            .lock()
            .unwrap()
            .insert(current.execution_id.clone(), (stale, waiter));
    }
    finish_safe(&fixture, &session, "rescan-compaction-over-limit");
    fixture.refresh(&[]);
    assert!(
        compacted_ids(&fixture).is_empty(),
        "a run with a pending fence is not eligible"
    );
    fixture.state.step_test_command_observation_persistence();
    assert!(
        fixture
            .state
            .inner
            .lock()
            .unwrap()
            .test_runs
            .observation_persistence
            .0
            .lock()
            .unwrap()
            .is_empty(),
        "the step removes the resolved stale fence"
    );
    // Nothing in the index changes on this pass.
    fixture.refresh(&[]);
    assert_eq!(
        compacted_ids(&fixture).len(),
        1,
        "the removed fence makes the history exceed the limit by one"
    );
}

#[test]
fn a_wait_released_by_a_stopped_session_is_compacted_by_the_next_rescan() {
    let fixture = RunFixture::new("rescan-compaction-stopped-wait");
    let session = running_owner(&fixture, "rescan-compaction-stopped-wait-runtime");
    fill_safe(&fixture, &session, TEST_RUN_TERMINAL_RUNS_PER_PROJECT);
    {
        let mut inner = fixture.state.inner.lock().unwrap();
        let waited = inner
            .test_run_observations
            .values()
            .find(|row| row.summary.owner_session_id.as_deref() == Some(session.as_str()))
            .unwrap()
            .execution_id
            .clone();
        let mut wait = test_run_wait_record("rescan-compaction-wait", "session-waiting");
        wait.run_ids = vec![waited];
        inner.test_run_waits = vec![wait].into();
    }
    finish_safe(&fixture, &session, "rescan-compaction-over-limit");
    fixture.refresh(&[]);
    fixture.refresh(&[]);
    assert!(
        compacted_ids(&fixture).is_empty(),
        "a waited run is not eligible, so the history stays within the limit"
    );
    let stopped = {
        let mut inner = fixture.state.inner.lock().unwrap();
        consume_test_run_waits_for_stopped_session_locked(&mut inner, "session-waiting")
    };
    assert_eq!(stopped.len(), 1);
    fixture.refresh(&[]);
    assert_eq!(
        compacted_ids(&fixture).len(),
        1,
        "the released wait makes the history exceed the limit by one"
    );
}

#[test]
fn a_wait_settled_by_the_wait_refresh_is_compacted_by_the_next_rescan() {
    let fixture = RunFixture::new("rescan-compaction-settled-wait");
    let session = running_owner(&fixture, "rescan-compaction-settled-wait-runtime");
    fill_safe(&fixture, &session, TEST_RUN_TERMINAL_RUNS_PER_PROJECT);
    {
        let mut inner = fixture.state.inner.lock().unwrap();
        let waited = inner
            .test_run_observations
            .values()
            .find(|row| row.summary.owner_session_id.as_deref() == Some(session.as_str()))
            .unwrap()
            .execution_id
            .clone();
        // The waiting session does not exist, so the refresh consumes it.
        let mut wait = test_run_wait_record("rescan-compaction-wait", "session-removed");
        wait.run_ids = vec![waited];
        inner.test_run_waits = vec![wait].into();
    }
    finish_safe(&fixture, &session, "rescan-compaction-over-limit");
    fixture.refresh(&[]);
    fixture.refresh(&[]);
    assert!(compacted_ids(&fixture).is_empty());
    let _refresh = fixture.state.refresh_test_run_waits();
    assert!(
        fixture
            .state
            .inner
            .lock()
            .unwrap()
            .test_run_waits
            .is_empty(),
        "the wait refresh settles the removed session's wait"
    );
    fixture.refresh(&[]);
    assert_eq!(compacted_ids(&fixture).len(), 1);
}

#[test]
fn a_rescan_that_changes_the_index_selects_again() {
    let fixture = RunFixture::new("rescan-compaction-index-change");
    let session = running_owner(&fixture, "rescan-compaction-index-change-runtime");
    fill_safe(&fixture, &session, 3);
    let directory = write_run(
        &fixture.runs_dir(),
        "test-arriving",
        full_request(&fixture.root, &test_run_timestamp()),
        None,
    );
    fixture.refresh(&[]);
    fixture.refresh(&[]);
    assert_eq!(
        last_rescan_compaction_population(&fixture),
        0,
        "a run still waiting for its results changes nothing"
    );
    let mut results = passed_results();
    results["runId"] = json!("test-arriving");
    fs::write(directory.join("results.json"), results.to_string()).unwrap();
    fixture.refresh(&[]);
    assert!(
        fixture
            .summaries()
            .iter()
            .any(|run| run.run_id == "test-arriving"),
        "the arrived results index the run"
    );
    assert!(
        last_rescan_compaction_population(&fixture) > 3,
        "a pass that changed the index selects over the whole history"
    );
}

#[test]
fn a_cleared_registration_failure_is_compacted_by_the_next_rescan() {
    let fixture = RunFixture::new("rescan-compaction-registration");
    let session = running_owner(&fixture, "rescan-compaction-registration-runtime");
    let (run_id, _, directory) = registered_alias(&fixture, &session, "rescan-registered");
    // An earlier failed registration attempt of the same run.
    fixture
        .state
        .inner
        .lock()
        .unwrap()
        .test_runs
        .registration_failures
        .insert(run_id.clone());
    fill_safe(&fixture, &session, TEST_RUN_TERMINAL_RUNS_PER_PROJECT);
    fixture.refresh(&[]);
    fixture.refresh(&[]);
    assert!(
        compacted_ids(&fixture).is_empty(),
        "a run with a failed registration is not eligible"
    );
    fixture
        .state
        .register_test_run(&session, registration_request(&run_id, &directory))
        .unwrap();
    assert!(
        !fixture
            .state
            .inner
            .lock()
            .unwrap()
            .test_runs
            .registration_failures
            .contains(&run_id),
        "the successful registration clears the failure"
    );
    fixture.refresh(&[]);
    assert_eq!(
        compacted_ids(&fixture).len(),
        1,
        "the registered run makes the history exceed the limit by one"
    );
}

#[test]
fn active_and_idle_rescans_bound_worktree_enumeration_and_compacted_stats() {
    struct ScanWindowOverrides;
    impl Drop for ScanWindowOverrides {
        fn drop(&mut self) {
            TEST_RUN_DIR_SETTLE_WINDOW_OVERRIDE.with(|slot| slot.set(None));
            TEST_RUN_HOT_REVIEW_DIR_WINDOW_OVERRIDE.with(|slot| slot.set(None));
        }
    }

    let fixture = RunFixture::new("rescan-bounded-worktrees-compacted");
    let git_worktrees = fixture.root.join(".git").join("worktrees");
    fs::create_dir_all(&git_worktrees).unwrap();

    // 30 linked worktrees with no review-runs directory at all.
    for ordinal in 0..30 {
        fs::create_dir_all(git_worktrees.join(format!("wt-empty-{ordinal:02}"))).unwrap();
    }

    // 30 linked worktrees each holding an already-compacted historical run.
    let mut compacted_run_dirs = Vec::new();
    for ordinal in 0..30 {
        let review_dir = git_worktrees
            .join(format!("wt-compacted-{ordinal:02}"))
            .join("review-runs");
        fs::create_dir_all(&review_dir).unwrap();
        let run_id = format!("test-compacted-hist-{ordinal:02}");
        let mut results = passed_results();
        results["runId"] = json!(run_id);
        let run_dir = write_run(
            &review_dir,
            &run_id,
            full_request(&fixture.root, "2026-10-25T00:00:00Z"),
            Some(results),
        );
        let disk = TestRunDisk::read(&run_dir, None).unwrap();
        let mut inner = fixture.state.inner.lock().unwrap();
        let scanned = TestRunScanned {
            disk: Arc::new(disk),
            state: TestRunState::Passed,
            unknown_reason: None,
            project_id: Some(fixture.project_id.clone()),
        };
        let summary = test_run_minimal_summary(test_run_summary(&inner, &scanned));
        inner.test_run_compacted.insert(
            run_id.clone(),
            TestRunCompacted {
                compacted: true,
                request_identity: scanned.disk.request_identity.clone(),
                summary,
                registration: None,
                observations: Vec::new(),
                request_stamp: scanned.disk.request_stamp,
                results_stamp: scanned.disk.results_stamp,
                reason: "Compacted historical fixture.".to_owned(),
                artifact_conflict: false,
                artifact_unavailable: false,
            },
        );
        inner.test_runs.compactions_durable.insert(run_id.clone());
        compacted_run_dirs.push((run_id, run_dir));
    }

    // 1 active running test in its own linked worktree.
    let active_review_dir = git_worktrees.join("wt-active").join("review-runs");
    fs::create_dir_all(&active_review_dir).unwrap();
    let live_run_id = "test-live-running";
    let mut live_results = json!({
        "runId": live_run_id,
        "status": "running",
        "currentStage": "tests",
        "pid": std::process::id(),
        "stages": []
    });
    live_results["updatedAt"] = json!(test_run_timestamp());
    let live_run_dir = write_run(
        &active_review_dir,
        live_run_id,
        full_request(&fixture.root, &test_run_timestamp()),
        Some(live_results),
    );

    // Cold initial scan with settled timestamps populates the directory cache
    // and audits compacted runs.
    let _overrides = ScanWindowOverrides;
    TEST_RUN_DIR_SETTLE_WINDOW_OVERRIDE.with(|slot| slot.set(Some(Duration::ZERO)));
    TEST_RUN_HOT_REVIEW_DIR_WINDOW_OVERRIDE.with(|slot| slot.set(Some(Duration::ZERO)));

    assert!(
        fixture.state.refresh_test_runs_from("initial"),
        "the live run should keep the scanner active"
    );

    let reset_counters = || {
        TEST_RUN_DIR_ENUMERATIONS.with(|c| c.set(0));
        TEST_RUN_DIR_STATS.with(|c| c.set(0));
        TEST_RUN_FILE_STATS.with(|c| c.set(0));
    };
    let read_counters = || {
        (
            TEST_RUN_DIR_ENUMERATIONS.with(|c| c.get()),
            TEST_RUN_DIR_STATS.with(|c| c.get()),
            TEST_RUN_FILE_STATS.with(|c| c.get()),
        )
    };

    // Steady-state fast `active` tick must not enumerate or stat the 60
    // quiescent worktrees or the 30 compacted runs.
    reset_counters();
    assert!(fixture.state.refresh_test_runs_from("active"));
    let (dir_reads, dir_stats, file_stats) = read_counters();
    assert_eq!(
        dir_reads, 0,
        "fast active tick should reuse settled directory listings"
    );
    assert!(
        dir_stats <= 6,
        "fast active tick should only stat worktrees + hot review dirs, got {dir_stats}"
    );
    assert!(
        file_stats <= 4,
        "fast active tick should only stat the active run, got {file_stats}"
    );

    // Transitioning the active run to passed is observed immediately on the
    // next fast `active` tick.
    let mut passed = passed_results();
    passed["runId"] = json!(live_run_id);
    fs::write(live_run_dir.join("results.json"), passed.to_string()).unwrap();
    reset_counters();
    assert!(!fixture.state.refresh_test_runs_from("active"));
    assert_eq!(fixture.summary(live_run_id).state, TestRunState::Passed);
    let (dir_reads, dir_stats, file_stats) = read_counters();
    assert_eq!(dir_reads, 0);
    assert!(dir_stats <= 6, "got {dir_stats}");
    assert!(file_stats <= 4, "got {file_stats}");

    // Steady-state `idle-backstop` within the compacted-audit interval reuses
    // settled directory listings and skips re-statting all 30 compacted runs.
    reset_counters();
    assert!(!fixture.state.refresh_test_runs_from("idle-backstop"));
    let (dir_reads, _dir_stats, file_stats) = read_counters();
    assert_eq!(
        dir_reads, 0,
        "idle-backstop must not re-read settled review-runs directories"
    );
    assert!(
        file_stats <= 4,
        "idle-backstop within audit interval must not stat compacted runs, got {file_stats}"
    );

    // Deleting a compacted run directory is caught immediately on a
    // directory-change scan without waiting for the periodic compacted audit.
    TEST_RUN_DIR_SETTLE_WINDOW_OVERRIDE.with(|slot| slot.set(None));
    let (deleted_id, deleted_dir) = &compacted_run_dirs[0];
    fs::remove_dir_all(deleted_dir).unwrap();
    fixture.state.refresh_test_runs_from("directory-change");
    assert!(
        fixture.state.inner.lock().unwrap().test_run_compacted[deleted_id].artifact_unavailable,
        "deleted compacted run directory must surface artifact_unavailable immediately"
    );

    // Tampering with a compacted run's results in place is caught on a full
    // audit (`wait-forced`), and full audit stats each compacted run once (not twice).
    let (tampered_id, tampered_dir) = &compacted_run_dirs[1];
    let mut tampered = passed_results();
    tampered["runId"] = json!(tampered_id);
    tampered["error"] = json!("tampered");
    fs::write(tampered_dir.join("results.json"), tampered.to_string()).unwrap();
    reset_counters();
    fixture.state.refresh_test_runs_from("wait-forced");
    let (_dir_reads, _dir_stats, file_stats) = read_counters();
    assert!(
        fixture.state.inner.lock().unwrap().test_run_compacted[tampered_id].artifact_conflict,
        "in-place tamper of compacted run must surface artifact_conflict on full audit"
    );
    assert!(
        file_stats <= 70,
        "full audit must stat each compacted run once (not double-stat), got {file_stats}"
    );
}

#[test]
fn dir_cache_re_enumerates_unsettled_listing_retries_read_errors_and_prunes_tracked_dirs() {
    struct TestHooksGuard;
    impl Drop for TestHooksGuard {
        fn drop(&mut self) {
            TEST_RUN_DIR_SETTLE_WINDOW_OVERRIDE.with(|slot| slot.set(None));
            TEST_RUN_HOT_REVIEW_DIR_WINDOW_OVERRIDE.with(|slot| slot.set(None));
            TEST_RUN_READ_DIR_FAILURE_PATH.with(|slot| *slot.borrow_mut() = None);
        }
    }
    let _guard = TestHooksGuard;

    // 1. Coarse-timestamp / unsettled enumeration safety: a listing taken
    // before settlement must be re-enumerated once settled, even if the dir
    // stamp is unchanged across a same-bucket membership change.
    let root = TestTempRoot::create("dir-cache-settle-and-errors");
    let common = root.join(".git");
    let review_dir = common.join("review-runs");
    fs::create_dir_all(review_dir.join("test-first")).unwrap();
    let mut cache = TestRunDirCache::default();
    let stamp = test_run_dir_stamp(&review_dir);
    let now = std::time::SystemTime::now();

    // First scan while directory is freshly modified (< 2s settle window).
    TEST_RUN_DIR_SETTLE_WINDOW_OVERRIDE.with(|slot| slot.set(Some(Duration::from_secs(60))));
    let first = test_runs_directories_cached(&common, &mut cache, now, None, false);
    assert_eq!(first.runs.len(), 1);
    assert!(
        !cache.review_dirs[&review_dir].settled_when_enumerated,
        "unsettled enumeration must not be marked settled"
    );

    // Add a second run while simulating an unchanged coarse directory stamp in cache.
    fs::create_dir_all(review_dir.join("test-second")).unwrap();
    let new_stamp = test_run_dir_stamp(&review_dir);
    cache.review_dirs.get_mut(&review_dir).unwrap().stamp = new_stamp;
    assert_eq!(cache.review_dirs[&review_dir].entries.len(), 1);

    // Advance past settlement: because the cached listing was taken before
    // settlement, it must NOT be reused — it re-enumerates and finds test-second.
    TEST_RUN_DIR_SETTLE_WINDOW_OVERRIDE.with(|slot| slot.set(Some(Duration::ZERO)));
    TEST_RUN_DIR_ENUMERATIONS.with(|c| c.set(0));
    let settled_now = std::time::SystemTime::now() + Duration::from_secs(5);
    let second = test_runs_directories_cached(&common, &mut cache, settled_now, None, false);
    assert_eq!(second.runs.len(), 2, "must discover same-bucket addition");
    assert!(
        cache.review_dirs[&review_dir].settled_when_enumerated,
        "enumeration taken after settlement is now reusable"
    );
    assert!(TEST_RUN_DIR_ENUMERATIONS.with(|c| c.get()) >= 1);

    // Next scan with unchanged stamp reuses the settled listing with 0 read_dirs.
    TEST_RUN_DIR_ENUMERATIONS.with(|c| c.set(0));
    let third = test_runs_directories_cached(&common, &mut cache, settled_now, None, false);
    assert_eq!(third.runs.len(), 2);
    assert_eq!(TEST_RUN_DIR_ENUMERATIONS.with(|c| c.get()), 0);
    let _ = stamp;

    // 1b. Timestamp-preserving directory membership change: a settled cached
    // entry with an equal stamp is reused on fast ticks, but bypassed when
    // `bypass_dir_cache` is true (used by wait-forced and periodic backstop).
    fs::create_dir_all(review_dir.join("test-third-same-mtime")).unwrap();
    let preserved_stamp = test_run_dir_stamp(&review_dir);
    cache.review_dirs.get_mut(&review_dir).unwrap().stamp = preserved_stamp;
    TEST_RUN_DIR_ENUMERATIONS.with(|c| c.set(0));
    let cached_only = test_runs_directories_cached(&common, &mut cache, settled_now, None, false);
    assert_eq!(cached_only.runs.len(), 2);
    assert_eq!(TEST_RUN_DIR_ENUMERATIONS.with(|c| c.get()), 0);
    let forced_enum = test_runs_directories_cached(&common, &mut cache, settled_now, None, true);
    assert_eq!(
        forced_enum.runs.len(),
        3,
        "forced/backstop bypass must discover runs added with preserved mtime"
    );
    assert!(TEST_RUN_DIR_ENUMERATIONS.with(|c| c.get()) >= 1);
    fs::remove_dir_all(review_dir.join("test-third-same-mtime")).unwrap();

    // 2. Transient read_dir failure must never be cached as authoritative or empty.
    let mut err_cache = TestRunDirCache::default();
    TEST_RUN_READ_DIR_FAILURE_PATH.with(|slot| *slot.borrow_mut() = Some(review_dir.clone()));
    let failed = test_runs_directories_cached(&common, &mut err_cache, settled_now, None, false);
    assert!(failed.runs.is_empty());
    assert!(
        !err_cache.review_dirs.contains_key(&review_dir),
        "failed read_dir must not be cached as an authoritative empty listing"
    );
    TEST_RUN_READ_DIR_FAILURE_PATH.with(|slot| *slot.borrow_mut() = None);
    let recovered = test_runs_directories_cached(&common, &mut err_cache, settled_now, None, false);
    assert_eq!(
        recovered.runs.len(),
        2,
        "next scan after transient read_dir failure must retry and discover runs"
    );

    // 3. Mixed two-repository partial active scan: replacing a full-scanned
    // repo's tracked dirs drops removed worktrees and resolved pending runs
    // while preserving skipped quiescent worktrees in the other repo.
    let fixture_a = RunFixture::new("tracked-mixed-a");
    let repo_b = TestTempRoot::create("tracked-mixed-b");
    run_git_test_command_output(repo_b.path(), &["init"]);
    {
        let mut inner = fixture_a.state.inner.lock().unwrap();
        inner.create_project(
            Some("Repo B".to_owned()),
            repo_b.path().to_string_lossy().into_owned(),
            LOCAL_REMOTE_ID.to_owned(),
        );
    }
    let wt_a_gone = fixture_a.root.join(".git/worktrees/wt-gone");
    fs::create_dir_all(wt_a_gone.join("review-runs")).unwrap();
    let wt_b_keep = repo_b.join(".git/worktrees/wt-keep");
    fs::create_dir_all(wt_b_keep.join("review-runs")).unwrap();
    let wt_b_live = repo_b.join(".git/worktrees/wt-live/review-runs");
    fs::create_dir_all(&wt_b_live).unwrap();
    let live_id = "test-mixed-live";
    let mut live_results = json!({
        "runId": live_id,
        "status": "running",
        "currentStage": "tests",
        "pid": std::process::id(),
        "stages": []
    });
    live_results["updatedAt"] = json!(test_run_timestamp());
    write_run(
        &wt_b_live,
        live_id,
        full_request(repo_b.path(), &test_run_timestamp()),
        Some(live_results),
    );
    // Pending run dir with no request.json yet.
    let pending_dir = wt_b_live.join("test-pending-dir");
    fs::create_dir_all(&pending_dir).unwrap();

    TEST_RUN_DIR_SETTLE_WINDOW_OVERRIDE.with(|slot| slot.set(Some(Duration::ZERO)));
    TEST_RUN_HOT_REVIEW_DIR_WINDOW_OVERRIDE.with(|slot| slot.set(Some(Duration::ZERO)));
    assert!(fixture_a.state.refresh_test_runs_from("initial"));
    {
        let inner = fixture_a.state.inner.lock().unwrap();
        assert!(
            inner
                .test_runs
                .tracked_dirs
                .iter()
                .any(|(d, _)| d == &pending_dir),
            "pending run dir is tracked initially"
        );
    }

    // Remove Repo A's worktree (forces Repo A to full-scan) and finish the
    // pending dir in Repo B while Repo B stays partially scanned on active tick.
    fs::remove_dir_all(&wt_a_gone).unwrap();
    let mut resolved_results = passed_results();
    resolved_results["runId"] = json!("test-pending-dir");
    write_run(
        &wt_b_live,
        "test-pending-dir",
        full_request(repo_b.path(), &test_run_timestamp()),
        Some(resolved_results),
    );
    assert!(fixture_a.state.refresh_test_runs_from("active"));

    let tracked = fixture_a
        .state
        .inner
        .lock()
        .unwrap()
        .test_runs
        .tracked_dirs
        .clone();
    assert!(
        !tracked
            .iter()
            .any(|(d, _)| d == &wt_a_gone.join("review-runs")),
        "removed worktree from full-scanned repo A must be pruned from tracked_dirs"
    );
    assert!(
        !tracked.iter().any(|(d, _)| d == &pending_dir),
        "resolved pending run dir must be pruned from tracked_dirs"
    );
    assert!(
        tracked
            .iter()
            .any(|(d, _)| d == &wt_b_keep.join("review-runs")),
        "skipped quiescent worktree in repo B must remain tracked"
    );

    // 4. A failed `.git/worktrees` enumeration during a forced/direct scan
    // must NOT enable fast terminal reuse and hide a removed `results.json`.
    let main_run_id = "test-main-pass";
    let mut main_pass = passed_results();
    main_pass["runId"] = json!(main_run_id);
    let main_run_dir = write_run(
        &fixture_a.runs_dir(),
        main_run_id,
        full_request(&fixture_a.root, &test_run_timestamp()),
        Some(main_pass),
    );
    fixture_a.state.refresh_test_runs_from("direct");
    assert_eq!(fixture_a.summary(main_run_id).state, TestRunState::Passed);
    fs::remove_file(main_run_dir.join("results.json")).unwrap();
    let repo_a_worktrees =
        normalize_user_facing_path(&fs::canonicalize(fixture_a.root.join(".git")).unwrap())
            .join("worktrees");
    // Mark the cached worktrees listing unsettled so the forced scan must
    // re-enumerate `.git/worktrees` and hit the injected read_dir failure.
    fixture_a
        .state
        .inner
        .lock()
        .unwrap()
        .test_runs
        .dir_cache
        .worktrees
        .get_mut(&repo_a_worktrees)
        .expect("repo A worktrees entry cached")
        .settled_when_enumerated = false;
    TEST_RUN_DIR_SETTLE_WINDOW_OVERRIDE.with(|slot| slot.set(Some(Duration::from_secs(60))));
    TEST_RUN_READ_DIR_FAILURE_PATH.with(|slot| *slot.borrow_mut() = Some(repo_a_worktrees.clone()));
    TEST_RUN_DIR_ENUMERATIONS.with(|c| c.set(0));
    // First forced scan hits the worktrees read_dir failure yet still stats
    // results.json (entering 1-rescan grace), and the second expires grace to
    // Unknown — never fast-reusing Passed.
    fixture_a.state.refresh_test_runs_from("wait-forced");
    assert!(
        TEST_RUN_DIR_ENUMERATIONS.with(|c| c.get()) >= 1,
        "forced scan must actually attempt worktrees read_dir and hit the failure hook"
    );
    assert_eq!(
        fixture_a
            .state
            .inner
            .lock()
            .unwrap()
            .test_runs
            .find(main_run_id)
            .unwrap()
            .disk
            .read_failures,
        1,
        "forced scan must stat results.json and enter grace even when worktrees read_dir fails"
    );
    fixture_a.state.refresh_test_runs_from("wait-forced");
    TEST_RUN_READ_DIR_FAILURE_PATH.with(|slot| *slot.borrow_mut() = None);
    assert_eq!(
        fixture_a.summary(main_run_id).state,
        TestRunState::Unknown,
        "second forced scan under worktrees read_dir failure must expire grace and report Unknown"
    );

    // 5. Nested submodule common dir under superproject `.git/modules/sub`:
    // when the superproject runs a full sweep while the submodule stays
    // partially scanned on an active tick, the submodule's skipped worktree
    // must remain tracked.
    let sub_root = fixture_a.root.join("submod");
    let sub_common = fixture_a.root.join(".git/modules/sub");
    fs::create_dir_all(&sub_root).unwrap();
    fs::create_dir_all(sub_common.join("worktrees/wt-sub-keep/review-runs")).unwrap();
    let sub_live_review = sub_common.join("worktrees/wt-sub-live/review-runs");
    fs::create_dir_all(&sub_live_review).unwrap();
    fs::write(sub_root.join(".git"), "gitdir: ../.git/modules/sub\n").unwrap();
    let sub_live_id = "test-sub-live";
    let mut sub_live_results = json!({
        "runId": sub_live_id,
        "status": "running",
        "currentStage": "tests",
        "pid": std::process::id(),
        "stages": []
    });
    sub_live_results["updatedAt"] = json!(test_run_timestamp());
    write_run(
        &sub_live_review,
        sub_live_id,
        full_request(&sub_root, &test_run_timestamp()),
        Some(sub_live_results),
    );
    {
        let mut inner = fixture_a.state.inner.lock().unwrap();
        inner.create_project(
            Some("Submodule".to_owned()),
            sub_root.to_string_lossy().into_owned(),
            LOCAL_REMOTE_ID.to_owned(),
        );
    }
    let wt_a_trigger = fixture_a.root.join(".git/worktrees/wt-trigger");
    fs::create_dir_all(wt_a_trigger.join("review-runs")).unwrap();
    TEST_RUN_DIR_SETTLE_WINDOW_OVERRIDE.with(|slot| slot.set(Some(Duration::ZERO)));
    TEST_RUN_HOT_REVIEW_DIR_WINDOW_OVERRIDE.with(|slot| slot.set(Some(Duration::ZERO)));
    assert!(fixture_a.state.refresh_test_runs_from("initial"));

    // Mutate superproject worktrees to force a superproject full sweep while
    // the nested submodule remains partially scanned on an active tick.
    fs::remove_dir_all(&wt_a_trigger).unwrap();
    assert!(fixture_a.state.refresh_test_runs_from("active"));
    let tracked_after = fixture_a
        .state
        .inner
        .lock()
        .unwrap()
        .test_runs
        .tracked_dirs
        .clone();
    let sub_keep_review = normalize_user_facing_path(
        &fs::canonicalize(sub_common.join("worktrees/wt-sub-keep/review-runs")).unwrap(),
    );
    assert!(
        tracked_after.iter().any(|(d, _)| d == &sub_keep_review),
        "superproject full sweep must not prune nested submodule's skipped worktree"
    );

    // 6. Due periodic compacted audit during an active run with a recent full
    // directory scan must still bypass the directory cache and sweep cold
    // worktrees so mtime-preserving additions are discovered.
    let cold_dir = repo_b.join(".git/worktrees/wt-keep/review-runs");
    let cold_canonical = normalize_user_facing_path(&fs::canonicalize(&cold_dir).unwrap());
    let cold_new_id = "test-cold-audit-preserved-mtime";
    let mut cold_pass = passed_results();
    cold_pass["runId"] = json!(cold_new_id);
    write_run(
        &cold_dir,
        cold_new_id,
        full_request(repo_b.path(), &test_run_timestamp()),
        Some(cold_pass),
    );
    let preserved_cold_stamp = test_run_dir_stamp(&cold_canonical);
    {
        let mut inner = fixture_a.state.inner.lock().unwrap();
        let cached = inner
            .test_runs
            .dir_cache
            .review_dirs
            .get_mut(&cold_canonical)
            .expect("cold worktree review-runs cached");
        cached.stamp = preserved_cold_stamp;
        cached.settled_when_enumerated = true;
        // Full dir scan just happened, while the 60s compacted audit is overdue.
        let now = std::time::Instant::now();
        inner.test_runs.last_full_dir_scan = Some(now);
        inner.test_runs.last_compacted_audit =
            Some(now - TEST_RUN_COMPACTED_AUDIT_INTERVAL - Duration::from_secs(1));
    }
    assert!(fixture_a.state.refresh_test_runs_from("active"));
    assert!(
        fixture_a
            .summaries()
            .iter()
            .any(|run| run.run_id == cold_new_id),
        "due periodic audit on active tick must bypass cache and sweep cold worktrees"
    );
}
