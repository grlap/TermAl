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
            std::time::Instant::now() + crate::TEST_PHASE_DEADLOCK_GUARD,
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
            TEST_HISTORY_SCAN_READY.with(|slot| *slot.borrow_mut() = None);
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

    let no_uninstalled = HashSet::new();

    // First scan while directory is freshly modified (< 2s settle window).
    TEST_RUN_DIR_SETTLE_WINDOW_OVERRIDE.with(|slot| slot.set(Some(Duration::from_secs(60))));
    let first = test_runs_directories_cached(
        &common,
        &mut cache,
        now,
        None,
        true,
        false,
        None,
        false,
        None,
        &no_uninstalled,
    );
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
    let second = test_runs_directories_cached(
        &common,
        &mut cache,
        settled_now,
        None,
        true,
        false,
        None,
        false,
        None,
        &no_uninstalled,
    );
    assert_eq!(second.runs.len(), 2, "must discover same-bucket addition");
    assert!(
        cache.review_dirs[&review_dir].settled_when_enumerated,
        "enumeration taken after settlement is now reusable"
    );
    assert!(TEST_RUN_DIR_ENUMERATIONS.with(|c| c.get()) >= 1);

    // Next scan with unchanged stamp reuses the settled listing with 0 read_dirs.
    TEST_RUN_DIR_ENUMERATIONS.with(|c| c.set(0));
    let third = test_runs_directories_cached(
        &common,
        &mut cache,
        settled_now,
        None,
        true,
        false,
        None,
        false,
        None,
        &no_uninstalled,
    );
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
    let cached_only = test_runs_directories_cached(
        &common,
        &mut cache,
        settled_now,
        None,
        true,
        false,
        None,
        false,
        None,
        &no_uninstalled,
    );
    assert_eq!(cached_only.runs.len(), 2);
    assert_eq!(TEST_RUN_DIR_ENUMERATIONS.with(|c| c.get()), 0);
    let forced_enum = test_runs_directories_cached(
        &common,
        &mut cache,
        settled_now,
        None,
        true,
        true,
        None,
        false,
        None,
        &no_uninstalled,
    );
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
    let failed = test_runs_directories_cached(
        &common,
        &mut err_cache,
        settled_now,
        None,
        true,
        false,
        None,
        false,
        None,
        &no_uninstalled,
    );
    assert!(failed.runs.is_empty());
    assert!(
        !err_cache.review_dirs.contains_key(&review_dir),
        "failed read_dir must not be cached as an authoritative empty listing"
    );
    TEST_RUN_READ_DIR_FAILURE_PATH.with(|slot| *slot.borrow_mut() = None);
    let recovered = test_runs_directories_cached(
        &common,
        &mut err_cache,
        settled_now,
        None,
        true,
        false,
        None,
        false,
        None,
        &no_uninstalled,
    );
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
    fs::create_dir_all(fixture_a.root.join(".git/worktrees/wt-keep/review-runs")).unwrap();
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
    let scan_started = std::time::Instant::now();
    assert!(
        fixture_a
            .state
            .refresh_test_runs_from_with_clock("initial", &|| scan_started)
    );

    let repo_a_worktrees =
        normalize_user_facing_path(&fs::canonicalize(fixture_a.root.join(".git")).unwrap())
            .join("worktrees");
    let repo_b_worktrees =
        normalize_user_facing_path(&fs::canonicalize(repo_b.join(".git")).unwrap())
            .join("worktrees");
    let removed_a_review = repo_a_worktrees.join("wt-gone/review-runs");
    let cold_a_review = repo_a_worktrees.join("wt-keep/review-runs");
    let cold_b_review = repo_b_worktrees.join("wt-keep/review-runs");
    fs::remove_dir_all(&wt_a_gone).unwrap();

    assert!(test_run_dir_stamp(&repo_a_worktrees).is_some());
    let current_b_stamp = test_run_dir_stamp(&repo_b_worktrees).expect("repo B worktrees exists");
    assert!(test_run_dir_stamp(&cold_b_review).is_some());
    {
        let mut inner = fixture_a.state.inner.lock().unwrap();
        let runs = &mut inner.test_runs;
        assert!(
            runs.tracked_dirs
                .iter()
                .any(|(d, _)| d == &removed_a_review)
        );
        assert!(
            runs.tracked_dirs.iter().any(|(d, _)| d == &pending_dir),
            "pending run dir is tracked initially"
        );
        // Evict only repo A's cached worktrees entry so repo A runs a genuine
        // per-repo full scan on the active tick while repo B stays partial.
        runs.dir_cache.worktrees.remove(&repo_a_worktrees);
        runs.dir_cache.worktree_sets.remove(&repo_a_worktrees);
        runs.dir_cache
            .settled_worktree_review_dirs
            .remove(&repo_a_worktrees);
        let repo_b_listing = runs
            .dir_cache
            .worktrees
            .get_mut(&repo_b_worktrees)
            .expect("repo B worktrees cached");
        repo_b_listing.stamp = Some(current_b_stamp);
        repo_b_listing.settled_when_enumerated = true;
        // Visiting an existing cold directory replaces its missing stamp.
        for cold_review in [&cold_a_review, &cold_b_review] {
            assert!(
                runs.tracked_dirs
                    .set_stamp_for_test(|dir| dir == cold_review, None)
            );
        }
    }

    // Finish the pending run in repo B before the mixed active scan.
    let mut resolved_results = passed_results();
    resolved_results["runId"] = json!("test-pending-dir");
    write_run(
        &wt_b_live,
        "test-pending-dir",
        full_request(repo_b.path(), &test_run_timestamp()),
        Some(resolved_results),
    );
    assert!(
        fixture_a
            .state
            .refresh_test_runs_from_with_clock("active", &|| scan_started)
    );

    let tracked = fixture_a
        .state
        .inner
        .lock()
        .unwrap()
        .test_runs
        .tracked_dirs
        .clone();
    assert!(
        !tracked.iter().any(|(d, _)| d == &removed_a_review),
        "removed worktree from full-scanned repo A must be pruned from tracked_dirs"
    );
    assert!(
        !tracked.iter().any(|(d, _)| d == &pending_dir),
        "resolved pending run dir must be pruned from tracked_dirs"
    );
    assert!(
        tracked
            .iter()
            .any(|(d, stamp)| d == &cold_a_review && stamp.is_some()),
        "repo A's full scan must visit its surviving cold worktree"
    );
    assert!(
        tracked
            .iter()
            .any(|(d, stamp)| d == &cold_b_review && stamp.is_none()),
        "repo B's cold worktree must remain tracked without being visited"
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
        inner
            .test_runs
            .dir_cache
            .mark_review_dir_settled_for_test(&cold_canonical);
        // Full dir scan just happened, while the 60s compacted audit is overdue.
        let now = std::time::Instant::now();
        inner.test_runs.last_full_dir_scan = Some(now);
        inner.test_runs.last_compacted_audit =
            Some(now - TEST_RUN_COMPACTED_AUDIT_INTERVAL - Duration::from_secs(1));
    }
    // Three repositories share the per-tick `TEST_RUN_SAME_STAMP_REENUM_BUDGET`
    // (4) across `.git/worktrees`, main `review-runs`, and cold worktrees;
    // rotating overdue 60s audits with a fresh `last_full_dir_scan` must still
    // bypass the cache and discover the mtime-preserving cold addition within
    // bounded ticks (<= 3 ticks for 3 repos).
    let mut discovered_cold_new = false;
    for _ in 0..3 {
        assert!(fixture_a.state.refresh_test_runs_from("active"));
        if fixture_a
            .summaries()
            .iter()
            .any(|run| run.run_id == cold_new_id)
        {
            discovered_cold_new = true;
            break;
        }
        let mut inner = fixture_a.state.inner.lock().unwrap();
        let now = std::time::Instant::now();
        inner.test_runs.last_full_dir_scan = Some(now);
        inner.test_runs.last_compacted_audit =
            Some(now - TEST_RUN_COMPACTED_AUDIT_INTERVAL - Duration::from_secs(1));
    }
    assert!(
        discovered_cold_new,
        "due periodic audit on active ticks must bypass cache and sweep cold worktrees across repos"
    );

    // 7. Real `wait-forced` scan discovers mtime-preserving directory membership
    // changes in both cached `review-runs` AND cached `.git/worktrees` even
    // when stamps are unchanged and recent scans just ran.
    let wf_run_id = "test-wait-forced-preserved-mtime";
    let mut wf_pass = passed_results();
    wf_pass["runId"] = json!(wf_run_id);
    write_run(
        &cold_dir,
        wf_run_id,
        full_request(repo_b.path(), &test_run_timestamp()),
        Some(wf_pass),
    );
    let wf_wt_review = repo_b.join(".git/worktrees/wt-wait-forced-same-mtime/review-runs");
    fs::create_dir_all(&wf_wt_review).unwrap();
    let wf_wt_run_id = "test-wait-forced-new-wt-preserved-mtime";
    let mut wf_wt_pass = passed_results();
    wf_wt_pass["runId"] = json!(wf_wt_run_id);
    write_run(
        &wf_wt_review,
        wf_wt_run_id,
        full_request(repo_b.path(), &test_run_timestamp()),
        Some(wf_wt_pass),
    );
    let preserved_wf_review_stamp = test_run_dir_stamp(&cold_canonical);
    let repo_b_worktrees_canonical =
        normalize_user_facing_path(&fs::canonicalize(repo_b.join(".git/worktrees")).unwrap());
    let preserved_wf_worktrees_stamp = test_run_dir_stamp(&repo_b_worktrees_canonical);
    {
        let mut inner = fixture_a.state.inner.lock().unwrap();
        let cached_review = inner
            .test_runs
            .dir_cache
            .review_dirs
            .get_mut(&cold_canonical)
            .expect("cold review-runs cached before wait-forced");
        cached_review.stamp = preserved_wf_review_stamp;
        inner
            .test_runs
            .dir_cache
            .mark_review_dir_settled_for_test(&cold_canonical);
        let cached_wt = inner
            .test_runs
            .dir_cache
            .worktrees
            .get_mut(&repo_b_worktrees_canonical)
            .expect("repo B worktrees cached before wait-forced");
        cached_wt.stamp = preserved_wf_worktrees_stamp;
        cached_wt.settled_when_enumerated = true;
        let now = std::time::Instant::now();
        inner.test_runs.last_full_dir_scan = Some(now);
        inner.test_runs.last_compacted_audit = Some(now);
    }
    // Fast active tick reuses the settled cache and does NOT see either new run.
    let _ = fixture_a.state.refresh_test_runs_from("active");
    assert!(
        !fixture_a
            .summaries()
            .iter()
            .any(|run| run.run_id == wf_run_id || run.run_id == wf_wt_run_id),
        "fast active tick should not re-enumerate settled dirs with unchanged mtime"
    );
    // Calling the real `wait-forced` entrypoint bypasses the dir cache and
    // discovers both mtime-preserving directory membership changes immediately.
    let _ = fixture_a.state.refresh_test_runs_from("wait-forced");
    let wf_ids: HashSet<String> = fixture_a
        .summaries()
        .into_iter()
        .map(|run| run.run_id)
        .collect();
    assert!(
        wf_ids.contains(wf_run_id),
        "wait-forced must discover mtime-preserving new run inside cached review-runs"
    );
    assert!(
        wf_ids.contains(wf_wt_run_id),
        "wait-forced must discover mtime-preserving new worktree under cached .git/worktrees"
    );
}

#[test]
fn steady_state_metadata_and_lock_work_stay_bounded_across_scale_growth() {
    struct ResetOverrides;
    impl Drop for ResetOverrides {
        fn drop(&mut self) {
            TEST_RUN_DIR_SETTLE_WINDOW_OVERRIDE.with(|slot| slot.set(None));
            TEST_RUN_HOT_REVIEW_DIR_WINDOW_OVERRIDE.with(|slot| slot.set(None));
        }
    }
    let _reset = ResetOverrides;

    let measure_at_scale = |worktree_count: usize, compacted_count: usize| {
        let fixture = RunFixture::new(&format!("scale-bound-{worktree_count}-{compacted_count}"));
        let worktrees_root = fixture.root.join(".git/worktrees");
        for idx in 0..worktree_count {
            let wt_review = worktrees_root.join(format!("wt-{idx:04}/review-runs"));
            fs::create_dir_all(&wt_review).unwrap();
            if idx < compacted_count {
                let run_id = format!("test-scale-compacted-{idx:04}");
                let mut results = passed_results();
                results["runId"] = json!(run_id);
                let run_dir = write_run(
                    &wt_review,
                    &run_id,
                    full_request(&fixture.root, "2026-10-01T00:00:00.000Z"),
                    Some(results),
                );
                let disk = TestRunDisk::read(&run_dir, None).expect("compacted fixture run");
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
                        reason: "Compacted scale fixture.".to_owned(),
                        artifact_conflict: false,
                        artifact_unavailable: false,
                    },
                );
                inner.test_runs.compactions_durable.insert(run_id);
                inner.test_runs.lifecycle_revalidated.insert((
                    format!("obs-compacted-{idx:04}"),
                    format!("ev-compacted-{idx:04}"),
                ));
            }
        }
        // Add one active running run in main `.git/review-runs`.
        let active_id = "test-scale-active";
        let mut active_results = json!({
            "runId": active_id,
            "status": "running",
            "currentStage": "tests",
            "pid": std::process::id(),
            "stages": []
        });
        active_results["updatedAt"] = json!(test_run_timestamp());
        write_run(
            &fixture.runs_dir(),
            active_id,
            full_request(&fixture.root, &test_run_timestamp()),
            Some(active_results),
        );

        TEST_RUN_DIR_SETTLE_WINDOW_OVERRIDE.with(|slot| slot.set(Some(Duration::ZERO)));
        TEST_RUN_HOT_REVIEW_DIR_WINDOW_OVERRIDE.with(|slot| slot.set(Some(Duration::ZERO)));
        assert!(fixture.state.refresh_test_runs_from("initial"));

        let reset_counters = || {
            TEST_RUN_DIR_STATS.with(|c| c.set(0));
            TEST_RUN_DIR_ENUMERATIONS.with(|c| c.set(0));
            TEST_RUN_FILE_STATS.with(|c| c.set(0));
            TEST_RUN_LOCK_COMPACTED_SCANS.with(|c| c.set(0));
            TEST_RUN_LOCK_TRACKED_OPS.with(|c| c.set(0));
            TEST_PROJECTION_CUT_ROW_CHECKS.with(|c| c.set(0));
            TEST_PROJECTION_CAPTURE_LIFECYCLE_SCANS.with(|c| c.set(0));
        };

        // 1. Steady-state 2s active tick (including cached history projection).
        reset_counters();
        assert!(fixture.state.refresh_test_runs_from("active"));
        let active_metrics = (
            TEST_RUN_DIR_STATS.with(|c| c.get()),
            TEST_RUN_DIR_ENUMERATIONS.with(|c| c.get()),
            TEST_RUN_FILE_STATS.with(|c| c.get()),
            TEST_RUN_LOCK_COMPACTED_SCANS.with(|c| c.get()),
            TEST_RUN_LOCK_TRACKED_OPS.with(|c| c.get()),
            TEST_PROJECTION_CUT_ROW_CHECKS.with(|c| c.get()),
            TEST_PROJECTION_CAPTURE_LIFECYCLE_SCANS.with(|c| c.get()),
        );

        // 2. Steady-state idle probe (`test_run_tracked_dirs_changed`).
        reset_counters();
        assert!(!fixture.state.test_run_tracked_dirs_changed());
        let idle_probe_metrics = (
            TEST_RUN_DIR_STATS.with(|c| c.get()),
            TEST_RUN_LOCK_TRACKED_OPS.with(|c| c.get()),
        );

        // 3. Steady-state periodic sweep tick (both 10s dir sweep and 60s compacted audit due).
        {
            let mut inner = fixture.state.inner.lock().unwrap();
            let past = std::time::Instant::now()
                - TEST_RUN_COMPACTED_AUDIT_INTERVAL
                - Duration::from_secs(1);
            inner.test_runs.last_full_dir_scan = Some(past);
            inner.test_runs.last_compacted_audit = Some(past);
        }
        reset_counters();
        assert!(fixture.state.refresh_test_runs_from("active"));
        let periodic_metrics = (
            TEST_RUN_DIR_STATS.with(|c| c.get()),
            TEST_RUN_DIR_ENUMERATIONS.with(|c| c.get()),
            TEST_RUN_FILE_STATS.with(|c| c.get()),
            TEST_RUN_LOCK_COMPACTED_SCANS.with(|c| c.get()),
            TEST_RUN_LOCK_TRACKED_OPS.with(|c| c.get()),
            TEST_PROJECTION_CUT_ROW_CHECKS.with(|c| c.get()),
            TEST_PROJECTION_CAPTURE_LIFECYCLE_SCANS.with(|c| c.get()),
        );

        (active_metrics, idle_probe_metrics, periodic_metrics)
    };

    let (active_60, probe_60, periodic_60) = measure_at_scale(60, 60);
    let (active_300, probe_300, periodic_300) = measure_at_scale(300, 300);

    // Active tick: identical O(1) bounds at 60 vs 300 (5x growth).
    assert_eq!(
        active_60, active_300,
        "active tick work must not scale with historical N"
    );
    assert_eq!(
        active_300.1, 0,
        "steady active tick must do 0 directory enumerations"
    );
    assert_eq!(
        active_300.3, 0,
        "steady active tick must do 0 lock-held compacted scans"
    );
    assert!(
        active_300.0 <= 6,
        "steady active dir stats={}",
        active_300.0
    );
    assert!(
        active_300.2 <= 4,
        "steady active file stats={}",
        active_300.2
    );
    assert!(
        active_300.4 <= 12,
        "steady active lock tracked ops={}",
        active_300.4
    );
    assert_eq!(
        active_300.5, 0,
        "steady active tick must validate TestRunProjectionCut in O(1) with 0 row checks"
    );
    assert_eq!(
        active_300.6, 0,
        "steady active tick capture must not walk historical lifecycle_revalidated entries"
    );

    // Idle probe: identical O(1) bounds at 60 vs 300 (<= hot + TEST_RUN_IDLE_PROBE_COLD_BUDGET).
    assert_eq!(
        probe_60, probe_300,
        "idle probe work must not scale with historical N"
    );
    assert!(
        probe_300.0 <= TEST_RUN_IDLE_PROBE_COLD_BUDGET + 4,
        "idle probe dir stats must stay O(1) bounded, got {}",
        probe_300.0
    );
    assert!(
        probe_300.1 <= TEST_RUN_IDLE_PROBE_COLD_BUDGET + 4,
        "idle probe lock tracked ops must stay O(1) bounded, got {}",
        probe_300.1
    );

    // Periodic sweep + compacted audit: bounded by constant batch caps at 300 (5x growth).
    assert!(
        periodic_300.1 <= TEST_RUN_COLD_DIR_SWEEP_BATCH + 4,
        "periodic sweep dir enumerations must stay bounded by batch cap, got {}",
        periodic_300.1
    );
    assert_eq!(
        periodic_300.1, periodic_60.1,
        "periodic sweep dir enumerations must not scale from N=60 to N=300"
    );
    assert_eq!(
        periodic_300.3, 0,
        "steady periodic sweep must do 0 lock-held compacted scans"
    );
    assert!(
        periodic_300.0 <= TEST_RUN_COLD_DIR_SWEEP_BATCH + 6,
        "periodic sweep dir stats must stay bounded by batch cap, got {}",
        periodic_300.0
    );
    assert!(
        periodic_300.2 <= TEST_RUN_COMPACTED_AUDIT_BATCH * 2 + 6,
        "periodic compacted audit file stats must stay bounded by batch cap, got {}",
        periodic_300.2
    );
    assert!(
        periodic_300.4 <= TEST_RUN_COLD_DIR_SWEEP_BATCH + 12,
        "periodic sweep lock tracked ops must stay bounded by batch cap, got {}",
        periodic_300.4
    );
    assert_eq!(
        periodic_300.5, 0,
        "steady periodic sweep must validate TestRunProjectionCut in O(1) with 0 row checks"
    );
    assert_eq!(
        periodic_300.6, 0,
        "steady periodic sweep capture must not walk historical lifecycle_revalidated entries"
    );
    assert!(
        periodic_300.0 <= periodic_60.0 + 4 && periodic_300.2 <= periodic_60.2 + 16,
        "periodic sweep must not grow linearly from N=60 ({periodic_60:?}) to N=300 ({periodic_300:?})"
    );

    // 4. Deleting `results.json` inside an already-indexed terminal run without
    // changing the parent `review-runs` listing/mtime must still be detected by
    // the background `idle-backstop` scan (no indefinite fast-terminal reuse).
    let backstop_fixture = RunFixture::new("idle-backstop-terminal-revalidation");
    let term_id = "test-terminal-artifact-loss";
    let mut term_results = passed_results();
    term_results["runId"] = json!(term_id);
    let term_dir = write_run(
        &backstop_fixture.runs_dir(),
        term_id,
        full_request(&backstop_fixture.root, &test_run_timestamp()),
        Some(term_results),
    );
    TEST_RUN_DIR_SETTLE_WINDOW_OVERRIDE.with(|slot| slot.set(Some(Duration::ZERO)));
    TEST_RUN_HOT_REVIEW_DIR_WINDOW_OVERRIDE.with(|slot| slot.set(Some(Duration::ZERO)));
    assert!(!backstop_fixture.state.refresh_test_runs_from("initial"));
    assert_eq!(
        backstop_fixture.summary(term_id).state,
        TestRunState::Passed
    );
    fs::remove_file(term_dir.join("results.json")).unwrap();
    // Two `idle-backstop` scans expire the 1-rescan transient read-error grace
    // without touching the parent `review-runs` directory stamp.
    let _ = backstop_fixture
        .state
        .refresh_test_runs_from("idle-backstop");
    let _ = backstop_fixture
        .state
        .refresh_test_runs_from("idle-backstop");
    assert_eq!(
        backstop_fixture.summary(term_id).state,
        TestRunState::Unknown,
        "idle-backstop must re-stat indexed terminal runs and notice deleted results.json"
    );

    // 5. Multi-repository shared cold-sweep budget: 3 local repositories with
    // 50 cold worktrees each (150 total) still share the single 32-dir cold
    // budget per steady-state periodic tick instead of multiplying 3x.
    let multi_fixture = RunFixture::new("multi-repo-shared-budget-0");
    let mut extra_repos = Vec::new();
    for repo_idx in 1..=2 {
        let extra = TestTempRoot::create(&format!("multi-repo-shared-budget-{repo_idx}"));
        run_git_test_command_output(extra.path(), &["init"]);
        {
            let mut inner = multi_fixture.state.inner.lock().unwrap();
            inner.create_project(
                Some(format!("Extra-{repo_idx}")),
                extra.path().to_string_lossy().into_owned(),
                LOCAL_REMOTE_ID.to_owned(),
            );
        }
        extra_repos.push(extra);
    }
    let all_repo_roots: Vec<PathBuf> = std::iter::once(multi_fixture.root.clone())
        .chain(extra_repos.iter().map(|r| r.path().to_path_buf()))
        .collect();
    for root in &all_repo_roots {
        for idx in 0..50 {
            fs::create_dir_all(root.join(format!(".git/worktrees/wt-{idx:03}/review-runs")))
                .unwrap();
        }
    }
    assert!(!multi_fixture.state.refresh_test_runs_from("initial"));
    TEST_RUN_DIR_STATS.with(|c| c.set(0));
    assert!(!multi_fixture.state.refresh_test_runs_from("idle-backstop"));
    let multi_repo_dir_stats = TEST_RUN_DIR_STATS.with(|c| c.get());
    assert!(
        multi_repo_dir_stats <= TEST_RUN_COLD_DIR_SWEEP_BATCH + all_repo_roots.len() * 2 + 2,
        "3 repos with 150 total worktrees must share the single {TEST_RUN_COLD_DIR_SWEEP_BATCH}-dir cold budget, got {multi_repo_dir_stats} dir stats"
    );

    // 6. `TestRunProjectionCut::matches` O(1) stamp short-circuit invalidates
    // immediately on direct unstamped durability/marker/card mutations (never
    // serving a stale cache hit).
    let stamp_fixture = RunFixture::new("projection-cut-stamp-invalidation");
    let run_id = "test-stamp-check";
    let mut results = passed_results();
    results["runId"] = json!(run_id);
    let _ = write_run(
        &stamp_fixture.runs_dir(),
        run_id,
        full_request(&stamp_fixture.root, &test_run_timestamp()),
        Some(results),
    );
    assert!(!stamp_fixture.state.refresh_test_runs_from("initial"));
    {
        let mut inner = stamp_fixture.state.inner.lock().unwrap();
        inner
            .test_runs
            .compactions_durable
            .insert(run_id.to_owned());
        let cut = TestRunProjectionCut::capture_history(&inner);
        TEST_PROJECTION_CUT_ROW_CHECKS.with(|c| c.set(0));
        assert!(cut.matches(&inner));
        assert_eq!(
            TEST_PROJECTION_CUT_ROW_CHECKS.with(|c| c.get()),
            0,
            "unchanged state must match cut in O(1) with 0 row checks"
        );

        // Mutating an unstamped marker set immediately invalidates the stamp.
        inner.test_runs.compactions_durable.remove(run_id);
        assert!(
            !cut.matches(&inner),
            "removing a durable compaction marker must invalidate the projection cut"
        );
        inner
            .test_runs
            .compactions_durable
            .insert(run_id.to_owned());
        let cut = TestRunProjectionCut::capture_history(&inner);
        inner
            .test_runs
            .observations_failed
            .insert(run_id.to_owned());
        assert!(
            !cut.matches(&inner),
            "inserting an observation failure marker must invalidate the projection cut"
        );
        inner.test_runs.observations_failed.remove(run_id);

        // Mutating `test_run_cards` immediately invalidates the attention fast path
        // and counts the fallback attention scan work in `TEST_PROJECTION_CUT_ROW_CHECKS`.
        let cut = TestRunProjectionCut::capture_history(&inner);
        inner.test_run_cards.insert(
            run_id.to_owned(),
            TestRunCardRef {
                session_id: "s-1".to_owned(),
                message_id: "m-1".to_owned(),
                terminal: false,
                failure_detail_version: None,
            },
        );
        TEST_PROJECTION_CUT_ROW_CHECKS.with(|c| c.set(0));
        assert!(
            !cut.matches(&inner),
            "inserting a non-terminal test_run_card must invalidate the projection cut"
        );
        assert!(
            TEST_PROJECTION_CUT_ROW_CHECKS.with(|c| c.get()) > 0,
            "attention fallback rebuild must be counted in TEST_PROJECTION_CUT_ROW_CHECKS"
        );
        inner.test_run_cards.remove(run_id);

        // Stamp-mismatch-but-equal fallback: a no-op mutable borrow bumps the
        // stamp while leaving scoped content equal, so `matches` still returns
        // true via the exact fallback comparison (`row_checks > 0`), AND
        // refreshes the validated live stamps so a second unchanged hit returns
        // to O(1) (`row_checks == 0`).
        let cut = TestRunProjectionCut::capture_history(&inner);
        let _ = inner.test_runs.compactions_durable.remove("nonexistent-id");
        TEST_PROJECTION_CUT_ROW_CHECKS.with(|c| c.set(0));
        assert!(
            cut.matches(&inner),
            "stamp mismatch with unchanged content must still match via exact fallback"
        );
        assert!(
            TEST_PROJECTION_CUT_ROW_CHECKS.with(|c| c.get()) > 0,
            "stamp mismatch fallback must execute and count row checks"
        );
        TEST_PROJECTION_CUT_ROW_CHECKS.with(|c| c.set(0));
        assert!(
            cut.matches(&inner),
            "second unchanged check after equal-content fallback must still match"
        );
        assert_eq!(
            TEST_PROJECTION_CUT_ROW_CHECKS.with(|c| c.get()),
            0,
            "second unchanged check after equal-content fallback must hit O(1) with 0 row checks"
        );

        // End-to-end cached history projection after a no-op
        // `lifecycle_revalidated.extend([])` bump: first call validates via
        // fallback and refreshes stamps; second call hits O(1) with 0 checks.
        inner
            .test_runs
            .lifecycle_revalidated
            .insert(("obs-1".to_owned(), "ev-1".to_owned()));
        let first_proj = stamp_fixture
            .state
            .test_run_history_projection_locked(&inner);
        inner
            .test_runs
            .lifecycle_revalidated
            .extend(std::iter::empty());
        TEST_PROJECTION_CUT_ROW_CHECKS.with(|c| c.set(0));
        let second_proj = stamp_fixture
            .state
            .test_run_history_projection_locked(&inner);
        assert!(
            Arc::ptr_eq(&first_proj, &second_proj),
            "no-op lifecycle_revalidated extend must reuse the cached projection"
        );
        assert!(
            TEST_PROJECTION_CUT_ROW_CHECKS.with(|c| c.get()) > 0,
            "first call after no-op bump must validate via fallback"
        );
        TEST_PROJECTION_CUT_ROW_CHECKS.with(|c| c.set(0));
        let third_proj = stamp_fixture
            .state
            .test_run_history_projection_locked(&inner);
        assert!(Arc::ptr_eq(&first_proj, &third_proj));
        assert_eq!(
            TEST_PROJECTION_CUT_ROW_CHECKS.with(|c| c.get()),
            0,
            "second unchanged history request after equal fallback must do 0 historical row checks"
        );
    }

    // 6b. `TestRunCompactedTargetsCache::is_valid` fallback & stamp refresh
    // (non-vacuous: uses a real durable compacted row so every rebuild records
    // `TEST_RUN_LOCK_COMPACTED_SCANS >= 1`).
    {
        let cache_fixture = RunFixture::new("compacted-targets-cache-stamp-fallback");
        let compacted_id = "test-compacted-cache-row";
        let mut compacted_results = passed_results();
        compacted_results["runId"] = json!(compacted_id);
        let run_dir = write_run(
            &cache_fixture.runs_dir(),
            compacted_id,
            full_request(&cache_fixture.root, "2026-10-01T00:00:00.000Z"),
            Some(compacted_results),
        );
        let disk = TestRunDisk::read(&run_dir, None).expect("compacted fixture run");
        {
            let mut inner = cache_fixture.state.inner.lock().unwrap();
            let scanned = TestRunScanned {
                disk: Arc::new(disk),
                state: TestRunState::Passed,
                unknown_reason: None,
                project_id: Some(cache_fixture.project_id.clone()),
            };
            let summary = test_run_minimal_summary(test_run_summary(&inner, &scanned));
            inner.test_run_compacted.insert(
                compacted_id.to_owned(),
                TestRunCompacted {
                    compacted: true,
                    request_identity: scanned.disk.request_identity.clone(),
                    summary,
                    registration: None,
                    observations: Vec::new(),
                    request_stamp: scanned.disk.request_stamp,
                    results_stamp: scanned.disk.results_stamp,
                    reason: "Stamp refresh test fixture.".to_owned(),
                    artifact_conflict: false,
                    artifact_unavailable: false,
                },
            );
            inner
                .test_runs
                .compactions_durable
                .insert(compacted_id.to_owned());
        }
        // Initial scan primes the compacted targets cache over the non-empty compacted map.
        TEST_RUN_LOCK_COMPACTED_SCANS.with(|c| c.set(0));
        let _ = cache_fixture.state.refresh_test_runs_from("initial");
        assert!(
            TEST_RUN_LOCK_COMPACTED_SCANS.with(|c| c.get()) >= 1,
            "initial priming rescan must rebuild compacted targets cache over the non-empty compacted map"
        );
        // No-op mutable borrow diverges `compactions_durable` stamp without changing membership.
        {
            let mut inner = cache_fixture.state.inner.lock().unwrap();
            let _ = inner.test_runs.compactions_durable.remove("nonexistent-id");
            assert_ne!(
                inner
                    .test_runs
                    .compacted_targets_cache
                    .compactions_durable_stamp
                    .as_ref(),
                Some(&inner.test_runs.compactions_durable.stamp()),
                "no-op mutable borrow must diverge compactions_durable stamp"
            );
        }
        TEST_RUN_LOCK_COMPACTED_SCANS.with(|c| c.set(0));
        let _ = cache_fixture.state.refresh_test_runs_from("active");
        assert_eq!(
            TEST_RUN_LOCK_COMPACTED_SCANS.with(|c| c.get()),
            0,
            "no-op compactions_durable stamp bump must stay valid via fallback without rebuilding compacted targets cache"
        );
        {
            let mut inner = cache_fixture.state.inner.lock().unwrap();
            assert_eq!(
                inner
                    .test_runs
                    .compacted_targets_cache
                    .compactions_durable_stamp
                    .as_ref(),
                Some(&inner.test_runs.compactions_durable.stamp()),
                "fallback hit must refresh compactions_durable_stamp for O(1) future checks"
            );
            // Real membership change must invalidate the cache and trigger a rebuild.
            inner.test_runs.compactions_durable.remove(compacted_id);
        }
        TEST_RUN_LOCK_COMPACTED_SCANS.with(|c| c.set(0));
        let _ = cache_fixture.state.refresh_test_runs_from("active");
        assert!(
            TEST_RUN_LOCK_COMPACTED_SCANS.with(|c| c.get()) >= 1,
            "real compactions_durable membership change must rebuild compacted targets cache"
        );
    }

    // 7. An unchanged queued `observation_persistence` fence keeps the
    // attention fast path at 0 row checks even with many `test_run_cards`; a
    // changed pending fence key invalidates the cut and counts fallback work.
    let obs_session = running_owner(&stamp_fixture, "projection-cut-pending-fence-runtime");
    finish_safe(&stamp_fixture, &obs_session, "projection-cut-pending-fence");
    {
        let mut inner = stamp_fixture.state.inner.lock().unwrap();
        for card_idx in 0..32 {
            inner.test_run_cards.insert(
                format!("test-card-{card_idx:03}"),
                TestRunCardRef {
                    session_id: obs_session.clone(),
                    message_id: format!("m-{card_idx:03}"),
                    terminal: true,
                    failure_detail_version: None,
                },
            );
        }
        let obs = inner
            .test_run_observations
            .values()
            .find(|row| row.summary.owner_session_id.as_deref() == Some(obs_session.as_str()))
            .unwrap()
            .clone();
        let (fence_a, waiter_a) = PersistFence::new(
            PersistFenceTarget::TestRunObservation(Box::new(obs.clone())),
            std::time::Instant::now() + crate::TEST_PHASE_DEADLOCK_GUARD,
        );
        inner
            .test_runs
            .observation_persistence
            .0
            .lock()
            .unwrap()
            .insert(obs.execution_id.clone(), (obs.clone(), waiter_a));

        let cut = TestRunProjectionCut::capture_history(&inner);
        TEST_PROJECTION_CUT_ROW_CHECKS.with(|c| c.set(0));
        assert!(
            cut.matches(&inner),
            "unchanged pending observation fence must still match the projection cut"
        );
        assert_eq!(
            TEST_PROJECTION_CUT_ROW_CHECKS.with(|c| c.get()),
            0,
            "unchanged pending observation fence must keep the attention fast path at 0 row checks"
        );

        // Changing the pending fence membership immediately triggers the
        // counted fallback and invalidates the cut.
        let (fence_b, waiter_b) = PersistFence::new(
            PersistFenceTarget::TestRunObservation(Box::new(obs.clone())),
            std::time::Instant::now() + crate::TEST_PHASE_DEADLOCK_GUARD,
        );
        inner
            .test_runs
            .observation_persistence
            .0
            .lock()
            .unwrap()
            .insert("exec-pending-extra".to_owned(), (obs.clone(), waiter_b));
        TEST_PROJECTION_CUT_ROW_CHECKS.with(|c| c.set(0));
        assert!(
            !cut.matches(&inner),
            "adding a new pending observation fence key must invalidate the projection cut"
        );
        assert!(
            TEST_PROJECTION_CUT_ROW_CHECKS.with(|c| c.get()) >= 32,
            "attention fallback rebuild must count the cards scan work"
        );
        drop((fence_a, fence_b));

        // 8. Indexed `lifecycle_revalidated` range lookup in both `capture` and
        // `matches` visits only in-scope observation ids, never unrelated
        // historical compacted lifecycle markers.
        let obs_exec_id = obs.execution_id.clone();
        for hist_idx in 0..100 {
            inner.test_runs.lifecycle_revalidated.insert((
                format!("obs-hist-{hist_idx:03}"),
                format!("ev-hist-{hist_idx:03}"),
            ));
        }
        inner
            .test_runs
            .lifecycle_revalidated
            .insert((obs_exec_id.clone(), "ev-in-scope-a".to_owned()));
        inner
            .test_runs
            .lifecycle_revalidated
            .insert((obs_exec_id.clone(), "ev-in-scope-b".to_owned()));
        TEST_PROJECTION_CAPTURE_LIFECYCLE_SCANS.with(|c| c.set(0));
        let scoped_cut = TestRunProjectionCut::capture_history(&inner);
        assert_eq!(
            TEST_PROJECTION_CAPTURE_LIFECYCLE_SCANS.with(|c| c.get()),
            2,
            "capture must visit only the 2 in-scope lifecycle_revalidated entries, not 100 unrelated historical entries"
        );
        assert_eq!(scoped_cut.index.lifecycle_revalidated.len(), 2);

        // Inserting an unrelated historical marker bumps the stamp, falls back
        // over only the in-scope range (<= 3 checks), still matches, and
        // refreshes the stamp so the next check does 0 row checks.
        inner
            .test_runs
            .lifecycle_revalidated
            .insert(("obs-hist-999".to_owned(), "ev-hist-999".to_owned()));
        TEST_PROJECTION_CUT_ROW_CHECKS.with(|c| c.set(0));
        assert!(
            scoped_cut.matches(&inner),
            "unrelated historical lifecycle_revalidated insert must still match scoped cut"
        );
        assert!(
            TEST_PROJECTION_CUT_ROW_CHECKS.with(|c| c.get()) <= 4,
            "fallback validation must inspect only in-scope lifecycle entries, not all 103 entries"
        );
        TEST_PROJECTION_CUT_ROW_CHECKS.with(|c| c.set(0));
        assert!(scoped_cut.matches(&inner));
        assert_eq!(
            TEST_PROJECTION_CUT_ROW_CHECKS.with(|c| c.get()),
            0,
            "second check after refreshed stamp must hit O(1) with 0 checks"
        );

        // Inserting a new entry for the in-scope observation immediately invalidates the cut.
        inner
            .test_runs
            .lifecycle_revalidated
            .insert((obs_exec_id, "ev-in-scope-c".to_owned()));
        assert!(
            !scoped_cut.matches(&inner),
            "in-scope lifecycle_revalidated insert must invalidate the projection cut"
        );
    }
}

#[test]
fn periodic_sweep_prunes_removed_worktree_separates_audit_cursor_revalidates_workdir_cache_and_keeps_duplicate_run_id_deterministic()
 {
    struct ResetOverrides;
    impl Drop for ResetOverrides {
        fn drop(&mut self) {
            TEST_RUN_DIR_SETTLE_WINDOW_OVERRIDE.with(|slot| slot.set(None));
            TEST_RUN_HOT_REVIEW_DIR_WINDOW_OVERRIDE.with(|slot| slot.set(None));
        }
    }
    let _reset = ResetOverrides;
    TEST_RUN_DIR_SETTLE_WINDOW_OVERRIDE.with(|slot| slot.set(Some(Duration::ZERO)));
    TEST_RUN_HOT_REVIEW_DIR_WINDOW_OVERRIDE.with(|slot| slot.set(Some(Duration::ZERO)));

    // 1. Periodic `.git/worktrees` re-enumeration detecting a removed worktree
    // while `.git/worktrees` mtime is unchanged (`worktrees_stamp_matches == true`)
    // must prune the removed `review-runs` entry from `TestRunTrackedDirs::by_common`
    // via the partial-scan removal path (not a full scan) so subsequent idle
    // probes stay quiet.
    let prune_fixture = RunFixture::new("periodic-prune-removed-worktree");
    let wt_dir =
        normalize_user_facing_path(&fs::canonicalize(prune_fixture.root.join(".git")).unwrap())
            .join("worktrees");
    let keep_dir = wt_dir.join("wt-keep/review-runs");
    let gone_dir = wt_dir.join("wt-gone/review-runs");
    fs::create_dir_all(&keep_dir).unwrap();
    fs::create_dir_all(&gone_dir).unwrap();
    assert!(!prune_fixture.state.refresh_test_runs_from("initial"));
    let tracked_has_gone = |fixture: &RunFixture| {
        let inner = fixture.state.inner.lock().unwrap();
        inner
            .test_runs
            .tracked_dirs
            .by_common
            .values()
            .any(|dirs| dirs.contains_key(&gone_dir))
    };
    assert!(
        tracked_has_gone(&prune_fixture),
        "initial scan must track wt-gone/review-runs"
    );
    fs::remove_dir_all(wt_dir.join("wt-gone")).unwrap();
    // Deterministically force equal stamps between disk and cache on both
    // Windows and Unix so `worktrees_stamp_matches == true` and only the
    // partial `bypass_periodic_cache` path re-enumerates `.git/worktrees`.
    let current_wt_stamp = test_run_dir_stamp(&wt_dir).expect("worktrees dir still exists");
    {
        let mut inner = prune_fixture.state.inner.lock().unwrap();
        inner
            .test_runs
            .dir_cache
            .worktrees
            .get_mut(&wt_dir)
            .expect("worktrees cached after initial scan")
            .stamp = Some(current_wt_stamp);
        inner
            .test_runs
            .tracked_dirs
            .set_stamp_for_test(|dir| dir == &wt_dir, Some(current_wt_stamp));
        inner.test_runs.last_compacted_audit =
            Some(std::time::Instant::now() - Duration::from_secs(120));
        inner.test_runs.last_full_dir_scan =
            Some(std::time::Instant::now() - Duration::from_secs(120));
    }
    assert_eq!(
        prune_fixture
            .state
            .inner
            .lock()
            .unwrap()
            .test_runs
            .dir_cache
            .worktrees
            .get(&wt_dir)
            .unwrap()
            .stamp,
        test_run_dir_stamp(&wt_dir),
        "cached worktrees stamp must equal current disk stamp before partial audit"
    );
    let _ = prune_fixture.state.refresh_test_runs_from("idle-backstop");
    assert!(
        !tracked_has_gone(&prune_fixture),
        "periodic worktrees re-enumeration with equal stamp must prune removed worktree from TestRunTrackedDirs::by_common"
    );
    assert!(
        !prune_fixture.state.test_run_tracked_dirs_changed(),
        "idle probe after pruning removed worktree must not repeatedly flag the deleted dir"
    );

    // 2. Separate 60 s same-stamp audit cold cursor: with 6 (= 2 * 3) cold
    // worktrees and a 3-dir ordinary sweep budget, interleaving 2 ordinary 10 s
    // sweeps wraps `cold_sweep_cursors` back to 0 while the independent
    // same-stamp audit cursor still rotates across two disjoint 3-entry slices.
    let audit_fixture = RunFixture::new("separate-audit-cold-cursor");
    let common_dir =
        normalize_user_facing_path(&fs::canonicalize(audit_fixture.root.join(".git")).unwrap());
    let total_cold = (TEST_RUN_SAME_STAMP_REENUM_BUDGET - 1) * 2;
    let small_cold_budget = TEST_RUN_SAME_STAMP_REENUM_BUDGET - 1;
    for idx in 0..total_cold {
        let review_dir = common_dir.join(format!("worktrees/wt-{idx:03}/review-runs"));
        fs::create_dir_all(review_dir.join(format!("test-cold-{idx:03}"))).unwrap();
    }
    let mut cache = TestRunDirCache::default();
    let now = std::time::SystemTime::now();
    let empty_hot = HashSet::new();
    let empty_uninstalled = HashSet::new();
    let _ = test_runs_directories_cached(
        &common_dir,
        &mut cache,
        now,
        Some(&empty_hot),
        true,
        true,
        None,
        false,
        None,
        &empty_uninstalled,
    );
    let audit_1 = test_runs_directories_cached(
        &common_dir,
        &mut cache,
        now,
        Some(&empty_hot),
        false,
        false,
        Some(small_cold_budget),
        true,
        None,
        &empty_uninstalled,
    );
    for _ in 0..2 {
        let _ = test_runs_directories_cached(
            &common_dir,
            &mut cache,
            now,
            Some(&empty_hot),
            false,
            false,
            Some(small_cold_budget),
            false,
            None,
            &empty_uninstalled,
        );
    }
    let audit_2 = test_runs_directories_cached(
        &common_dir,
        &mut cache,
        now,
        Some(&empty_hot),
        false,
        false,
        Some(small_cold_budget),
        true,
        None,
        &empty_uninstalled,
    );
    let main_review_dir = common_dir.join("review-runs");
    let cold_1: HashSet<_> = audit_1
        .freshly_enumerated_runs
        .into_iter()
        .filter_map(|run_dir| run_dir.parent().map(FsPath::to_path_buf))
        .filter(|dir| dir != &main_review_dir)
        .collect();
    let cold_2: HashSet<_> = audit_2
        .freshly_enumerated_runs
        .into_iter()
        .filter_map(|run_dir| run_dir.parent().map(FsPath::to_path_buf))
        .filter(|dir| dir != &main_review_dir)
        .collect();
    // `common_dir/review-runs` is absent in this fixture, so only `.git/worktrees`
    // is in the priority class and the remaining 3 slots roll over to cold worktrees.
    assert_eq!(
        audit_1.same_stamp_audited,
        TEST_RUN_SAME_STAMP_REENUM_BUDGET
    );
    assert_eq!(
        audit_2.same_stamp_audited,
        TEST_RUN_SAME_STAMP_REENUM_BUDGET
    );
    assert_eq!(cold_1.len(), small_cold_budget);
    assert_eq!(cold_2.len(), small_cold_budget);
    assert!(
        cold_1.is_disjoint(&cold_2),
        "consecutive 60 s same-stamp audits must rotate across disjoint cold slices despite aligned interleaved 10 s sweeps"
    );

    // 3. `dir_cache.workdir_review_dirs` never caches `None`, re-resolves when
    // `.git` changes to a recreated worktree, and prunes closed session workdirs.
    let cache_fixture = RunFixture::new("workdir-review-dir-cache");
    let session_wt = TestTempRoot::create("workdir-review-dir-session");
    let wt_a_gitdir = cache_fixture.root.join(".git/worktrees/wt-alpha");
    let wt_b_gitdir = cache_fixture
        .root
        .join(".git/worktrees/wt-beta-longer-name");
    fs::create_dir_all(wt_a_gitdir.join("review-runs")).unwrap();
    fs::create_dir_all(wt_b_gitdir.join("review-runs")).unwrap();
    let (session_id, workdir_key) = {
        let mut inner = cache_fixture.state.inner.lock().unwrap();
        let created = inner.create_session(
            Agent::Codex,
            Some("Workdir-Cache".into()),
            session_wt.path().to_string_lossy().into_owned(),
            None,
            None,
        );
        let id = created.session.id.clone();
        let workdir = created.session.workdir.clone();
        let idx = inner.find_session_index(&id).unwrap();
        inner.sessions[idx].session.status = SessionStatus::Active;
        (id, workdir)
    };
    // First scan while `.git` is missing: must NOT cache a negative entry.
    let _ = cache_fixture.state.refresh_test_runs_from("initial");
    assert!(
        !cache_fixture
            .state
            .inner
            .lock()
            .unwrap()
            .test_runs
            .dir_cache
            .workdir_review_dirs
            .contains_key(&workdir_key),
        "missing .git must never be cached as None in workdir_review_dirs"
    );
    // Write `.git` pointing to wt-alpha -> must resolve and cache wt-alpha.
    fs::write(
        session_wt.path().join(".git"),
        format!("gitdir: {}\n", wt_a_gitdir.display()),
    )
    .unwrap();
    let _ = cache_fixture.state.refresh_test_runs_from("active");
    let resolved_a = cache_fixture
        .state
        .inner
        .lock()
        .unwrap()
        .test_runs
        .dir_cache
        .workdir_review_dirs
        .get(&workdir_key)
        .map(|(_, path)| path.clone())
        .expect("wt-alpha review-runs cached");
    assert_eq!(
        resolved_a,
        normalize_user_facing_path(&fs::canonicalize(&wt_a_gitdir).unwrap()).join("review-runs")
    );
    // Rewrite `.git` pointing to wt-beta-longer-name (different length + mtime)
    // -> must re-resolve to wt-beta.
    fs::write(
        session_wt.path().join(".git"),
        format!("gitdir: {}\n", wt_b_gitdir.display()),
    )
    .unwrap();
    let _ = cache_fixture.state.refresh_test_runs_from("active");
    let resolved_b = cache_fixture
        .state
        .inner
        .lock()
        .unwrap()
        .test_runs
        .dir_cache
        .workdir_review_dirs
        .get(&workdir_key)
        .map(|(_, path)| path.clone())
        .expect("wt-beta review-runs updated");
    assert_eq!(
        resolved_b,
        normalize_user_facing_path(&fs::canonicalize(&wt_b_gitdir).unwrap()).join("review-runs")
    );
    // Test uncanonicalizable missing target: must NOT be cached until target exists.
    let missing_gitdir = cache_fixture.root.join(".git/worktrees/wt-not-yet-created");
    let dot_git_path = session_wt.path().join(".git");
    fs::write(
        &dot_git_path,
        format!("gitdir: {}\n", missing_gitdir.display()),
    )
    .unwrap();
    let _ = cache_fixture.state.refresh_test_runs_from("active");
    assert!(
        !cache_fixture
            .state
            .inner
            .lock()
            .unwrap()
            .test_runs
            .dir_cache
            .workdir_review_dirs
            .contains_key(&workdir_key),
        "uncanonicalizable gitdir target must not be cached in workdir_review_dirs"
    );
    // Test equal-length, equal-mtime `.git` replacement: periodic audit sweep
    // (`audit_compacted_due`) must revalidate and update the cached path even
    // when `(len, mtime)` matches identically.
    let wt_eq_1 = cache_fixture.root.join(".git/worktrees/wt-eq-1");
    let wt_eq_2 = cache_fixture.root.join(".git/worktrees/wt-eq-2");
    fs::create_dir_all(wt_eq_1.join("review-runs")).unwrap();
    fs::create_dir_all(wt_eq_2.join("review-runs")).unwrap();
    let content_1 = format!("gitdir: {}\n", wt_eq_1.display());
    let content_2 = format!("gitdir: {}\n", wt_eq_2.display());
    assert_eq!(content_1.len(), content_2.len());
    fs::write(&dot_git_path, &content_1).unwrap();
    let orig_mtime = fs::metadata(&dot_git_path).unwrap().modified().unwrap();
    let _ = cache_fixture.state.refresh_test_runs_from("active");
    assert_eq!(
        cache_fixture
            .state
            .inner
            .lock()
            .unwrap()
            .test_runs
            .dir_cache
            .workdir_review_dirs
            .get(&workdir_key)
            .map(|(_, path)| path.clone()),
        Some(normalize_user_facing_path(&fs::canonicalize(&wt_eq_1).unwrap()).join("review-runs"))
    );
    // Replace `.git` with equal-length target and restore exact original mtime.
    fs::write(&dot_git_path, &content_2).unwrap();
    fs::File::options()
        .write(true)
        .open(&dot_git_path)
        .unwrap()
        .set_modified(orig_mtime)
        .unwrap();
    let meta_after = fs::metadata(&dot_git_path).unwrap();
    assert_eq!(meta_after.len(), content_1.len() as u64);
    assert_eq!(meta_after.modified().unwrap(), orig_mtime);
    {
        let mut inner = cache_fixture.state.inner.lock().unwrap();
        inner.test_runs.last_compacted_audit =
            Some(std::time::Instant::now() - Duration::from_secs(120));
    }
    let _ = cache_fixture.state.refresh_test_runs_from("idle-backstop");
    assert_eq!(
        cache_fixture
            .state
            .inner
            .lock()
            .unwrap()
            .test_runs
            .dir_cache
            .workdir_review_dirs
            .get(&workdir_key)
            .map(|(_, path)| path.clone()),
        Some(normalize_user_facing_path(&fs::canonicalize(&wt_eq_2).unwrap()).join("review-runs")),
        "periodic audit sweep must revalidate equal-length, equal-mtime .git pointers"
    );
    // Remove session -> must prune stale workdir entry from `workdir_review_dirs`.
    {
        let mut inner = cache_fixture.state.inner.lock().unwrap();
        inner
            .sessions
            .retain(|record| record.session.id != session_id);
    }
    let _ = cache_fixture.state.refresh_test_runs_from("active");
    assert!(
        !cache_fixture
            .state
            .inner
            .lock()
            .unwrap()
            .test_runs
            .dir_cache
            .workdir_review_dirs
            .contains_key(&workdir_key),
        "closed session workdir must be pruned from workdir_review_dirs"
    );

    // 4. Deterministic duplicate `run_id` resolution across rotated multi-repo
    // sweeps: rotating `repo_sweep_cursor` must never flip which repo wins.
    let dup_fixture = RunFixture::new("dup-run-id-repo-a");
    let repo_b = TestTempRoot::create("dup-run-id-repo-b");
    run_git_test_command_output(repo_b.path(), &["init"]);
    {
        let mut inner = dup_fixture.state.inner.lock().unwrap();
        inner.create_project(
            Some("Dup-Repo-B".into()),
            repo_b.path().to_string_lossy().into_owned(),
            LOCAL_REMOTE_ID.to_owned(),
        );
    }
    let dup_id = "test-dup-multi-repo-id";
    let mut dup_results = passed_results();
    dup_results["runId"] = json!(dup_id);
    let _ = write_run(
        &dup_fixture.runs_dir(),
        dup_id,
        full_request(&dup_fixture.root, &test_run_timestamp()),
        Some(dup_results.clone()),
    );
    let _ = write_run(
        &repo_b.path().join(".git/review-runs"),
        dup_id,
        full_request(repo_b.path(), &test_run_timestamp()),
        Some(dup_results),
    );
    // Add cold worktrees in both repos so `repo_sweep_cursor` rotates across scans.
    for idx in 0..40 {
        fs::create_dir_all(
            dup_fixture
                .root
                .join(format!(".git/worktrees/wt-{idx:02}/review-runs")),
        )
        .unwrap();
        fs::create_dir_all(
            repo_b
                .path()
                .join(format!(".git/worktrees/wt-{idx:02}/review-runs")),
        )
        .unwrap();
    }
    let _ = dup_fixture.state.refresh_test_runs_from("initial");
    let winner_initial = dup_fixture.summary(dup_id).run_dir.clone();
    for cursor in [0usize, 1, 0, 1] {
        dup_fixture
            .state
            .inner
            .lock()
            .unwrap()
            .test_runs
            .dir_cache
            .repo_sweep_cursor = cursor;
        let _ = dup_fixture.state.refresh_test_runs_from("idle-backstop");
        assert_eq!(
            dup_fixture.summary(dup_id).run_dir,
            winner_initial,
            "duplicate run_id winner must remain deterministic when repo_sweep_cursor={cursor}"
        );
    }
}

#[test]
fn registered_run_in_cold_linked_worktree_is_indexed_immediately_on_active_and_idle_ticks() {
    struct ScanWindowOverrides;
    impl Drop for ScanWindowOverrides {
        fn drop(&mut self) {
            TEST_RUN_DIR_SETTLE_WINDOW_OVERRIDE.with(|slot| slot.set(None));
            TEST_RUN_HOT_REVIEW_DIR_WINDOW_OVERRIDE.with(|slot| slot.set(None));
            TEST_RUN_READ_DIR_FAILURE_PATH.with(|slot| *slot.borrow_mut() = None);
            TEST_HISTORY_SCAN_READY.with(|slot| *slot.borrow_mut() = None);
        }
    }

    let fixture = RunFixture::new("rescan-cold-registered-run");
    // Session lives in main repo workdir, NOT in any cold linked worktree.
    let session = running_owner(&fixture, "cold-reg-owner");
    let git_worktrees = fixture.root.join(".git").join("worktrees");
    fs::create_dir_all(&git_worktrees).unwrap();

    // Minimal cold count exceeding TEST_RUN_IDLE_PROBE_COLD_BUDGET (16) so the
    // last cold worktree sits outside the first idle probe batch.
    let cold_count = TEST_RUN_IDLE_PROBE_COLD_BUDGET + 2;
    for ordinal in 0..cold_count {
        fs::create_dir_all(git_worktrees.join(format!("wt-cold-{ordinal:02}"))).unwrap();
    }
    // Pre-create an empty settled review-runs directory in wt-cold-(N-2) for
    // the coarse-mtime equal-stamp registration test below.
    let coarse_review_dir = git_worktrees
        .join(format!("wt-cold-{:02}", cold_count - 2))
        .join("review-runs");
    fs::create_dir_all(&coarse_review_dir).unwrap();

    // One already-active run in wt-active keeps the scanner in fast `active` ticks.
    let active_review_dir = git_worktrees.join("wt-active").join("review-runs");
    fs::create_dir_all(&active_review_dir).unwrap();
    let live_run_id = "test-live-active-peer";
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

    let _overrides = ScanWindowOverrides;
    TEST_RUN_DIR_SETTLE_WINDOW_OVERRIDE.with(|slot| slot.set(Some(Duration::ZERO)));
    TEST_RUN_HOT_REVIEW_DIR_WINDOW_OVERRIDE.with(|slot| slot.set(Some(Duration::ZERO)));

    // Pin the monotonic scan clock so host scheduling pauses never trip the
    // periodic cold sweep interval during operation-count assertions.
    let scan_now = std::time::Instant::now();
    let scan_with_clock = |origin: &'static str| {
        fixture
            .state
            .refresh_test_runs_from_with_clock(origin, &|| scan_now)
    };

    assert!(scan_with_clock("initial"));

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
    let make_owned_request = |worktree: &FsPath| {
        let mut req = full_request(worktree, &test_run_timestamp());
        req["owner"] = json!(session);
        req
    };

    // 1. Active host: register a new run in a previously empty cold linked
    // worktree (`wt-cold-(N-1)`). The very next single `active` tick must
    // index it immediately without scanning all cold worktrees.
    let target_cold_review_dir = git_worktrees
        .join(format!("wt-cold-{:02}", cold_count - 1))
        .join("review-runs");
    fs::create_dir_all(&target_cold_review_dir).unwrap();
    let active_reg_id = "test-cold-reg-active";
    let active_reg_dir = write_run(
        &target_cold_review_dir,
        active_reg_id,
        make_owned_request(&fixture.root),
        Some(json!({
            "runId": active_reg_id,
            "status": "running",
            "currentStage": "tests",
            "pid": std::process::id(),
            "updatedAt": test_run_timestamp(),
            "stages": []
        })),
    );
    fixture
        .state
        .register_test_run(
            &session,
            registration_request(active_reg_id, &active_reg_dir),
        )
        .expect("cold worktree registration must succeed");

    reset_counters();
    assert!(scan_with_clock("active"));
    let (dir_reads, dir_stats, _file_stats) = read_counters();
    assert!(
        fixture.state.test_run_entry(active_reg_id).is_some(),
        "registered run in cold linked worktree must be indexed on the first active tick"
    );
    assert_eq!(fixture.summary(active_reg_id).state, TestRunState::Running);
    assert!(
        dir_reads <= 1,
        "must enumerate only the registered cold review-runs dir, got {dir_reads}"
    );
    assert!(
        dir_stats <= 8,
        "must not stat all cold worktrees on active tick, got {dir_stats}"
    );

    // Terminal update on the registered cold run is observed on the next single
    // active tick, and once cleanly terminal the cold worktree cools back down.
    let mut reg_passed = passed_results();
    reg_passed["runId"] = json!(active_reg_id);
    fs::write(active_reg_dir.join("results.json"), reg_passed.to_string()).unwrap();
    assert!(scan_with_clock("active"));
    assert_eq!(fixture.summary(active_reg_id).state, TestRunState::Passed);

    reset_counters();
    assert!(scan_with_clock("active"));
    let (dir_reads, dir_stats, file_stats) = read_counters();
    assert_eq!(
        dir_reads, 0,
        "settled terminal registered run must not keep enumerating its cold worktree"
    );
    assert!(
        dir_stats <= 6,
        "settled terminal registered run must cool down, got {dir_stats} dir stats"
    );
    assert!(
        file_stats <= 4,
        "settled terminal registered run must not re-stat its files, got {file_stats}"
    );

    // 2. Active host + settled review-runs dir whose cached mtime equals the
    // current mtime (coarse filesystem timestamp granularity): registration
    // invalidates the one-shot cache entry so the first active tick still
    // enumerates and indexes the run.
    let coarse_reg_id = "test-cold-reg-coarse";
    let coarse_reg_dir = write_run(
        &coarse_review_dir,
        coarse_reg_id,
        make_owned_request(&fixture.root),
        Some({
            let mut res = passed_results();
            res["runId"] = json!(coarse_reg_id);
            res
        }),
    );
    {
        let canonical_coarse =
            normalize_user_facing_path(&fs::canonicalize(&coarse_review_dir).unwrap());
        let current_stamp = test_run_dir_stamp(&canonical_coarse);
        let mut inner = fixture.state.inner.lock().unwrap();
        let cached = inner
            .test_runs
            .dir_cache
            .review_dirs
            .get_mut(&canonical_coarse)
            .expect("pre-created coarse review-runs dir must be cached");
        cached.stamp = current_stamp;
        inner
            .test_runs
            .dir_cache
            .mark_review_dir_settled_for_test(&canonical_coarse);
    }
    fixture
        .state
        .register_test_run(
            &session,
            registration_request(coarse_reg_id, &coarse_reg_dir),
        )
        .expect("coarse-mtime cold registration must succeed");
    assert!(scan_with_clock("active"));
    assert_eq!(
        fixture.summary(coarse_reg_id).state,
        TestRunState::Passed,
        "registered run must be discovered even when review-runs mtime matches the prior settled stamp"
    );

    // 3. Settled registrations retained in `test_run_registrations` must add
    // zero recurring lock-held discovery work or directory stats on unchanged
    // active ticks.
    assert!(
        fixture
            .state
            .inner
            .lock()
            .unwrap()
            .test_run_registrations
            .contains_key(coarse_reg_id),
        "settled registration remains retained in test_run_registrations"
    );
    TEST_RUN_LOCK_TRACKED_OPS.with(|c| c.set(0));
    TEST_RUN_REGISTRATION_DISCOVERY_VISITS.with(|c| c.set(0));
    reset_counters();
    assert!(scan_with_clock("active"));
    let (dir_reads, dir_stats, file_stats) = read_counters();
    let lock_ops_with_two_settled = TEST_RUN_LOCK_TRACKED_OPS.with(|c| c.get());
    assert_eq!(
        TEST_RUN_REGISTRATION_DISCOVERY_VISITS.with(|c| c.get()),
        0,
        "ordinary active scan must examine zero retained registration rows for discovery"
    );
    assert_eq!(dir_reads, 0);
    assert!(dir_stats <= 6, "got {dir_stats}");
    assert!(file_stats <= 4, "got {file_stats}");

    // Add a third settled registration and verify steady-state lock-held
    // tracked-dir ops, registration discovery visits, and metadata stats stay
    // identical.
    let settled_extra_id = "test-cold-reg-settled-extra";
    let settled_extra_review_dir = git_worktrees
        .join(format!("wt-cold-{:02}", cold_count - 3))
        .join("review-runs");
    fs::create_dir_all(&settled_extra_review_dir).unwrap();
    let settled_extra_dir = write_run(
        &settled_extra_review_dir,
        settled_extra_id,
        make_owned_request(&fixture.root),
        Some({
            let mut res = passed_results();
            res["runId"] = json!(settled_extra_id);
            res
        }),
    );
    fixture
        .state
        .register_test_run(
            &session,
            registration_request(settled_extra_id, &settled_extra_dir),
        )
        .expect("extra settled registration must succeed");
    assert!(scan_with_clock("active"));
    assert_eq!(
        fixture.summary(settled_extra_id).state,
        TestRunState::Passed
    );
    TEST_RUN_LOCK_TRACKED_OPS.with(|c| c.set(0));
    TEST_RUN_REGISTRATION_DISCOVERY_VISITS.with(|c| c.set(0));
    reset_counters();
    assert!(scan_with_clock("active"));
    let (dir_reads_after, dir_stats_after, file_stats_after) = read_counters();
    let lock_ops_with_three_settled = TEST_RUN_LOCK_TRACKED_OPS.with(|c| c.get());
    assert_eq!(
        TEST_RUN_REGISTRATION_DISCOVERY_VISITS.with(|c| c.get()),
        0,
        "adding a settled registration must keep registration discovery visits at zero"
    );
    assert_eq!(dir_reads_after, 0);
    assert_eq!(dir_stats_after, dir_stats);
    assert_eq!(file_stats_after, file_stats);
    assert_eq!(
        lock_ops_with_three_settled, lock_ops_with_two_settled,
        "adding a settled registration must not add recurring lock-held discovery work"
    );

    // 4. Permanent `read_dir` failure while an unrelated run (`live_run_id`)
    // remains ACTIVE: retries are bounded to `1 + TEST_RUN_REGISTERED_DIR_RETRY_LIMIT`,
    // after which the failed directory falls back to periodic backstop discovery
    // and stops re-enumerating or staying hot on ordinary active ticks.
    let perm_review_dir = git_worktrees
        .join(format!("wt-cold-{:02}", cold_count - 5))
        .join("review-runs");
    fs::create_dir_all(&perm_review_dir).unwrap();
    let canonical_perm_review_dir: PathBuf =
        normalize_user_facing_path(&fs::canonicalize(&perm_review_dir).unwrap())
            .components()
            .collect();
    let perm_reg_id = "test-cold-reg-bounded-retry";
    let perm_reg_dir = write_run(
        &perm_review_dir,
        perm_reg_id,
        make_owned_request(&fixture.root),
        Some({
            let mut res = passed_results();
            res["runId"] = json!(perm_reg_id);
            res
        }),
    );
    fixture
        .state
        .register_test_run(&session, registration_request(perm_reg_id, &perm_reg_dir))
        .expect("bounded retry registration must succeed");

    TEST_RUN_READ_DIR_FAILURE_PATH
        .with(|slot| *slot.borrow_mut() = Some(canonical_perm_review_dir.clone()));
    for attempt in 0..=TEST_RUN_REGISTERED_DIR_RETRY_LIMIT {
        reset_counters();
        assert!(scan_with_clock("active"));
        let (attempt_reads, _, _) = read_counters();
        assert_eq!(
            attempt_reads, 1,
            "active retry attempt {attempt} within budget should attempt enumeration"
        );
    }
    // Subsequent ordinary active ticks with the unrelated run still active must
    // NOT enumerate or hot-stat the exhausted failed directory.
    reset_counters();
    assert!(scan_with_clock("active"));
    let (post_exhaust_reads, post_exhaust_stats, _) = read_counters();
    assert_eq!(
        post_exhaust_reads, 0,
        "exhausted failed registered directory must stop enumerating on ordinary active ticks"
    );
    assert!(
        post_exhaust_stats <= 6,
        "exhausted failed registered directory must cool out of hot tracking, got {post_exhaust_stats}"
    );
    TEST_RUN_READ_DIR_FAILURE_PATH.with(|slot| *slot.borrow_mut() = None);

    // 5. Idle host (`active == false`): finish the active peer, confirm the
    // exhausted failed dir does NOT re-arm idle probes, then reset the idle
    // cold probe cursor to 0, start a standalone unregistered run in
    // `wt-cold-00` (within the first idle probe batch) AND register a running
    // run in `wt-cold-(N-1)` (past the cold probe budget) before the same idle
    // tick. The single idle tick must discover BOTH without a full repo scan.
    let mut live_passed = passed_results();
    live_passed["runId"] = json!(live_run_id);
    fs::write(live_run_dir.join("results.json"), live_passed.to_string()).unwrap();
    assert!(!scan_with_clock("active"));
    assert!(
        !fixture.state.test_run_tracked_dirs_changed(),
        "exhausted failed registered directory must not trigger idle probes"
    );
    fixture
        .state
        .inner
        .lock()
        .unwrap()
        .test_runs
        .tracked_dirs
        .cold_cursor = 0;

    let standalone_review_dir = git_worktrees.join("wt-cold-00").join("review-runs");
    fs::create_dir_all(&standalone_review_dir).unwrap();
    let standalone_id = "test-cold-standalone-same-tick";
    let _standalone_dir = write_run(
        &standalone_review_dir,
        standalone_id,
        full_request(&fixture.root, &test_run_timestamp()),
        Some({
            let mut res = passed_results();
            res["runId"] = json!(standalone_id);
            res
        }),
    );

    let idle_reg_id = "test-cold-reg-idle";
    let idle_reg_dir = write_run(
        &target_cold_review_dir,
        idle_reg_id,
        make_owned_request(&fixture.root),
        Some(json!({
            "runId": idle_reg_id,
            "status": "running",
            "currentStage": "tests",
            "pid": std::process::id(),
            "updatedAt": test_run_timestamp(),
            "stages": []
        })),
    );
    fixture
        .state
        .register_test_run(&session, registration_request(idle_reg_id, &idle_reg_dir))
        .expect("idle cold registration must succeed");

    assert!(
        fixture.state.test_run_tracked_dirs_changed(),
        "idle probe must notice both the registered cold dir and the standalone cold dir in the probe batch"
    );
    reset_counters();
    assert!(scan_with_clock("directory-change"));
    let (dir_reads, dir_stats, _file_stats) = read_counters();
    assert_eq!(
        fixture.summary(idle_reg_id).state,
        TestRunState::Running,
        "idle directory-change rescan must immediately index the registered cold run"
    );
    assert_eq!(
        fixture.summary(standalone_id).state,
        TestRunState::Passed,
        "registration hint must not suppress same-tick discovery of a standalone run in the idle probe batch"
    );
    assert!(
        dir_reads <= 2,
        "idle discovery must only enumerate the registered dir and changed probe dir, got {dir_reads}"
    );
    assert!(
        dir_stats <= 10,
        "idle discovery must not fall back to a full repo scan, got {dir_stats}"
    );

    // Finish the idle registered run so the host returns to idle for retry checks.
    let mut idle_passed = passed_results();
    idle_passed["runId"] = json!(idle_reg_id);
    fs::write(idle_reg_dir.join("results.json"), idle_passed.to_string()).unwrap();
    assert!(!scan_with_clock("active"));

    // 6. Transient `read_dir` failure on an idle registered cold worktree: the
    // failed scan records the directory's mtime, but must retain a bounded
    // idle retry so the next idle tick discovers the run even with unchanged
    // directory mtime once `read_dir` succeeds.
    let retry_review_dir = git_worktrees
        .join(format!("wt-cold-{:02}", cold_count - 4))
        .join("review-runs");
    fs::create_dir_all(&retry_review_dir).unwrap();
    let canonical_retry_review_dir: PathBuf =
        normalize_user_facing_path(&fs::canonicalize(&retry_review_dir).unwrap())
            .components()
            .collect();
    let retry_reg_id = "test-cold-reg-transient-retry";
    let retry_reg_dir = write_run(
        &retry_review_dir,
        retry_reg_id,
        make_owned_request(&fixture.root),
        Some({
            let mut res = passed_results();
            res["runId"] = json!(retry_reg_id);
            res
        }),
    );
    fixture
        .state
        .register_test_run(&session, registration_request(retry_reg_id, &retry_reg_dir))
        .expect("retry cold registration must succeed");

    TEST_RUN_READ_DIR_FAILURE_PATH
        .with(|slot| *slot.borrow_mut() = Some(canonical_retry_review_dir));
    assert!(fixture.state.test_run_tracked_dirs_changed());
    assert!(!scan_with_clock("directory-change"));
    assert!(
        fixture.state.test_run_entry(retry_reg_id).is_none(),
        "failed read_dir must leave the run unindexed on the failed pass"
    );

    // Clear the transient read_dir fault without changing directory mtime;
    // the very next idle tick must still wake and index the registered run.
    TEST_RUN_READ_DIR_FAILURE_PATH.with(|slot| *slot.borrow_mut() = None);
    assert!(
        fixture.state.test_run_tracked_dirs_changed(),
        "bounded retry must re-arm idle probe after a transient registered read_dir failure"
    );
    assert!(!scan_with_clock("directory-change"));
    assert_eq!(
        fixture.summary(retry_reg_id).state,
        TestRunState::Passed,
        "registered run must be indexed on the next idle tick with unchanged mtime"
    );

    // 7. Transient `.git/worktrees` `read_dir` failure for a newly added linked
    // worktree admin dir before it reaches `dir_cache.worktrees`: the failed
    // pass records `.git/worktrees`'s new mtime and misses the run, and
    // `failed_worktree_roots` re-arms the next idle probe and scan without any
    // mtime change.
    let brand_new_review_dir = git_worktrees.join("wt-brand-new-retry").join("review-runs");
    fs::create_dir_all(&brand_new_review_dir).unwrap();
    let canonical_worktrees_dir: PathBuf =
        normalize_user_facing_path(&fs::canonicalize(&git_worktrees).unwrap())
            .components()
            .collect();
    let wt_retry_reg_id = "test-cold-reg-worktrees-retry";
    let wt_retry_reg_dir = write_run(
        &brand_new_review_dir,
        wt_retry_reg_id,
        make_owned_request(&fixture.root),
        Some({
            let mut res = passed_results();
            res["runId"] = json!(wt_retry_reg_id);
            res
        }),
    );
    fixture
        .state
        .register_test_run(
            &session,
            registration_request(wt_retry_reg_id, &wt_retry_reg_dir),
        )
        .expect("new worktree registration must succeed");

    TEST_RUN_READ_DIR_FAILURE_PATH
        .with(|slot| *slot.borrow_mut() = Some(canonical_worktrees_dir.clone()));
    assert!(fixture.state.test_run_tracked_dirs_changed());
    assert!(!scan_with_clock("directory-change"));
    assert!(
        fixture.state.test_run_entry(wt_retry_reg_id).is_none(),
        "failed .git/worktrees read_dir must leave the brand-new worktree run unindexed on the failed pass"
    );

    TEST_RUN_READ_DIR_FAILURE_PATH.with(|slot| *slot.borrow_mut() = None);
    assert!(
        fixture.state.test_run_tracked_dirs_changed(),
        "failed_worktree_roots must re-arm idle probe without an mtime change"
    );
    assert!(!scan_with_clock("directory-change"));
    assert_eq!(
        fixture.summary(wt_retry_reg_id).state,
        TestRunState::Passed,
        "brand-new linked worktree run must be indexed on the next idle tick after .git/worktrees recovers"
    );

    // 8. Persistent `.git/worktrees` `read_dir` failure for a newly registered
    // linked worktree while a peer run remains ACTIVE — cover BOTH the
    // changed-stamp path (normal worktree creation changes `.git/worktrees`
    // mtime) AND the equal-stamp path. After the bounded retry budget expires,
    // ordinary active ticks must reuse known entries without re-enumerating
    // `.git/worktrees` or walking all worktrees, while a periodic sweep still
    // recovers once the fault clears.
    let peer_run_id = "test-live-peer-parent-exhaust";
    let _peer_run_dir = write_run(
        &active_review_dir,
        peer_run_id,
        full_request(&fixture.root, &test_run_timestamp()),
        Some(json!({
            "runId": peer_run_id,
            "status": "running",
            "currentStage": "tests",
            "pid": std::process::id(),
            "updatedAt": test_run_timestamp(),
            "stages": []
        })),
    );
    assert!(scan_with_clock("direct"));

    // 8a. Changed-stamp variant: `.git/worktrees` mtime differs from the last
    // successful cached listing stamp.
    let perm_parent_changed_review_dir = git_worktrees
        .join("wt-perm-parent-changed")
        .join("review-runs");
    fs::create_dir_all(&perm_parent_changed_review_dir).unwrap();
    let perm_parent_changed_id = "test-cold-reg-perm-parent-changed";
    let perm_parent_changed_dir = write_run(
        &perm_parent_changed_review_dir,
        perm_parent_changed_id,
        make_owned_request(&fixture.root),
        Some({
            let mut res = passed_results();
            res["runId"] = json!(perm_parent_changed_id);
            res
        }),
    );
    {
        let mut inner = fixture.state.inner.lock().unwrap();
        let cached_wt = inner
            .test_runs
            .dir_cache
            .worktrees
            .get_mut(&canonical_worktrees_dir)
            .expect(".git/worktrees must be cached");
        cached_wt.stamp = Some(std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(1));
        cached_wt.settled_when_enumerated = true;
    }
    fixture
        .state
        .register_test_run(
            &session,
            registration_request(perm_parent_changed_id, &perm_parent_changed_dir),
        )
        .expect("changed-stamp worktree registration must succeed");

    TEST_RUN_READ_DIR_FAILURE_PATH
        .with(|slot| *slot.borrow_mut() = Some(canonical_worktrees_dir.clone()));
    for _ in 0..=TEST_RUN_REGISTERED_DIR_RETRY_LIMIT {
        assert!(scan_with_clock("active"));
    }
    reset_counters();
    assert!(scan_with_clock("active"));
    let (post_changed_reads, post_changed_stats, _) = read_counters();
    assert_eq!(
        post_changed_reads, 0,
        "after changed-stamp parent retry exhaustion, ordinary active ticks must not re-enumerate .git/worktrees"
    );
    assert!(
        post_changed_stats <= 6,
        "after changed-stamp parent retry exhaustion, ordinary active ticks must not fall back to full repository walks, got {post_changed_stats}"
    );
    // Registering a run in an already-known cached sibling worktree while
    // `.git/worktrees` remains unreadable must index the sibling immediately
    // WITHOUT defeating parent backoff on subsequent ordinary active ticks.
    let sibling_review_dir = git_worktrees.join("wt-cold-01").join("review-runs");
    fs::create_dir_all(&sibling_review_dir).unwrap();
    let sibling_reg_id = "test-cold-reg-known-sibling-under-backoff";
    let sibling_reg_dir = write_run(
        &sibling_review_dir,
        sibling_reg_id,
        make_owned_request(&fixture.root),
        Some({
            let mut res = passed_results();
            res["runId"] = json!(sibling_reg_id);
            res
        }),
    );
    fixture
        .state
        .register_test_run(
            &session,
            registration_request(sibling_reg_id, &sibling_reg_dir),
        )
        .expect("known-sibling registration under parent backoff must succeed");
    reset_counters();
    assert!(scan_with_clock("active"));
    let (sibling_reads, sibling_stats, _) = read_counters();
    assert_eq!(
        fixture.summary(sibling_reg_id).state,
        TestRunState::Passed,
        "known-sibling registration must be indexed immediately while parent backoff is active"
    );
    assert!(
        sibling_reads <= 1,
        "known-sibling hint must only enumerate its own review-runs dir, not .git/worktrees, got {sibling_reads}"
    );
    assert!(
        sibling_stats <= 8,
        "known-sibling tick must stay bounded under parent backoff, got {sibling_stats}"
    );
    reset_counters();
    assert!(scan_with_clock("active"));
    let (after_sibling_reads, after_sibling_stats, _) = read_counters();
    assert_eq!(
        after_sibling_reads, 0,
        "known-sibling registration must preserve parent backoff on subsequent ordinary active ticks"
    );
    assert!(
        after_sibling_stats <= 6,
        "subsequent ordinary active ticks after known-sibling registration must stay bounded, got {after_sibling_stats}"
    );
    // Normal 10 s periodic discovery backstop alone (well before the 60 s
    // compacted-audit interval) retries `.git/worktrees` and recovers once the
    // fault clears without any mtime change.
    TEST_RUN_READ_DIR_FAILURE_PATH.with(|slot| *slot.borrow_mut() = None);
    let periodic_now = scan_now + Duration::from_secs(11);
    assert!(
        fixture
            .state
            .refresh_test_runs_from_with_clock("active", &|| periodic_now)
    );
    assert_eq!(
        fixture.summary(perm_parent_changed_id).state,
        TestRunState::Passed,
        "normal discovery backstop must retry .git/worktrees and discover the run after exhaustion once readable"
    );

    // 8b. Equal-stamp variant: `.git/worktrees` mtime equals the last
    // successful settled listing stamp.
    let perm_parent_review_dir = git_worktrees
        .join("wt-perm-parent-fail")
        .join("review-runs");
    fs::create_dir_all(&perm_parent_review_dir).unwrap();
    let perm_parent_reg_id = "test-cold-reg-perm-parent-fail";
    let perm_parent_reg_dir = write_run(
        &perm_parent_review_dir,
        perm_parent_reg_id,
        make_owned_request(&fixture.root),
        Some({
            let mut res = passed_results();
            res["runId"] = json!(perm_parent_reg_id);
            res
        }),
    );
    {
        let current_wt_stamp = test_run_dir_stamp(&canonical_worktrees_dir);
        let mut inner = fixture.state.inner.lock().unwrap();
        let cached_wt = inner
            .test_runs
            .dir_cache
            .worktrees
            .get_mut(&canonical_worktrees_dir)
            .expect(".git/worktrees must be cached");
        cached_wt.stamp = current_wt_stamp;
        cached_wt.settled_when_enumerated = true;
    }
    fixture
        .state
        .register_test_run(
            &session,
            registration_request(perm_parent_reg_id, &perm_parent_reg_dir),
        )
        .expect("new worktree registration must succeed");

    // Prepare an overlapping known-sibling registration (`wt-cold-02`) to land
    // via `TEST_HISTORY_SCAN_READY` after `dirty_probe_dirs` is drained on the
    // final retry attempt of `perm_parent_reg_id`.
    let overlap_sibling_review_dir = git_worktrees.join("wt-cold-02").join("review-runs");
    fs::create_dir_all(&overlap_sibling_review_dir).unwrap();
    let overlap_sibling_id = "test-cold-reg-overlap-known-sibling";
    let overlap_sibling_dir = write_run(
        &overlap_sibling_review_dir,
        overlap_sibling_id,
        make_owned_request(&fixture.root),
        Some({
            let mut res = passed_results();
            res["runId"] = json!(overlap_sibling_id);
            res
        }),
    );

    TEST_RUN_READ_DIR_FAILURE_PATH
        .with(|slot| *slot.borrow_mut() = Some(canonical_worktrees_dir.clone()));
    for attempt in 0..=TEST_RUN_REGISTERED_DIR_RETRY_LIMIT {
        if attempt == TEST_RUN_REGISTERED_DIR_RETRY_LIMIT {
            let state_clone = fixture.state.clone();
            let session_clone = session.clone();
            let dir_clone = overlap_sibling_dir.clone();
            TEST_HISTORY_SCAN_READY.with(|slot| {
                *slot.borrow_mut() = Some(Box::new(move || {
                    state_clone
                        .register_test_run(
                            &session_clone,
                            registration_request(overlap_sibling_id, &dir_clone),
                        )
                        .expect("overlapping known-sibling registration must succeed");
                }));
            });
        }
        assert!(
            fixture
                .state
                .refresh_test_runs_from_with_clock("active", &|| periodic_now)
        );
    }
    // Next active tick discovers the overlapping known sibling immediately
    // without re-enumerating `.git/worktrees`.
    reset_counters();
    assert!(
        fixture
            .state
            .refresh_test_runs_from_with_clock("active", &|| periodic_now)
    );
    let (overlap_reads, overlap_stats, _) = read_counters();
    assert_eq!(
        fixture.summary(overlap_sibling_id).state,
        TestRunState::Passed,
        "overlapping known-sibling registration must be indexed immediately"
    );
    assert!(
        overlap_reads <= 1,
        "overlapping known-sibling tick must only enumerate its own review-runs dir, not .git/worktrees, got {overlap_reads}"
    );
    assert!(
        overlap_stats <= 8,
        "overlapping known-sibling tick must stay bounded under parent backoff, got {overlap_stats}"
    );
    // Subsequent ordinary active tick keeps parent backoff intact (0 reads).
    reset_counters();
    assert!(
        fixture
            .state
            .refresh_test_runs_from_with_clock("active", &|| periodic_now)
    );
    let (post_parent_reads, post_parent_stats, _) = read_counters();
    assert_eq!(
        post_parent_reads, 0,
        "after equal-stamp parent retry exhaustion with overlapping known sibling, ordinary active ticks must not re-enumerate .git/worktrees"
    );
    assert!(
        post_parent_stats <= 6,
        "after equal-stamp parent retry exhaustion with overlapping known sibling, ordinary active ticks must not fall back to full repository walks, got {post_parent_stats}"
    );
    TEST_RUN_READ_DIR_FAILURE_PATH.with(|slot| *slot.borrow_mut() = None);

    // 9. Persisted registration startup retry seed: if a registration restored
    // before the first (`initial`) scan hits a transient `read_dir` failure on
    // its `review-runs` directory during `"initial"`, the startup seed must
    // re-arm the next ordinary idle tick to discover it with unchanged mtime.
    let boot_fixture = RunFixture::new("rescan-startup-seed-retry");
    let boot_session = running_owner(&boot_fixture, "startup-seed-owner");
    let boot_review_dir = boot_fixture
        .root
        .join(".git")
        .join("worktrees")
        .join("wt-boot-retry")
        .join("review-runs");
    fs::create_dir_all(&boot_review_dir).unwrap();
    let canonical_boot_review_dir: PathBuf =
        normalize_user_facing_path(&fs::canonicalize(&boot_review_dir).unwrap())
            .components()
            .collect();
    let boot_reg_id = "test-boot-restored-retry";
    let mut boot_req = full_request(&boot_fixture.root, &test_run_timestamp());
    boot_req["owner"] = json!(boot_session);
    let boot_reg_dir = write_run(
        &boot_review_dir,
        boot_reg_id,
        boot_req,
        Some({
            let mut res = passed_results();
            res["runId"] = json!(boot_reg_id);
            res
        }),
    );
    boot_fixture
        .state
        .register_test_run(
            &boot_session,
            registration_request(boot_reg_id, &boot_reg_dir),
        )
        .expect("persisted boot registration must succeed");
    // Simulate a fresh restart where `test_run_registrations` was loaded from
    // SQLite before the first scan (`scanned_once == false`) with empty
    // process-local tracked-dir hints.
    {
        let mut inner = boot_fixture.state.inner.lock().unwrap();
        inner.test_runs.scanned_once = false;
        inner.test_runs.tracked_dirs = TestRunTrackedDirs::default();
    }
    let boot_now = std::time::Instant::now();
    TEST_RUN_REGISTRATION_DISCOVERY_VISITS.with(|c| c.set(0));
    TEST_RUN_READ_DIR_FAILURE_PATH
        .with(|slot| *slot.borrow_mut() = Some(canonical_boot_review_dir));
    assert!(
        !boot_fixture
            .state
            .refresh_test_runs_from_with_clock("initial", &|| boot_now)
    );
    assert_eq!(
        TEST_RUN_REGISTRATION_DISCOVERY_VISITS.with(|c| c.get()),
        1,
        "startup seed must visit persisted registrations exactly once on the initial scan"
    );
    assert!(
        boot_fixture.state.test_run_entry(boot_reg_id).is_none(),
        "initial scan with transient read_dir fault must leave the restored run unindexed"
    );
    TEST_RUN_READ_DIR_FAILURE_PATH.with(|slot| *slot.borrow_mut() = None);
    assert!(
        boot_fixture.state.test_run_tracked_dirs_changed(),
        "startup retry seed must re-arm the next ordinary idle tick without an mtime change"
    );
    TEST_RUN_REGISTRATION_DISCOVERY_VISITS.with(|c| c.set(0));
    assert!(
        !boot_fixture
            .state
            .refresh_test_runs_from_with_clock("directory-change", &|| boot_now)
    );
    assert_eq!(
        TEST_RUN_REGISTRATION_DISCOVERY_VISITS.with(|c| c.get()),
        0,
        "post-initial scans must not re-walk retained registrations for discovery"
    );
    assert_eq!(
        boot_fixture.summary(boot_reg_id).state,
        TestRunState::Passed,
        "restored persisted registration must be indexed on the next ordinary idle tick after transient fault clears"
    );
}

#[test]
fn passive_cold_worktree_deletion_and_compacted_audit_advance_in_bounded_batches() {
    struct ResetOverrides;
    impl Drop for ResetOverrides {
        fn drop(&mut self) {
            TEST_RUN_DIR_SETTLE_WINDOW_OVERRIDE.with(|slot| slot.set(None));
            TEST_RUN_HOT_REVIEW_DIR_WINDOW_OVERRIDE.with(|slot| slot.set(None));
        }
    }
    let _reset = ResetOverrides;
    TEST_RUN_DIR_SETTLE_WINDOW_OVERRIDE.with(|slot| slot.set(Some(Duration::ZERO)));
    TEST_RUN_HOT_REVIEW_DIR_WINDOW_OVERRIDE.with(|slot| slot.set(Some(Duration::ZERO)));

    let insert_compacted_run = |fixture: &RunFixture, review_dir: &FsPath, run_id: &str| {
        let mut results = passed_results();
        results["runId"] = json!(run_id);
        let run_dir = write_run(
            review_dir,
            run_id,
            full_request(&fixture.root, "2026-10-25T00:00:00Z"),
            Some(results),
        );
        let disk = TestRunDisk::read(&run_dir, None).expect("compacted fixture run");
        let mut inner = fixture.state.inner.lock().unwrap();
        let scanned = TestRunScanned {
            disk: Arc::new(disk),
            state: TestRunState::Passed,
            unknown_reason: None,
            project_id: Some(fixture.project_id.clone()),
        };
        let summary = test_run_minimal_summary(test_run_summary(&inner, &scanned));
        inner.test_run_compacted.insert(
            run_id.to_owned(),
            TestRunCompacted {
                compacted: true,
                request_identity: scanned.disk.request_identity.clone(),
                summary,
                registration: None,
                observations: Vec::new(),
                request_stamp: scanned.disk.request_stamp,
                results_stamp: scanned.disk.results_stamp,
                reason: "Compacted batch test fixture.".to_owned(),
                artifact_conflict: false,
                artifact_unavailable: false,
            },
        );
        inner
            .test_runs
            .compactions_durable
            .insert(run_id.to_owned());
        run_dir
    };

    // Part A: Passive background sweep of cold linked worktrees detects
    // artifact-directory deletions (both whole `review-runs` removal and
    // individual compacted + indexed run directory removal) in bounded
    // round-robin batches while another run stays active — without any
    // `directory-change` / `wait-forced` full scan and with the 60 s compacted
    // audit not due.
    let del_fixture = RunFixture::new("passive-cold-deletion-batches");
    let git_worktrees = del_fixture.root.join(".git").join("worktrees");
    fs::create_dir_all(&git_worktrees).unwrap();
    let cold_count = TEST_RUN_COLD_DIR_SWEEP_BATCH + 2;
    for idx in 0..cold_count {
        fs::create_dir_all(
            git_worktrees
                .join(format!("wt-{idx:02}"))
                .join("review-runs"),
        )
        .unwrap();
    }
    let wt32_review_dir = git_worktrees
        .join(format!("wt-{:02}", TEST_RUN_COLD_DIR_SWEEP_BATCH))
        .join("review-runs");
    let wt33_review_dir = git_worktrees
        .join(format!("wt-{:02}", TEST_RUN_COLD_DIR_SWEEP_BATCH + 1))
        .join("review-runs");
    let wt32_compacted_id = "test-cold-del-wt32-compacted";
    let wt33_compacted_id = "test-cold-del-wt33-compacted";
    let wt33_terminal_id = "test-cold-del-wt33-terminal";
    let _wt32_compacted_dir =
        insert_compacted_run(&del_fixture, &wt32_review_dir, wt32_compacted_id);
    let wt33_compacted_dir =
        insert_compacted_run(&del_fixture, &wt33_review_dir, wt33_compacted_id);
    let mut wt33_term_results = passed_results();
    wt33_term_results["runId"] = json!(wt33_terminal_id);
    let wt33_terminal_dir = write_run(
        &wt33_review_dir,
        wt33_terminal_id,
        full_request(&del_fixture.root, &test_run_timestamp()),
        Some(wt33_term_results),
    );
    // Keep one live running test in a separate active worktree so subsequent
    // background ticks run on the passive `"active"` path.
    let active_review_dir = git_worktrees.join("wt-active").join("review-runs");
    fs::create_dir_all(&active_review_dir).unwrap();
    let live_run_id = "test-cold-del-live-active";
    let mut live_results = json!({
        "runId": live_run_id,
        "status": "running",
        "currentStage": "tests",
        "pid": std::process::id(),
        "stages": []
    });
    live_results["updatedAt"] = json!(test_run_timestamp());
    let _live_dir = write_run(
        &active_review_dir,
        live_run_id,
        full_request(&del_fixture.root, &test_run_timestamp()),
        Some(live_results),
    );

    let t0 = std::time::Instant::now();
    assert!(
        del_fixture
            .state
            .refresh_test_runs_from_with_clock("initial", &|| t0),
        "live active run must keep scanner active"
    );
    assert_eq!(
        del_fixture.summary(wt33_terminal_id).state,
        TestRunState::Passed
    );
    assert!(
        !del_fixture.state.inner.lock().unwrap().test_run_compacted[wt32_compacted_id]
            .artifact_unavailable
    );
    assert!(
        !del_fixture.state.inner.lock().unwrap().test_run_compacted[wt33_compacted_id]
            .artifact_unavailable
    );

    // Delete the entire `review-runs` directory in cold worktree #32 and both
    // run directories inside cold worktree #33 (both in cold batch 2).
    let canonical_wt33_review_dir =
        normalize_user_facing_path(&fs::canonicalize(&wt33_review_dir).unwrap());
    fs::remove_dir_all(&wt32_review_dir).unwrap();
    fs::remove_dir_all(&wt33_compacted_dir).unwrap();
    fs::remove_dir_all(&wt33_terminal_dir).unwrap();
    // Avoid coarse filesystem timestamp aliasing on wt-33/review-runs without
    // sleeping: if disk mtime matches the cached stamp from initial setup,
    // backdate the cached stamp to model a normal directory mutation.
    {
        let disk_stamp = test_run_dir_stamp(&canonical_wt33_review_dir);
        let mut inner = del_fixture.state.inner.lock().unwrap();
        if let Some(cached) = inner
            .test_runs
            .dir_cache
            .review_dirs
            .get_mut(&canonical_wt33_review_dir)
        {
            if cached.stamp == disk_stamp {
                cached.stamp =
                    disk_stamp.and_then(|stamp| stamp.checked_sub(Duration::from_secs(2)));
            }
        }
    }

    // Ordinary active tick (t0 + 2 s): no periodic sweep due, 0 dir reads.
    TEST_RUN_DIR_ENUMERATIONS.with(|c| c.set(0));
    TEST_RUN_DIR_STATS.with(|c| c.set(0));
    let t_active = t0 + Duration::from_secs(2);
    assert!(
        del_fixture
            .state
            .refresh_test_runs_from_with_clock("active", &|| t_active)
    );
    assert_eq!(TEST_RUN_DIR_ENUMERATIONS.with(|c| c.get()), 0);
    assert!(TEST_RUN_DIR_STATS.with(|c| c.get()) <= 6);
    assert!(
        !del_fixture.state.inner.lock().unwrap().test_run_compacted[wt32_compacted_id]
            .artifact_unavailable
    );
    assert!(
        !del_fixture.state.inner.lock().unwrap().test_run_compacted[wt33_compacted_id]
            .artifact_unavailable
    );
    assert_eq!(
        del_fixture.summary(wt33_terminal_id).state,
        TestRunState::Passed
    );

    // Passive periodic sweep #1 (t0 + 10 s, audit_compacted_due == false):
    // sweeps only cold batch 1 (`wt-00`..`wt-31`), leaving batch 2 untouched.
    TEST_RUN_DIR_STATS.with(|c| c.set(0));
    let t_sweep_1 = t0 + TEST_RUN_IDLE_RESCAN_INTERVAL;
    assert!(
        del_fixture
            .state
            .refresh_test_runs_from_with_clock("active", &|| t_sweep_1)
    );
    let sweep_1_dir_stats = TEST_RUN_DIR_STATS.with(|c| c.get());
    assert!(
        (TEST_RUN_COLD_DIR_SWEEP_BATCH..=TEST_RUN_COLD_DIR_SWEEP_BATCH + 6)
            .contains(&sweep_1_dir_stats),
        "passive sweep #1 must probe one bounded cold batch, got {sweep_1_dir_stats}"
    );
    assert!(
        !del_fixture.state.inner.lock().unwrap().test_run_compacted[wt32_compacted_id]
            .artifact_unavailable,
        "wt-32 is in batch 2 and must not be scanned during batch 1"
    );
    assert!(
        !del_fixture.state.inner.lock().unwrap().test_run_compacted[wt33_compacted_id]
            .artifact_unavailable,
        "wt-33 is in batch 2 and must not be scanned during batch 1"
    );
    assert_eq!(
        del_fixture.summary(wt33_terminal_id).state,
        TestRunState::Passed,
        "wt-33 indexed run must remain cached until batch 2 visits wt-33"
    );

    // Passive periodic sweep #2 (t0 + 20 s, still audit_compacted_due == false):
    // advances the cold sweep cursor to batch 2 (`wt-32`, `wt-33`) and detects
    // all three cold-worktree artifact-directory deletions passively.
    TEST_RUN_DIR_STATS.with(|c| c.set(0));
    let t_sweep_2 = t0 + TEST_RUN_IDLE_RESCAN_INTERVAL * 2;
    assert!(
        del_fixture
            .state
            .refresh_test_runs_from_with_clock("active", &|| t_sweep_2)
    );
    let sweep_2_dir_stats = TEST_RUN_DIR_STATS.with(|c| c.get());
    assert!(
        (TEST_RUN_COLD_DIR_SWEEP_BATCH..=TEST_RUN_COLD_DIR_SWEEP_BATCH + 6)
            .contains(&sweep_2_dir_stats),
        "passive sweep #2 must probe one bounded cold batch, got {sweep_2_dir_stats}"
    );
    assert!(
        del_fixture.state.inner.lock().unwrap().test_run_compacted[wt32_compacted_id]
            .artifact_unavailable,
        "passive cold batch #2 must detect whole cold review-runs deletion"
    );
    assert!(
        del_fixture.state.inner.lock().unwrap().test_run_compacted[wt33_compacted_id]
            .artifact_unavailable,
        "passive cold batch #2 must detect compacted run directory deletion"
    );
    assert!(
        del_fixture.state.test_run_entry(wt33_terminal_id).is_none(),
        "passive cold batch #2 must drop deleted non-compacted run directory from live index"
    );

    // Part B: Periodic compacted-artifact integrity audit advances across
    // bounded round-robin batches (`TEST_RUN_COMPACTED_AUDIT_BATCH = 64`)
    // across consecutive ticks without a full scan or parent directory change.
    let audit_fixture = RunFixture::new("compacted-audit-round-robin-batches");
    let total_compacted = TEST_RUN_COMPACTED_AUDIT_BATCH + 2;
    let main_runs_dir = audit_fixture.runs_dir();
    let mut run_dirs_by_id = HashMap::new();
    for idx in 0..total_compacted {
        let run_id = format!("test-audit-batch-{idx:03}");
        let run_dir = insert_compacted_run(&audit_fixture, &main_runs_dir, &run_id);
        run_dirs_by_id.insert(run_id, run_dir);
    }

    let audit_t0 = std::time::Instant::now();
    assert!(
        !audit_fixture
            .state
            .refresh_test_runs_from_with_clock("initial", &|| audit_t0)
    );
    let (audit_keys, batch1_id, batch2_tamper_id, batch2_loss_id, batch3_tamper_id) = {
        let inner = audit_fixture.state.inner.lock().unwrap();
        let cache = &inner.test_runs.compacted_targets_cache;
        let keys: Vec<String> = cache.audit_order.iter().cloned().collect();
        assert_eq!(keys.len(), total_compacted);
        assert_eq!(
            cache.audit_cursor, None,
            "initial forced scan must leave periodic audit_cursor unset"
        );
        let id_at = |idx: usize| cache.targets[&keys[idx]].run_id.clone();
        (
            keys.clone(),
            id_at(0),
            id_at(TEST_RUN_COMPACTED_AUDIT_BATCH),
            id_at(TEST_RUN_COMPACTED_AUDIT_BATCH + 1),
            id_at(TEST_RUN_COMPACTED_AUDIT_BATCH - 1),
        )
    };

    let tamper_results_in_place = |run_id: &str, marker: &str| {
        let run_dir = &run_dirs_by_id[run_id];
        let mut tampered = passed_results();
        tampered["runId"] = json!(run_id);
        tampered["error"] = json!(marker);
        fs::write(run_dir.join("results.json"), tampered.to_string()).unwrap();
    };
    // Mutate batch 1 [0] and batch 2 [64, 65] in-place without changing the
    // parent `review-runs` directory entries or stamp.
    tamper_results_in_place(&batch1_id, "tampered-in-batch-1");
    tamper_results_in_place(&batch2_tamper_id, "tampered-in-batch-2");
    fs::remove_file(run_dirs_by_id[&batch2_loss_id].join("results.json")).unwrap();
    let canonical_main_runs_dir =
        normalize_user_facing_path(&fs::canonicalize(&main_runs_dir).unwrap());
    assert_eq!(
        audit_fixture
            .state
            .inner
            .lock()
            .unwrap()
            .test_runs
            .dir_cache
            .review_dirs
            .get(&canonical_main_runs_dir)
            .and_then(|cached| cached.stamp),
        test_run_dir_stamp(&canonical_main_runs_dir),
        "in-place artifact mutations must leave parent review-runs dir stamp unchanged"
    );

    // Audit tick #1 (t0 + 60 s): audits `[0..64)`, catches batch1_id, leaves
    // batch2 entries untouched, and persists `audit_cursor == 64` across the
    // metadata update.
    TEST_RUN_FILE_STATS.with(|c| c.set(0));
    let audit_t1 = audit_t0 + TEST_RUN_COMPACTED_AUDIT_INTERVAL;
    assert!(
        !audit_fixture
            .state
            .refresh_test_runs_from_with_clock("idle-backstop", &|| audit_t1)
    );
    let tick1_file_stats = TEST_RUN_FILE_STATS.with(|c| c.get());
    assert!(
        (TEST_RUN_COMPACTED_AUDIT_BATCH * 2..=TEST_RUN_COMPACTED_AUDIT_BATCH * 2 + 4)
            .contains(&tick1_file_stats),
        "audit tick #1 must stat one bounded 64-run batch, got {tick1_file_stats}"
    );
    {
        let inner = audit_fixture.state.inner.lock().unwrap();
        assert!(
            inner.test_run_compacted[&batch1_id].artifact_conflict,
            "audit tick #1 must detect in-place tamper in batch 1"
        );
        assert!(
            !inner.test_run_compacted[&batch2_tamper_id].artifact_conflict,
            "audit tick #1 must not audit batch 2 entry beyond the 64-run cap"
        );
        assert!(
            !inner.test_run_compacted[&batch2_loss_id].artifact_unavailable,
            "audit tick #1 must not audit batch 2 missing-file entry beyond the 64-run cap"
        );
        assert_eq!(
            inner
                .test_runs
                .compacted_targets_cache
                .audit_cursor
                .as_deref(),
            Some(audit_keys[TEST_RUN_COMPACTED_AUDIT_BATCH - 1].as_str()),
            "audit_cursor must advance to key 63 and persist across conflict metadata updates"
        );
    }

    // Ordinary non-audit tick (t0 + 62 s): 0 file stats, cursor stays at key 63.
    TEST_RUN_FILE_STATS.with(|c| c.set(0));
    assert!(
        !audit_fixture
            .state
            .refresh_test_runs_from_with_clock("idle-backstop", &|| {
                audit_t1 + Duration::from_secs(2)
            })
    );
    assert_eq!(TEST_RUN_FILE_STATS.with(|c| c.get()), 0);
    assert_eq!(
        audit_fixture
            .state
            .inner
            .lock()
            .unwrap()
            .test_runs
            .compacted_targets_cache
            .audit_cursor
            .as_deref(),
        Some(audit_keys[TEST_RUN_COMPACTED_AUDIT_BATCH - 1].as_str())
    );

    // Tamper index 63 after tick #1: tick #2 covers `[64, 65, 0..62)` and
    // stops right before 63, so index 63 must wait for tick #3.
    tamper_results_in_place(&batch3_tamper_id, "tampered-for-tick-3");

    // Audit tick #2 (t0 + 120 s): advances from cursor 64 through `[64, 65, 0..62)`,
    // catches both batch 2 mutations, leaves index 63 untouched, and sets cursor = 62.
    TEST_RUN_FILE_STATS.with(|c| c.set(0));
    let audit_t2 = audit_t0 + TEST_RUN_COMPACTED_AUDIT_INTERVAL * 2;
    assert!(
        !audit_fixture
            .state
            .refresh_test_runs_from_with_clock("idle-backstop", &|| audit_t2)
    );
    let tick2_file_stats = TEST_RUN_FILE_STATS.with(|c| c.get());
    assert!(
        (TEST_RUN_COMPACTED_AUDIT_BATCH * 2..=TEST_RUN_COMPACTED_AUDIT_BATCH * 2 + 4)
            .contains(&tick2_file_stats),
        "audit tick #2 must stat one bounded 64-run batch, got {tick2_file_stats}"
    );
    {
        let inner = audit_fixture.state.inner.lock().unwrap();
        assert!(
            inner.test_run_compacted[&batch2_tamper_id].artifact_conflict,
            "audit tick #2 must detect in-place tamper in batch 2"
        );
        assert!(
            inner.test_run_compacted[&batch2_loss_id].artifact_unavailable,
            "audit tick #2 must detect missing results.json in batch 2"
        );
        assert!(
            !inner.test_run_compacted[&batch3_tamper_id].artifact_conflict,
            "audit tick #2 must stop after 64 entries before reaching index 63"
        );
        assert_eq!(
            inner
                .test_runs
                .compacted_targets_cache
                .audit_cursor
                .as_deref(),
            Some(audit_keys[((TEST_RUN_COMPACTED_AUDIT_BATCH * 2) % total_compacted) - 1].as_str()),
            "audit_cursor must wrap cleanly to key 61 after tick #2"
        );
    }

    // Audit tick #3 (t0 + 180 s): continues from cursor 62, reaches index 63,
    // catches the wrapped batch tamper, and advances cursor to 60.
    TEST_RUN_FILE_STATS.with(|c| c.set(0));
    let audit_t3 = audit_t0 + TEST_RUN_COMPACTED_AUDIT_INTERVAL * 3;
    assert!(
        !audit_fixture
            .state
            .refresh_test_runs_from_with_clock("idle-backstop", &|| audit_t3)
    );
    let tick3_file_stats = TEST_RUN_FILE_STATS.with(|c| c.get());
    assert!(
        (TEST_RUN_COMPACTED_AUDIT_BATCH * 2..=TEST_RUN_COMPACTED_AUDIT_BATCH * 2 + 4)
            .contains(&tick3_file_stats),
        "audit tick #3 must stat one bounded 64-run batch, got {tick3_file_stats}"
    );
    {
        let inner = audit_fixture.state.inner.lock().unwrap();
        assert!(
            inner.test_run_compacted[&batch3_tamper_id].artifact_conflict,
            "audit tick #3 must detect wrapped tamper at index 63"
        );
        assert_eq!(
            inner
                .test_runs
                .compacted_targets_cache
                .audit_cursor
                .as_deref(),
            Some(audit_keys[((TEST_RUN_COMPACTED_AUDIT_BATCH * 3) % total_compacted) - 1].as_str()),
            "audit_cursor must advance to key 59 after tick #3"
        );
    }
}

#[test]
fn steady_state_rescan_bounds_work_against_historical_sessions_worktrees_and_terminal_runs() {
    struct ScanHooksGuard;
    impl Drop for ScanHooksGuard {
        fn drop(&mut self) {
            TEST_RUN_DIR_SETTLE_WINDOW_OVERRIDE.with(|slot| slot.set(None));
            TEST_RUN_HOT_REVIEW_DIR_WINDOW_OVERRIDE.with(|slot| slot.set(None));
            TEST_RUN_TERMINAL_REVALIDATION_BATCH_OVERRIDE.with(|slot| slot.set(None));
        }
    }
    let _guard = ScanHooksGuard;
    TEST_RUN_DIR_SETTLE_WINDOW_OVERRIDE.with(|slot| slot.set(Some(Duration::ZERO)));
    TEST_RUN_HOT_REVIEW_DIR_WINDOW_OVERRIDE.with(|slot| slot.set(Some(Duration::ZERO)));
    TEST_RUN_TERMINAL_REVALIDATION_BATCH_OVERRIDE.with(|slot| slot.set(Some(2)));

    let create_linked_worktree = |fixture: &RunFixture, name: &str| -> (PathBuf, PathBuf) {
        let wt_dir = fixture.root.join(".tmp").join(name);
        let admin_dir = fixture.root.join(".git").join("worktrees").join(name);
        let review_dir = admin_dir.join("review-runs");
        fs::create_dir_all(&wt_dir).unwrap();
        fs::create_dir_all(&review_dir).unwrap();
        fs::write(
            wt_dir.join(".git"),
            format!("gitdir: {}\n", admin_dir.display()),
        )
        .unwrap();
        (wt_dir, review_dir)
    };

    let make_observed_opening = |wt_dir: &FsPath, idx: usize| -> EngramRuntimeObservedTurn {
        let mut trace = EngramRuntimeObservedTurn::started(format!("hist-turn-{idx}"), 1);
        trace.opening_root = Some(EngramRuntimeOpeningRoot {
            store: EngramAuthorityStoreKey {
                database_path: PathBuf::from("store"),
                project_id: "proj".to_owned(),
            },
            binding: EngramControlWorkBinding {
                root_execution_id: format!("exec-{idx}"),
                work_id: format!("w-{idx}"),
                run_id: format!("run-{idx}"),
                work_revision: 1,
                claim_id: format!("c-{idx}"),
                claim_fence: 1,
            },
            provenance: EngramRootCapture::Unconfirmed,
            source_root: Some(EngramTurnSourceRoot {
                root: wt_dir.to_string_lossy().into_owned(),
                common_dir_key: "common".to_owned(),
                short_ref: format!("w-{idx}"),
                claim_id: format!("c-{idx}"),
                generation: 10 + idx as u64,
                sealed_revision: None,
                sealed_source_id: None,
            }),
        });
        trace
    };
    let make_ended_carried = |wt_dir: &FsPath, idx: usize| -> EngramCarriedCheck {
        let binding = EngramControlWorkBinding {
            root_execution_id: format!("exec-{idx}"),
            work_id: format!("w-{idx}"),
            run_id: format!("run-{idx}"),
            work_revision: 1,
            claim_id: format!("c-{idx}"),
            claim_fence: 1,
        };
        let mut ended_carried = engram_new_carried_check(
            &binding,
            10 + idx as u64,
            EngramTurnCheck {
                host_turn_ref: format!("turn-{idx}"),
                key: format!("key-{idx}"),
                sequence: 1,
                command: EngramCheckCommand {
                    kind: EngramVerificationKind::Test,
                    normalized: "node scripts/test-launcher.mjs full".to_owned(),
                    simple: true,
                    program: "node".to_owned(),
                    argv: vec![
                        "node".to_owned(),
                        "scripts/test-launcher.mjs".to_owned(),
                        "full".to_owned(),
                    ],
                    literal_pipe: false,
                    dialect: EngramShellDialect::Unknown,
                    directory: None,
                },
                declared: None,
                target: EngramCheckTarget {
                    root: wt_dir.to_path_buf(),
                    directory: wt_dir.to_path_buf(),
                    common_dir_key: None,
                },
                toolchain: Arc::default(),
                started_at: test_run_timestamp(),
                sandbox: None,
                start_basis: Arc::default(),
                overlapped: false,
                overlap_cause: None,
                fenced_by_outstanding: None,
                runtime_output_cut: false,
                end: None,
                ended_at: None,
                keyed_by_line: false,
            },
            None,
        );
        ended_carried.terminal_digest = Some("already-settled-digest".to_owned());
        ended_carried
    };

    // Minimal boundary fixture crossing revalidation cap 2: 2 idle historical
    // sessions/worktrees + 3 settled uncompacted terminal runs + 1 active run.
    let fixture = RunFixture::new("bounded-history-s2-r3");
    let active_owner = running_owner(&fixture, "active-owner");
    // Keep active_owner idle first so we measure pure historical-idle session cost.
    {
        let mut inner = fixture.state.inner.lock().unwrap();
        let idx = inner.find_session_index(&active_owner).unwrap();
        inner.sessions[idx].session.status = SessionStatus::Idle;
    }

    for idx in 0..2 {
        let (wt_dir, _review_dir) = create_linked_worktree(&fixture, &format!("hist-wt-{idx:02}"));
        let mut inner = fixture.state.inner.lock().unwrap();
        let created = inner.create_session(
            Agent::Codex,
            Some(format!("Historical Idle {idx}")),
            wt_dir.to_string_lossy().into_owned(),
            Some(fixture.project_id.clone()),
            None,
        );
        let session_idx = inner.find_session_index(&created.session.id).unwrap();
        inner.sessions[session_idx].session.status = SessionStatus::Idle;
        // Populate an idle `observed_source_root` AND a settled/ended carried check.
        inner.sessions[session_idx].engram.unadmitted_active_turn =
            Some(make_observed_opening(&wt_dir, idx));
        inner.sessions[session_idx]
            .engram
            .carried_checks
            .push(make_ended_carried(&wt_dir, idx));
    }

    // Write 3 uncompacted terminal runs in main review-runs (3 > cap 2 proves
    // the 3rd settled run is deferred on periodic sweeps).
    let main_runs = fixture.runs_dir();
    for idx in 0..3 {
        let run_id = format!("test-settled-uncompacted-{idx:02}");
        let mut req = full_request(&fixture.root, &test_run_timestamp());
        req["owner"] = json!(active_owner);
        let mut res = passed_results();
        res["runId"] = json!(run_id);
        write_run(&main_runs, &run_id, req, Some(res));
    }

    // One genuinely running run keeps steady-state active ticks active.
    let live_id = "test-live-active-bounded";
    let mut live_req = full_request(&fixture.root, &test_run_timestamp());
    live_req["owner"] = json!(active_owner);
    let mut live_res = running_results(Some(std::process::id()));
    live_res["runId"] = json!(live_id);
    write_run(&main_runs, live_id, live_req, Some(live_res));

    let t0 = std::time::Instant::now();
    assert!(
        fixture
            .state
            .refresh_test_runs_from_with_clock("initial", &|| t0)
    );
    // Warm once so `hot_session_workdirs_cache` and `last_commit_stamps` are settled.
    assert!(
        fixture
            .state
            .refresh_test_runs_from_with_clock("active", &|| t0 + Duration::from_secs(2))
    );

    let reset = || {
        TEST_RUN_SESSION_WORKDIRS_SCANNED.with(|c| c.set(0));
        TEST_RUN_WORKDIR_DOT_GIT_STATS.with(|c| c.set(0));
        TEST_RUN_DIR_STATS.with(|c| c.set(0));
        TEST_RUN_FILE_STATS.with(|c| c.set(0));
        TEST_RUN_PATH_NORMALIZATIONS.with(|c| c.set(0));
        TEST_RUN_SCANNED_EVALUATIONS.with(|c| c.set(0));
        TEST_RUN_PROJECTION_BUILDS.with(|c| c.set(0));
        TEST_RUN_PROJECTION_SKIPPED_FAST.with(|c| c.set(0));
        TEST_PROJECTION_SESSION_SCANS.with(|c| c.set(0));
    };
    let snapshot = || {
        (
            TEST_RUN_SESSION_WORKDIRS_SCANNED.with(|c| c.get()),
            TEST_RUN_WORKDIR_DOT_GIT_STATS.with(|c| c.get()),
            TEST_RUN_DIR_STATS.with(|c| c.get()),
            TEST_RUN_FILE_STATS.with(|c| c.get()),
            TEST_RUN_PATH_NORMALIZATIONS.with(|c| c.get()),
            TEST_RUN_SCANNED_EVALUATIONS.with(|c| c.get()),
            TEST_RUN_PROJECTION_BUILDS.with(|c| c.get()),
            TEST_RUN_PROJECTION_SKIPPED_FAST.with(|c| c.get()),
            TEST_PROJECTION_SESSION_SCANS.with(|c| c.get()),
        )
    };

    // 1. Steady-state 2 s active tick: strictly O(1) independent of historical
    // idle sessions, historical worktrees, and settled uncompacted terminal runs.
    reset();
    assert!(
        fixture
            .state
            .refresh_test_runs_from_with_clock("active", &|| t0 + Duration::from_secs(4))
    );
    let active_tick = snapshot();
    assert_eq!(active_tick.0, 0, "0 sessions scanned on unchanged tick");
    assert_eq!(
        active_tick.1, 0,
        "0 .git stats for idle historical sessions"
    );
    assert_eq!(
        active_tick.3, 2,
        "only the 1 active run's request+results are statted"
    );
    assert_eq!(
        active_tick.5, 1,
        "only the 1 active run is evaluated in memory"
    );
    assert_eq!(
        active_tick.6, 0,
        "projection is skipped on unchanged steady-state tick"
    );
    assert_eq!(active_tick.7, 1, "fast commit path must fire");
    assert_eq!(active_tick.8, 0, "0 projection session scans");

    // Hot-dir count in tracked_dirs must exclude idle historical sessions' worktrees.
    let hot_dirs_len = fixture
        .state
        .inner
        .lock()
        .unwrap()
        .test_runs
        .tracked_dirs
        .hot_dirs
        .len();
    assert!(
        hot_dirs_len <= 2,
        "hot_dirs should only contain .git/worktrees + main review-runs, got {hot_dirs_len}"
    );

    // 2. Due 10 s periodic sweep tick: bounded file stats and in-memory
    // evaluations (1 active + 2 rotating settled runs = 3 evaluations, 6 file
    // stats, deferring the 3rd settled run).
    reset();
    assert!(
        fixture
            .state
            .refresh_test_runs_from_with_clock("active", &|| {
                t0 + TEST_RUN_IDLE_RESCAN_INTERVAL + Duration::from_secs(1)
            })
    );
    let periodic_tick = snapshot();
    assert_eq!(
        periodic_tick.0, 0,
        "periodic sweep must reuse cached hot session workdirs"
    );
    assert_eq!(
        periodic_tick.1, 0,
        "periodic sweep must not stat idle historical session .git files"
    );
    assert_eq!(
        periodic_tick.3, 6,
        "1 active run (2 stats) + 2 rotating settled runs (4 stats) = 6 file stats (3rd settled run deferred)"
    );
    assert_eq!(
        periodic_tick.5, 3,
        "1 active run + 2 rotating settled runs = 3 evaluations (3rd settled run deferred)"
    );
    assert_eq!(
        periodic_tick.6, 0,
        "unchanged rotating revalidation must still skip full projection"
    );

    // Verify a genuinely active session DOES keep its linked worktree hot, and
    // drops out of `hot_dirs` once it becomes idle again.
    let live_fixture = RunFixture::new("live-session-hot-toggle");
    let (live_wt, live_review_dir) = create_linked_worktree(&live_fixture, "wt-live-toggle");
    let live_session_id = {
        let mut inner = live_fixture.state.inner.lock().unwrap();
        let created = inner.create_session(
            Agent::Codex,
            Some("Live Session".to_owned()),
            live_wt.to_string_lossy().into_owned(),
            Some(live_fixture.project_id.clone()),
            None,
        );
        let idx = inner.find_session_index(&created.session.id).unwrap();
        inner.sessions[idx].session.status = SessionStatus::Active;
        created.session.id
    };
    let t0 = std::time::Instant::now();
    TEST_RUN_WORKDIR_DOT_GIT_STATS.with(|c| c.set(0));
    live_fixture
        .state
        .refresh_test_runs_from_with_clock("initial", &|| t0);
    assert_eq!(
        TEST_RUN_WORKDIR_DOT_GIT_STATS.with(|c| c.get()),
        1,
        "active session worktree must be resolved as hot"
    );
    let canonical_live_review: PathBuf =
        normalize_user_facing_path(&fs::canonicalize(&live_review_dir).unwrap())
            .components()
            .collect();
    assert!(
        live_fixture
            .state
            .inner
            .lock()
            .unwrap()
            .test_runs
            .tracked_dirs
            .hot_dirs
            .contains_key(&canonical_live_review),
        "active session linked worktree review-runs must be in hot_dirs"
    );
    {
        let mut inner = live_fixture.state.inner.lock().unwrap();
        let idx = inner.find_session_index(&live_session_id).unwrap();
        inner.sessions[idx].session.status = SessionStatus::Idle;
        inner.sessions[idx].engram.unadmitted_active_turn =
            Some(make_observed_opening(&live_wt, 99));
    }
    TEST_RUN_WORKDIR_DOT_GIT_STATS.with(|c| c.set(0));
    live_fixture
        .state
        .refresh_test_runs_from_with_clock("active", &|| t0 + Duration::from_secs(2));
    assert_eq!(
        TEST_RUN_WORKDIR_DOT_GIT_STATS.with(|c| c.get()),
        0,
        "once idle, session with only observed_source_root must stop statting .git"
    );
    assert!(
        !live_fixture
            .state
            .inner
            .lock()
            .unwrap()
            .test_runs
            .tracked_dirs
            .hot_dirs
            .contains_key(&canonical_live_review),
        "once idle, linked worktree review-runs must leave hot_dirs"
    );

    // An idle session with an actively polling carried check keeps its worktree
    // hot until that carried check settles or expires.
    {
        let mut inner = live_fixture.state.inner.lock().unwrap();
        let idx = inner.find_session_index(&live_session_id).unwrap();
        let mut polling_carried = make_ended_carried(&live_wt, 100);
        polling_carried.terminal_digest = None;
        inner.sessions[idx]
            .engram
            .carried_checks
            .push(polling_carried);
    }
    TEST_RUN_WORKDIR_DOT_GIT_STATS.with(|c| c.set(0));
    live_fixture
        .state
        .refresh_test_runs_from_with_clock("active", &|| t0 + Duration::from_secs(4));
    assert_eq!(
        TEST_RUN_WORKDIR_DOT_GIT_STATS.with(|c| c.get()),
        1,
        "polling carried check must keep its worktree hot even while the session is idle"
    );
    assert!(
        live_fixture
            .state
            .inner
            .lock()
            .unwrap()
            .test_runs
            .tracked_dirs
            .hot_dirs
            .contains_key(&canonical_live_review),
        "polling carried check worktree must be in hot_dirs"
    );
    {
        let mut inner = live_fixture.state.inner.lock().unwrap();
        let idx = inner.find_session_index(&live_session_id).unwrap();
        inner.sessions[idx].engram.carried_checks[0].terminal_digest =
            Some("settled-now".to_owned());
    }
    TEST_RUN_WORKDIR_DOT_GIT_STATS.with(|c| c.set(0));
    live_fixture
        .state
        .refresh_test_runs_from_with_clock("active", &|| t0 + Duration::from_secs(6));
    assert_eq!(
        TEST_RUN_WORKDIR_DOT_GIT_STATS.with(|c| c.get()),
        0,
        "once the carried check settles, the idle session worktree must stop statting .git"
    );
    assert!(
        !live_fixture
            .state
            .inner
            .lock()
            .unwrap()
            .test_runs
            .tracked_dirs
            .hot_dirs
            .contains_key(&canonical_live_review),
        "once the carried check settles, its worktree must leave hot_dirs"
    );
}

#[test]
fn rotating_terminal_revalidation_catches_in_place_edits_deletions_and_wraparound() {
    struct RevalHooksGuard;
    impl Drop for RevalHooksGuard {
        fn drop(&mut self) {
            TEST_RUN_DIR_SETTLE_WINDOW_OVERRIDE.with(|slot| slot.set(None));
            TEST_RUN_HOT_REVIEW_DIR_WINDOW_OVERRIDE.with(|slot| slot.set(None));
            TEST_RUN_TERMINAL_REVALIDATION_BATCH_OVERRIDE.with(|slot| slot.set(None));
        }
    }
    let _guard = RevalHooksGuard;
    TEST_RUN_DIR_SETTLE_WINDOW_OVERRIDE.with(|slot| slot.set(Some(Duration::ZERO)));
    TEST_RUN_HOT_REVIEW_DIR_WINDOW_OVERRIDE.with(|slot| slot.set(Some(Duration::ZERO)));
    TEST_RUN_TERMINAL_REVALIDATION_BATCH_OVERRIDE.with(|slot| slot.set(Some(2)));

    let fixture = RunFixture::new("rotating-uncompacted-reval");
    let main_runs = fixture.runs_dir();
    let cold_runs = fixture
        .root
        .join(".git")
        .join("worktrees")
        .join("wt-reval-cold")
        .join("review-runs");
    fs::create_dir_all(&cold_runs).unwrap();

    // 3 settled runs in main review-runs + 2 settled runs in cold worktree = 5 settled runs.
    let ids_and_parents = [
        ("test-reval-0", &main_runs),
        ("test-reval-1", &main_runs),
        ("test-reval-2", &main_runs),
        ("test-reval-3", &cold_runs),
        ("test-reval-4", &cold_runs),
    ];
    let mut dirs_by_id = HashMap::new();
    for (run_id, parent) in ids_and_parents {
        let mut res = passed_results();
        res["runId"] = json!(run_id);
        let dir = write_run(
            parent,
            run_id,
            full_request(&fixture.root, &test_run_timestamp()),
            Some(res),
        );
        dirs_by_id.insert(run_id.to_owned(), dir);
    }

    let t0 = std::time::Instant::now();
    assert!(
        !fixture
            .state
            .refresh_test_runs_from_with_clock("initial", &|| t0)
    );
    // Read settled run directories in canonical BTreeSet sorted order.
    let ordered_ids: Vec<String> = {
        let inner = fixture.state.inner.lock().unwrap();
        inner
            .test_runs
            .incremental_scan
            .settled_dirs
            .iter()
            .map(|dir| {
                inner.test_runs.incremental_scan.entries_by_dir[dir]
                    .scanned
                    .disk
                    .run_id
                    .clone()
            })
            .collect()
    };
    assert_eq!(ordered_ids.len(), 5);

    // Mutate slot 0 (in-place edit to Failed), slot 2 (in-place edit to Failed),
    // and delete slot 4's `results.json` without changing parent dir stamps.
    let edit_to_failed = |run_id: &str| {
        let mut failed = passed_results();
        failed["runId"] = json!(run_id);
        failed["state"] = json!("failed");
        failed["exitCode"] = json!(1);
        failed["error"] = json!("in-place tamper");
        fs::write(dirs_by_id[run_id].join("results.json"), failed.to_string()).unwrap();
    };
    edit_to_failed(&ordered_ids[0]);
    edit_to_failed(&ordered_ids[2]);
    fs::remove_file(dirs_by_id[&ordered_ids[4]].join("results.json")).unwrap();

    // Ordinary non-periodic tick (t0 + 2 s): 0 file stats, none of the in-place
    // mutations are re-read yet because parent mtimes did not change.
    TEST_RUN_FILE_STATS.with(|c| c.set(0));
    fixture
        .state
        .refresh_test_runs_from_with_clock("active", &|| t0 + Duration::from_secs(2));
    assert_eq!(TEST_RUN_FILE_STATS.with(|c| c.get()), 0);
    assert_eq!(fixture.summary(&ordered_ids[0]).state, TestRunState::Passed);

    // Sweep 1 (t0 + 10 s): revalidates slots [0, 1] -> catches slot 0, leaves slot 2 & 4 untouched.
    TEST_RUN_FILE_STATS.with(|c| c.set(0));
    fixture
        .state
        .refresh_test_runs_from_with_clock("active", &|| t0 + TEST_RUN_IDLE_RESCAN_INTERVAL);
    assert_eq!(
        TEST_RUN_FILE_STATS.with(|c| c.get()),
        5,
        "sweep 1 must stat exactly 2 settled runs (4 stamp stats + 1 re-read stat for mutated slot 0)"
    );
    assert_eq!(
        fixture.summary(&ordered_ids[0]).state,
        TestRunState::Failed,
        "sweep 1 must detect in-place edit on slot 0"
    );
    assert_eq!(
        fixture.summary(&ordered_ids[2]).state,
        TestRunState::Passed,
        "sweep 1 must not reach slot 2 beyond batch size 2"
    );

    // Sweep 2 (t0 + 20 s): revalidates slots [2, 3] -> catches slot 2, leaves slot 4 untouched.
    TEST_RUN_FILE_STATS.with(|c| c.set(0));
    fixture
        .state
        .refresh_test_runs_from_with_clock("active", &|| t0 + TEST_RUN_IDLE_RESCAN_INTERVAL * 2);
    assert_eq!(
        TEST_RUN_FILE_STATS.with(|c| c.get()),
        5,
        "sweep 2 must stat exactly 2 settled runs (4 stamp stats + 1 re-read stat for mutated slot 2)"
    );
    assert_eq!(
        fixture.summary(&ordered_ids[2]).state,
        TestRunState::Failed,
        "sweep 2 must detect in-place edit on slot 2"
    );
    assert_eq!(
        fixture.summary(&ordered_ids[4]).state,
        TestRunState::Passed,
        "sweep 2 must not reach slot 4 yet"
    );

    // Sweep 3 (t0 + 30 s): revalidates slots [4, 0] (wraparound!) -> sees slot 4's
    // missing results.json (1-rescan grace keeps Passed and promotes slot 4 to active_dirs).
    fixture
        .state
        .refresh_test_runs_from_with_clock("active", &|| t0 + TEST_RUN_IDLE_RESCAN_INTERVAL * 3);
    assert_eq!(
        fixture.summary(&ordered_ids[4]).state,
        TestRunState::Passed,
        "first missing-results read keeps 1-rescan grace"
    );
    // Very next ordinary 2 s tick re-reads promoted slot 4 immediately -> Unknown(ResultsUnreadable).
    fixture
        .state
        .refresh_test_runs_from_with_clock("active", &|| {
            t0 + TEST_RUN_IDLE_RESCAN_INTERVAL * 3 + Duration::from_secs(2)
        });
    let slot4 = fixture.summary(&ordered_ids[4]);
    assert_eq!(slot4.state, TestRunState::Unknown);
    assert_eq!(
        slot4.unknown_reason,
        Some(TestRunUnknownReason::ResultsUnreadable),
        "second read after grace must surface ResultsUnreadable on deleted results.json"
    );
}

#[test]
fn incremental_scan_preserves_cold_registration_staged_files_reuse_duplicates_and_restart() {
    struct IncHooksGuard;
    impl Drop for IncHooksGuard {
        fn drop(&mut self) {
            TEST_RUN_DIR_SETTLE_WINDOW_OVERRIDE.with(|slot| slot.set(None));
            TEST_RUN_HOT_REVIEW_DIR_WINDOW_OVERRIDE.with(|slot| slot.set(None));
            TEST_RUN_TERMINAL_REVALIDATION_BATCH_OVERRIDE.with(|slot| slot.set(None));
        }
    }
    let _guard = IncHooksGuard;
    TEST_RUN_HOT_REVIEW_DIR_WINDOW_OVERRIDE.with(|slot| slot.set(Some(Duration::ZERO)));
    TEST_RUN_TERMINAL_REVALIDATION_BATCH_OVERRIDE.with(|slot| slot.set(Some(2)));

    let fixture = RunFixture::new("inc-invariants");
    let owner = running_owner(&fixture, "inc-owner");
    let main_runs = fixture.runs_dir();
    let cold_a = fixture
        .root
        .join(".git")
        .join("worktrees")
        .join("wt-a")
        .join("review-runs");
    let cold_b = fixture
        .root
        .join(".git")
        .join("worktrees")
        .join("wt-b")
        .join("review-runs");
    fs::create_dir_all(&cold_a).unwrap();
    fs::create_dir_all(&cold_b).unwrap();

    // Seed an active run in main_runs and establish incremental mode.
    let live_id = "test-inc-live";
    let mut live_res = running_results(Some(std::process::id()));
    live_res["runId"] = json!(live_id);
    write_run(
        &main_runs,
        live_id,
        full_request(&fixture.root, &test_run_timestamp()),
        Some(live_res),
    );
    let t0 = std::time::Instant::now();
    assert!(
        fixture
            .state
            .refresh_test_runs_from_with_clock("initial", &|| t0)
    );

    // 1. Direct registration in a cold worktree is indexed on the very next active tick.
    let cold_reg_id = "test-inc-cold-reg";
    let mut cold_req = full_request(&fixture.root, &test_run_timestamp());
    cold_req["owner"] = json!(owner);
    let mut cold_res = passed_results();
    cold_res["runId"] = json!(cold_reg_id);
    let cold_reg_dir = write_run(&cold_a, cold_reg_id, cold_req, Some(cold_res));
    fixture
        .state
        .register_test_run(&owner, registration_request(cold_reg_id, &cold_reg_dir))
        .expect("cold registration must succeed");
    assert!(
        fixture
            .state
            .refresh_test_runs_from_with_clock("active", &|| t0 + Duration::from_secs(2))
    );
    assert_eq!(fixture.summary(cold_reg_id).state, TestRunState::Passed);

    // 2. Files arriving separately: empty dir -> request.json -> results.json.
    let staged_id = "test-inc-staged";
    let staged_dir = main_runs.join(staged_id);
    fs::create_dir_all(&staged_dir).unwrap();
    assert!(
        fixture
            .state
            .refresh_test_runs_from_with_clock("active", &|| t0 + Duration::from_secs(4))
    );
    assert!(
        fixture.state.test_run_entry(staged_id).is_none(),
        "empty run dir stays pending until request.json arrives"
    );
    let mut staged_req = full_request(&fixture.root, &test_run_timestamp());
    staged_req["runId"] = json!(staged_id);
    staged_req["creatorPid"] = json!(std::process::id());
    fs::write(staged_dir.join("request.json"), staged_req.to_string()).unwrap();
    assert!(
        fixture
            .state
            .refresh_test_runs_from_with_clock("active", &|| t0 + Duration::from_secs(6))
    );
    let staged_after_req = fixture.summary(staged_id);
    assert_eq!(
        staged_after_req.state,
        TestRunState::Unknown,
        "staged run must be indexed once request.json arrives even when main review-runs mtime is unchanged"
    );
    assert_eq!(
        staged_after_req.unknown_reason,
        Some(TestRunUnknownReason::ResultsUnreadable),
        "request-only staged run reports ResultsUnreadable until results.json arrives"
    );
    let mut staged_res = passed_results();
    staged_res["runId"] = json!(staged_id);
    fs::write(staged_dir.join("results.json"), staged_res.to_string()).unwrap();
    assert!(
        fixture
            .state
            .refresh_test_runs_from_with_clock("active", &|| t0 + Duration::from_secs(8))
    );
    assert_eq!(
        fixture.summary(staged_id).state,
        TestRunState::Passed,
        "staged run must settle once results.json arrives"
    );

    // 3. Late evidence/registration change in StateInner without any disk change
    // must bypass the fast-commit skip and update the projected summary immediately.
    let late_id = "test-inc-late-reg";
    let mut late_req = full_request(&fixture.root, &test_run_timestamp());
    late_req["owner"] = json!(owner);
    let mut late_res = passed_results();
    late_res["runId"] = json!(late_id);
    let late_dir = write_run(&main_runs, late_id, late_req, Some(late_res));
    assert!(
        fixture
            .state
            .refresh_test_runs_from_with_clock("active", &|| t0 + Duration::from_secs(10))
    );
    assert_eq!(
        fixture
            .summary(late_id)
            .registration
            .registration_state
            .as_deref(),
        Some("discovered"),
        "run starts discovered before late registration arrives"
    );
    fixture
        .state
        .register_test_run(&owner, registration_request(late_id, &late_dir))
        .expect("late registration must succeed");
    assert!(
        fixture
            .state
            .refresh_test_runs_from_with_clock("active", &|| t0 + Duration::from_secs(12))
    );
    assert_eq!(
        fixture
            .summary(late_id)
            .registration
            .registration_state
            .as_deref(),
        Some("registered"),
        "late StateInner registration must trigger projection even with unchanged disk"
    );

    // 4. Removal and path reuse with a new run identity.
    let reuse_id = "test-inc-reuse";
    let mut reuse_res_1 = passed_results();
    reuse_res_1["runId"] = json!(reuse_id);
    let reuse_dir = write_run(
        &main_runs,
        reuse_id,
        full_request(&fixture.root, &test_run_timestamp()),
        Some(reuse_res_1),
    );
    assert!(
        fixture
            .state
            .refresh_test_runs_from_with_clock("active", &|| t0 + Duration::from_secs(14))
    );
    assert_eq!(fixture.summary(reuse_id).state, TestRunState::Passed);
    fs::remove_dir_all(&reuse_dir).unwrap();
    assert!(
        fixture
            .state
            .refresh_test_runs_from_with_clock("active", &|| t0 + Duration::from_secs(16))
    );
    assert!(fixture.state.test_run_entry(reuse_id).is_none());
    let mut reuse_res_2 = passed_results();
    reuse_res_2["runId"] = json!(reuse_id);
    reuse_res_2["state"] = json!("failed");
    reuse_res_2["exitCode"] = json!(1);
    reuse_res_2["error"] = json!("replacement failed");
    write_run(
        &main_runs,
        reuse_id,
        full_request(&fixture.root, &test_run_timestamp()),
        Some(reuse_res_2),
    );
    assert!(
        fixture
            .state
            .refresh_test_runs_from_with_clock("active", &|| t0 + Duration::from_secs(18))
    );
    assert_eq!(
        fixture.summary(reuse_id).state,
        TestRunState::Failed,
        "reused run directory path must reflect the replacement artifact"
    );

    // 5. Duplicate run_id precedence and promotion when the earlier sorted dir is removed.
    let dup_id = "test-inc-duplicate";
    let dup_a_dir = write_run(
        &cold_a,
        dup_id,
        full_request(&fixture.root, &test_run_timestamp()),
        Some(passed_results()),
    );

    let mut dup_b_res = passed_results();
    dup_b_res["state"] = json!("failed");
    dup_b_res["exitCode"] = json!(1);
    dup_b_res["error"] = json!("duplicate b failed");
    let _dup_b_dir = write_run(
        &cold_b,
        dup_id,
        full_request(&fixture.root, &test_run_timestamp()),
        Some(dup_b_res),
    );

    // Periodic sweep discovers both cold worktrees (2 <= TEST_RUN_COLD_DIR_SWEEP_BATCH).
    assert!(
        fixture
            .state
            .refresh_test_runs_from_with_clock("active", &|| {
                t0 + Duration::from_secs(18) + TEST_RUN_IDLE_RESCAN_INTERVAL
            })
    );
    assert_eq!(
        fixture.summary(dup_id).state,
        TestRunState::Passed,
        "lexicographically earlier wt-a must win duplicate run_id resolution"
    );
    fs::remove_dir_all(&dup_a_dir).unwrap();
    // Periodic sweep visits wt-a, sees removal, and immediately promotes wt-b's copy.
    assert!(
        fixture
            .state
            .refresh_test_runs_from_with_clock("active", &|| {
                t0 + Duration::from_secs(18) + TEST_RUN_IDLE_RESCAN_INTERVAL * 2
            })
    );
    assert_eq!(
        fixture.summary(dup_id).state,
        TestRunState::Failed,
        "removing the winning duplicate run directory must promote the remaining copy"
    );

    // 6. Restart recovery: fresh runtime TestRunIndex re-discovers all runs on
    // `"initial"` and returns to bounded incremental mode on subsequent ticks.
    TEST_RUN_DIR_SETTLE_WINDOW_OVERRIDE.with(|slot| slot.set(Some(Duration::ZERO)));
    {
        let mut inner = fixture.state.inner.lock().unwrap();
        inner.test_runs = TestRunIndex::default();
    }
    let t_restart = t0 + Duration::from_secs(100);
    assert!(
        fixture
            .state
            .refresh_test_runs_from_with_clock("initial", &|| t_restart)
    );
    assert_eq!(fixture.summary(live_id).state, TestRunState::Running);
    assert_eq!(fixture.summary(cold_reg_id).state, TestRunState::Passed);
    assert_eq!(fixture.summary(staged_id).state, TestRunState::Passed);
    assert_eq!(fixture.summary(dup_id).state, TestRunState::Failed);
    TEST_RUN_SCANNED_EVALUATIONS.with(|c| c.set(0));
    TEST_RUN_PROJECTION_SKIPPED_FAST.with(|c| c.set(0));
    assert!(
        fixture
            .state
            .refresh_test_runs_from_with_clock("active", &|| t_restart + Duration::from_secs(2))
    );
    assert_eq!(
        TEST_RUN_SCANNED_EVALUATIONS.with(|c| c.get()),
        1,
        "post-restart steady tick must only evaluate the 1 active run"
    );
    assert_eq!(
        TEST_RUN_PROJECTION_SKIPPED_FAST.with(|c| c.get()),
        1,
        "post-restart unchanged tick must reuse fast commit"
    );
}

#[test]
fn streaming_transcript_deltas_keep_active_rescan_and_projection_bounded() {
    struct StreamHooksGuard;
    impl Drop for StreamHooksGuard {
        fn drop(&mut self) {
            TEST_RUN_DIR_SETTLE_WINDOW_OVERRIDE.with(|slot| slot.set(None));
            TEST_RUN_HOT_REVIEW_DIR_WINDOW_OVERRIDE.with(|slot| slot.set(None));
            TEST_RUN_PROJECTION_PREPARED.with(|slot| *slot.borrow_mut() = None);
        }
    }
    let _guard = StreamHooksGuard;
    TEST_RUN_DIR_SETTLE_WINDOW_OVERRIDE.with(|slot| slot.set(Some(Duration::ZERO)));
    TEST_RUN_HOT_REVIEW_DIR_WINDOW_OVERRIDE.with(|slot| slot.set(Some(Duration::ZERO)));

    // Single minimal fixture: 1 streaming owner + 2 unrelated historical idle
    // sessions (total 3 sessions) proving streaming inspects only the 1 dirty
    // session and skips unrelated historical sessions.
    let fixture = RunFixture::new("streaming-bounded-minimal");
    let owner = running_owner(&fixture, "streaming-owner");
    let mut extra_ids = Vec::new();
    for idx in 0..2 {
        let mut inner = fixture.state.inner.lock().unwrap();
        let created = inner.create_session(
            Agent::Codex,
            Some(format!("Historical Session {idx}")),
            fixture.root.to_string_lossy().into_owned(),
            Some(fixture.project_id.clone()),
            None,
        );
        let s_idx = inner.find_session_index(&created.session.id).unwrap();
        inner.sessions[s_idx].session.status = SessionStatus::Idle;
        extra_ids.push(created.session.id);
    }

    let main_runs = fixture.runs_dir();
    let live_id = "test-streaming-live";
    let mut live_req = full_request(&fixture.root, &test_run_timestamp());
    live_req["owner"] = json!(owner);
    let mut live_res = running_results(Some(std::process::id()));
    live_res["runId"] = json!(live_id);
    let live_dir = write_run(&main_runs, live_id, live_req, Some(live_res));

    // Seed assistant text messages on `owner` and `extra_ids[0]` so
    // `append_text_delta` exercises the real live streaming mutation path.
    {
        let mut inner = fixture.state.inner.lock().unwrap();
        let owner_idx = inner.find_session_index(&owner).unwrap();
        push_message_on_record(
            &mut inner.sessions[owner_idx],
            Message::Text {
                attachments: Vec::new(),
                id: "streaming-msg-1".to_owned(),
                timestamp: test_run_timestamp(),
                author: Author::Assistant,
                source: None,
                text: "initial ".to_owned(),
                expanded_text: None,
            },
        );
        let extra_idx = inner.find_session_index(&extra_ids[0]).unwrap();
        push_message_on_record(
            &mut inner.sessions[extra_idx],
            Message::Text {
                attachments: Vec::new(),
                id: "unrelated-stream-msg".to_owned(),
                timestamp: test_run_timestamp(),
                author: Author::Assistant,
                source: None,
                text: "initial ".to_owned(),
                expanded_text: None,
            },
        );
    }

    let t0 = std::time::Instant::now();
    assert!(
        fixture
            .state
            .refresh_test_runs_from_with_clock("initial", &|| t0)
    );
    // Warm once so `last_commit_stamps` and `hot_session_workdirs_cache` are settled.
    assert!(
        fixture
            .state
            .refresh_test_runs_from_with_clock("active", &|| t0 + Duration::from_secs(2))
    );

    // Emit two consecutive assistant text deltas on `owner` within one 2 s
    // rescan interval (the 64-entry dirty-log coalescing/overflow boundary
    // is verified directly on `SharedSequence` in `message_sequence::tests`).
    for delta_idx in 0..2 {
        fixture
            .state
            .append_text_delta(&owner, "streaming-msg-1", &format!("chunk {delta_idx} "))
            .unwrap();
    }

    TEST_RUN_SESSION_WORKDIRS_SCANNED.with(|c| c.set(0));
    TEST_RUN_PROJECTION_BUILDS.with(|c| c.set(0));
    TEST_RUN_PROJECTION_SKIPPED_FAST.with(|c| c.set(0));
    TEST_PROJECTION_SESSION_SCANS.with(|c| c.set(0));

    assert!(
        fixture
            .state
            .refresh_test_runs_from_with_clock("active", &|| t0 + Duration::from_secs(4))
    );
    let streaming_tick = (
        TEST_RUN_SESSION_WORKDIRS_SCANNED.with(|c| c.get()),
        TEST_RUN_PROJECTION_BUILDS.with(|c| c.get()),
        TEST_RUN_PROJECTION_SKIPPED_FAST.with(|c| c.get()),
        TEST_PROJECTION_SESSION_SCANS.with(|c| c.get()),
    );

    // Verify that even if `rebuild_all` is forced after an unchanged-metadata
    // structural/fallback refresh, `relevant_session_generation` does not bump.
    {
        let mut inner = fixture.state.inner.lock().unwrap();
        let gen_before = inner
            .test_runs
            .hot_session_workdirs_cache
            .relevant_session_generation;
        // Force a dirty-log fallback by supplying a stamp from a different identity
        // while keeping `per_session_meta` populated and identical.
        inner.test_runs.hot_session_workdirs_cache.sessions_stamp =
            Some(SessionSequence::default().stamp());
        let mut cache = std::mem::take(&mut inner.test_runs.hot_session_workdirs_cache);
        cache.refresh_if_needed(&inner, chrono::Utc::now());
        assert_eq!(
            cache.relevant_session_generation, gen_before,
            "rebuild_all with unchanged session metadata must not bump relevant_session_generation"
        );
        inner.test_runs.hot_session_workdirs_cache = cache;
    }

    // Directly verify that `TestRunProjectionCut::capture` + an unrelated
    // `append_text_delta` + `TestRunProjectionCut::matches` stays strictly
    // O(1) (`1` capture + `1` dirty match = 2 session scans).
    let direct_cut_scans = {
        let cut = {
            let inner = fixture.state.inner.lock().unwrap();
            let scanned = inner.test_runs.incremental_scan.collect_scanned();
            let scope = TestRunProjectionScope::new(&scanned);
            TEST_PROJECTION_SESSION_SCANS.with(|c| c.set(0));
            TestRunProjectionCut::capture(&inner, scope)
        };
        fixture
            .state
            .append_text_delta(
                &extra_ids[0],
                "unrelated-stream-msg",
                "direct unrelated streaming fragment",
            )
            .unwrap();
        let inner = fixture.state.inner.lock().unwrap();
        assert!(
            cut.matches(&inner),
            "unrelated streaming delta must keep exact-ID projection cut valid"
        );
        TEST_PROJECTION_SESSION_SCANS.with(|c| c.get())
    };

    // Now trigger a real disk change (run transitions to Passed) and mutate an
    // unrelated session's transcript between `TestRunProjectionCut::capture`
    // and `TestRunProjectionCut::matches` via `TEST_RUN_PROJECTION_PREPARED`.
    let mut done_res = passed_results();
    done_res["runId"] = json!(live_id);
    fs::write(live_dir.join("results.json"), done_res.to_string()).unwrap();

    let state_for_hook = fixture.state.clone();
    let unrelated_id = extra_ids[0].clone();
    TEST_RUN_PROJECTION_PREPARED.with(|slot| {
        *slot.borrow_mut() = Some(Box::new(move || {
            state_for_hook
                .append_text_delta(
                    &unrelated_id,
                    "unrelated-stream-msg",
                    "unrelated streaming fragment",
                )
                .unwrap();
        }));
    });
    TEST_RUN_PROJECTION_FALLBACKS.with(|c| c.set(0));
    assert!(
        !fixture
            .state
            .refresh_test_runs_from_with_clock("active", &|| t0 + Duration::from_secs(6))
    );
    let prepared_hook_counts = (
        TEST_RUN_PROJECTION_FALLBACKS.with(|c| c.get()),
        direct_cut_scans,
    );
    assert_eq!(fixture.summary(live_id).state, TestRunState::Passed);
    assert_eq!(
        fixture.summary(live_id).owner_session_id.as_deref(),
        Some(owner.as_str())
    );

    // Contrast: mutating a relevant field (`hidden = true`) on the referenced
    // owner session between capture and matches MUST trigger the fallback once
    // and publish the updated visibility.
    let mut second_res = passed_results();
    second_res["runId"] = json!(live_id);
    second_res["error"] = json!("second-change");
    fs::write(live_dir.join("results.json"), second_res.to_string()).unwrap();
    let state_for_hide = fixture.state.clone();
    let owner_for_hide = owner.clone();
    TEST_RUN_PROJECTION_PREPARED.with(|slot| {
        *slot.borrow_mut() = Some(Box::new(move || {
            let mut inner = state_for_hide.inner.lock().unwrap();
            let idx = inner.find_session_index(&owner_for_hide).unwrap();
            inner.sessions[idx].hidden = true;
        }));
    });
    TEST_RUN_PROJECTION_FALLBACKS.with(|c| c.set(0));
    fixture
        .state
        .refresh_test_runs_from_with_clock("active", &|| t0 + Duration::from_secs(8));
    assert_eq!(
        TEST_RUN_PROJECTION_FALLBACKS.with(|c| c.get()),
        1,
        "relevant hidden-flag change on referenced owner must trigger locked fallback"
    );
    assert_eq!(
        fixture.summary(live_id).owner_session_id,
        None,
        "fallback must reflect hidden owner immediately"
    );

    assert_eq!(
        streaming_tick.0, 1,
        "only the 1 streaming session must be inspected in hot_session_workdirs_cache"
    );
    assert_eq!(
        streaming_tick.1, 0,
        "streaming transcript deltas must not trigger full projection builds"
    );
    assert_eq!(
        streaming_tick.2, 1,
        "streaming transcript deltas must preserve fast commit"
    );
    assert_eq!(
        streaming_tick.3, 0,
        "0 projection session scans on fast commit"
    );
    assert_eq!(
        prepared_hook_counts.0, 0,
        "unrelated streaming between capture and matches must not trigger locked projection fallback"
    );
    assert_eq!(
        prepared_hook_counts.1, 2,
        "exact-ID capture (1) + dirty-index match (1) must visit exactly 2 sessions"
    );
}

#[test]
fn promoted_duplicate_revalidates_in_place_results_under_unchanged_parent_mtime() {
    struct DupHooksGuard;
    impl Drop for DupHooksGuard {
        fn drop(&mut self) {
            TEST_RUN_DIR_SETTLE_WINDOW_OVERRIDE.with(|slot| slot.set(None));
            TEST_RUN_HOT_REVIEW_DIR_WINDOW_OVERRIDE.with(|slot| slot.set(None));
            TEST_RUN_TERMINAL_REVALIDATION_BATCH_OVERRIDE.with(|slot| slot.set(None));
        }
    }
    let _guard = DupHooksGuard;
    TEST_RUN_DIR_SETTLE_WINDOW_OVERRIDE.with(|slot| slot.set(Some(Duration::ZERO)));
    TEST_RUN_HOT_REVIEW_DIR_WINDOW_OVERRIDE.with(|slot| slot.set(Some(Duration::ZERO)));
    TEST_RUN_TERMINAL_REVALIDATION_BATCH_OVERRIDE.with(|slot| slot.set(Some(1)));

    let fixture = RunFixture::new("promoted-dup-reval");
    let main_runs = fixture.runs_dir();
    let wt_a = fixture
        .root
        .join(".git")
        .join("worktrees")
        .join("wt-a")
        .join("review-runs");
    let wt_b = fixture
        .root
        .join(".git")
        .join("worktrees")
        .join("wt-b")
        .join("review-runs");
    fs::create_dir_all(&wt_a).unwrap();
    fs::create_dir_all(&wt_b).unwrap();

    // Seed an active run in main_runs plus two settled padding runs so wt-b's
    // duplicate sits outside the 1-entry rotating revalidation batch.
    let live_id = "test-dup-reval-live";
    let mut live_res = running_results(Some(std::process::id()));
    live_res["runId"] = json!(live_id);
    write_run(
        &main_runs,
        live_id,
        full_request(&fixture.root, &test_run_timestamp()),
        Some(live_res),
    );
    for pad in ["test-00-pad-a", "test-00-pad-b"] {
        let mut res = passed_results();
        res["runId"] = json!(pad);
        write_run(
            &main_runs,
            pad,
            full_request(&fixture.root, &test_run_timestamp()),
            Some(res),
        );
    }

    // Both wt-a and wt-b initially cache a Passed verdict for the same run_id.
    let dup_id = "test-zz-dup-stale";
    let dup_a_dir = write_run(
        &wt_a,
        dup_id,
        full_request(&fixture.root, &test_run_timestamp()),
        Some(passed_results()),
    );
    let dup_b_dir = write_run(
        &wt_b,
        dup_id,
        full_request(&fixture.root, &test_run_timestamp()),
        Some(passed_results()),
    );

    let t0 = std::time::Instant::now();
    assert!(
        fixture
            .state
            .refresh_test_runs_from_with_clock("initial", &|| t0)
    );
    assert_eq!(fixture.summary(dup_id).state, TestRunState::Passed);

    // Replace wt-b's terminal results.json in-place with Failed while leaving
    // wt-b/review-runs parent mtime unchanged, then delete the winning wt-a copy.
    let mut dup_b_failed = passed_results();
    dup_b_failed["runId"] = json!(dup_id);
    dup_b_failed["state"] = json!("failed");
    dup_b_failed["exitCode"] = json!(1);
    dup_b_failed["error"] = json!("promoted copy failed in place");
    fs::write(dup_b_dir.join("results.json"), dup_b_failed.to_string()).unwrap();

    let canonical_wt_a: PathBuf = normalize_user_facing_path(&fs::canonicalize(&wt_a).unwrap())
        .components()
        .collect();
    let canonical_wt_b: PathBuf = normalize_user_facing_path(&fs::canonicalize(&wt_b).unwrap())
        .components()
        .collect();
    let canonical_dup_b: PathBuf =
        normalize_user_facing_path(&fs::canonicalize(&dup_b_dir).unwrap())
            .components()
            .collect();
    fs::remove_dir_all(&dup_a_dir).unwrap();
    {
        let wt_a_stamp = test_run_dir_stamp(&canonical_wt_a);
        let mut inner = fixture.state.inner.lock().unwrap();
        // Ensure wt-a's cached stamp reflects the deletion even on coarse mtime ticks.
        if let Some(cached) = inner
            .test_runs
            .dir_cache
            .review_dirs
            .get_mut(&canonical_wt_a)
        {
            if cached.stamp == wt_a_stamp {
                cached.stamp =
                    wt_a_stamp.and_then(|stamp| stamp.checked_sub(Duration::from_secs(2)));
            }
        }
        // Assert wt-b's parent stamp did not change and cursor will pick a pad run, not dup_b.
        assert_eq!(
            inner
                .test_runs
                .dir_cache
                .review_dirs
                .get(&canonical_wt_b)
                .and_then(|cached| cached.stamp),
            test_run_dir_stamp(&canonical_wt_b),
            "in-place edit of wt-b/results.json must leave wt-b/review-runs mtime unchanged"
        );
        inner.test_runs.incremental_scan.revalidation_cursor = None;
        let first_settled = inner
            .test_runs
            .incremental_scan
            .settled_dirs
            .first()
            .cloned()
            .unwrap();
        assert_ne!(
            first_settled, canonical_dup_b,
            "dup_b must sit outside the 1-entry rotating revalidation batch"
        );
    }

    // Periodic sweep notices wt-a removal, promotes wt-b, and MUST revalidate
    // wt-b's file stamps before publishing instead of re-emitting cached Passed.
    assert!(
        fixture
            .state
            .refresh_test_runs_from_with_clock("active", &|| t0 + TEST_RUN_IDLE_RESCAN_INTERVAL)
    );
    assert_eq!(
        fixture.summary(dup_id).state,
        TestRunState::Failed,
        "promoted duplicate must revalidate disk stamps and publish Failed, not stale cached Passed"
    );
}

#[test]
fn idle_backstop_exact_id_capture_and_revalidation_churn_stay_bounded() {
    struct BoundedExtrasGuard;
    impl Drop for BoundedExtrasGuard {
        fn drop(&mut self) {
            TEST_RUN_DIR_SETTLE_WINDOW_OVERRIDE.with(|slot| slot.set(None));
            TEST_RUN_HOT_REVIEW_DIR_WINDOW_OVERRIDE.with(|slot| slot.set(None));
            TEST_RUN_TERMINAL_REVALIDATION_BATCH_OVERRIDE.with(|slot| slot.set(None));
        }
    }
    let _guard = BoundedExtrasGuard;
    TEST_RUN_DIR_SETTLE_WINDOW_OVERRIDE.with(|slot| slot.set(Some(Duration::ZERO)));
    TEST_RUN_HOT_REVIEW_DIR_WINDOW_OVERRIDE.with(|slot| slot.set(Some(Duration::ZERO)));
    TEST_RUN_TERMINAL_REVALIDATION_BATCH_OVERRIDE.with(|slot| slot.set(Some(2)));

    // Part A: Idle backstop maintains exact O(1) `running_count`, fast-commits
    // with 0 running runs, and defers settled runs beyond cap 2 (3 settled > 2).
    let fixture = RunFixture::new("idle-churn-n3");
    let main_runs = fixture.runs_dir();
    for idx in 0..3 {
        let run_id = format!("test-idle-settled-{idx:02}");
        let mut res = passed_results();
        res["runId"] = json!(run_id);
        write_run(
            &main_runs,
            &run_id,
            full_request(&fixture.root, &test_run_timestamp()),
            Some(res),
        );
    }
    let t0 = std::time::Instant::now();
    assert!(
        !fixture
            .state
            .refresh_test_runs_from_with_clock("initial", &|| t0)
    );
    assert_eq!(
        fixture
            .state
            .inner
            .lock()
            .unwrap()
            .test_runs
            .entries
            .running_count,
        0,
        "idle index must track running_count == 0"
    );

    // Idle backstop tick with 0 running runs takes fast commit.
    TEST_RUN_PROJECTION_SKIPPED_FAST.with(|c| c.set(0));
    TEST_RUN_REVALIDATION_VISITS.with(|c| c.set(0));
    assert!(
        !fixture
            .state
            .refresh_test_runs_from_with_clock("idle-backstop", &|| {
                t0 + TEST_RUN_IDLE_RESCAN_INTERVAL
            })
    );
    let idle_fast = TEST_RUN_PROJECTION_SKIPPED_FAST.with(|c| c.get());
    let idle_reval_visits = TEST_RUN_REVALIDATION_VISITS.with(|c| c.get());

    // Part C: Launch and complete a churn run between periodic sweeps, then
    // verify rotating revalidation still visits only O(budget) entries
    // without rebuilding an order vector over all N settled runs.
    let churn_id = "test-zz-churn-run";
    let mut churn_running = running_results(Some(std::process::id()));
    churn_running["runId"] = json!(churn_id);
    let churn_dir = write_run(
        &main_runs,
        churn_id,
        full_request(&fixture.root, &test_run_timestamp()),
        Some(churn_running),
    );
    assert!(
        fixture
            .state
            .refresh_test_runs_from_with_clock("active", &|| {
                t0 + TEST_RUN_IDLE_RESCAN_INTERVAL + Duration::from_secs(2)
            })
    );
    assert_eq!(
        fixture
            .state
            .inner
            .lock()
            .unwrap()
            .test_runs
            .entries
            .running_count,
        1,
        "active churn run must advance running_count to 1"
    );
    let mut churn_done = passed_results();
    churn_done["runId"] = json!(churn_id);
    fs::write(churn_dir.join("results.json"), churn_done.to_string()).unwrap();
    assert!(
        !fixture
            .state
            .refresh_test_runs_from_with_clock("active", &|| {
                t0 + TEST_RUN_IDLE_RESCAN_INTERVAL + Duration::from_secs(4)
            })
    );
    assert_eq!(
        fixture
            .state
            .inner
            .lock()
            .unwrap()
            .test_runs
            .entries
            .running_count,
        0,
        "completed churn run must return running_count to 0"
    );

    TEST_RUN_REVALIDATION_VISITS.with(|c| c.set(0));
    assert!(
        !fixture
            .state
            .refresh_test_runs_from_with_clock("idle-backstop", &|| {
                t0 + TEST_RUN_IDLE_RESCAN_INTERVAL * 2 + Duration::from_secs(4)
            })
    );
    let post_churn_reval_visits = TEST_RUN_REVALIDATION_VISITS.with(|c| c.get());
    assert_eq!(idle_fast, 1, "idle backstop must fast-commit");
    assert_eq!(
        idle_reval_visits, 2,
        "idle revalidation must visit exactly budget=2 (deferring the 3rd settled run)"
    );
    assert_eq!(
        post_churn_reval_visits, 2,
        "post-churn revalidation must visit exactly budget=2 without rebuilding over all settled runs"
    );

    // Part B: Exact-ID `TestRunProjectionCut::capture` with R=2 distinct owners
    // plus 1 extra unrelated historical session (H=3 total): warm capture
    // inspects only the R=2 referenced sessions; cold capture runs one linear
    // session pass + one carried pass (2*H = 6 < R*H + H = 9).
    let fixture = RunFixture::new("exact-id-capture-minimal");
    let owners: Vec<String> = (0..2)
        .map(|idx| running_owner(&fixture, &format!("exact-owner-{idx}")))
        .collect();
    {
        let mut inner = fixture.state.inner.lock().unwrap();
        let created = inner.create_session(
            Agent::Codex,
            Some("Extra Historical 0".to_owned()),
            fixture.root.to_string_lossy().into_owned(),
            Some(fixture.project_id.clone()),
            None,
        );
        let s_idx = inner.find_session_index(&created.session.id).unwrap();
        inner.sessions[s_idx].session.status = SessionStatus::Idle;
    }
    let main_runs = fixture.runs_dir();
    for (idx, owner) in owners.iter().enumerate() {
        let run_id = format!("test-exact-owner-{idx}");
        let mut req = full_request(&fixture.root, &test_run_timestamp());
        req["owner"] = json!(owner);
        let mut res = passed_results();
        res["runId"] = json!(run_id);
        write_run(&main_runs, &run_id, req, Some(res));
    }

    let t0 = std::time::Instant::now();
    fixture
        .state
        .refresh_test_runs_from_with_clock("initial", &|| t0);

    let warm_scans = {
        let inner = fixture.state.inner.lock().unwrap();
        let scanned = inner.test_runs.incremental_scan.collect_scanned();
        let scope = TestRunProjectionScope::new(&scanned);
        TEST_PROJECTION_SESSION_SCANS.with(|c| c.set(0));
        let _cut = TestRunProjectionCut::capture(&inner, scope);
        TEST_PROJECTION_SESSION_SCANS.with(|c| c.get())
    };
    let (cold_scans, total_sessions) = {
        let mut inner = fixture.state.inner.lock().unwrap();
        inner.test_runs.hot_session_workdirs_cache = TestRunHotSessionWorkdirsCache::default();
        let scanned = inner.test_runs.incremental_scan.collect_scanned();
        let scope = TestRunProjectionScope::new(&scanned);
        TEST_PROJECTION_SESSION_SCANS.with(|c| c.set(0));
        let _cut = TestRunProjectionCut::capture(&inner, scope);
        (
            TEST_PROJECTION_SESSION_SCANS.with(|c| c.get()),
            inner.sessions.len(),
        )
    };
    assert_eq!(total_sessions, 3);
    assert_eq!(
        warm_scans, 2,
        "warm exact-ID capture with R=2 distinct owners must inspect only those 2 sessions (skipping the 3rd)"
    );
    assert_eq!(
        cold_scans,
        total_sessions * 2,
        "cold exact-ID capture must do one linear pass for sessions + one for carried (2*H=6, strictly below R*H+H=9)"
    );
}

#[test]
fn fast_commit_persists_with_display_name_deleted_owners_orphan_cards_and_cold_cards() {
    struct FastGateGuard;
    impl Drop for FastGateGuard {
        fn drop(&mut self) {
            TEST_RUN_DIR_SETTLE_WINDOW_OVERRIDE.with(|slot| slot.set(None));
            TEST_RUN_HOT_REVIEW_DIR_WINDOW_OVERRIDE.with(|slot| slot.set(None));
        }
    }
    let _guard = FastGateGuard;
    TEST_RUN_DIR_SETTLE_WINDOW_OVERRIDE.with(|slot| slot.set(Some(Duration::ZERO)));
    TEST_RUN_HOT_REVIEW_DIR_WINDOW_OVERRIDE.with(|slot| slot.set(Some(Duration::ZERO)));

    // Part A: Display-name owner + stale deleted session ID keep fast commit
    // active on unchanged scans, while a delegation change invalidates it.
    let fixture = RunFixture::new("fast-commit-name-and-cards");
    let named_owner_id = running_owner(&fixture, "named-display-owner");
    {
        let mut inner = fixture.state.inner.lock().unwrap();
        let idx = inner.find_session_index(&named_owner_id).unwrap();
        inner.sessions[idx].session.name = "Named Display Owner".to_owned();
    }
    let parent_owner_id = running_owner(&fixture, "delegation-parent");
    let main_runs = fixture.runs_dir();

    let named_run_id = "test-named-display-owner";
    let mut named_req = full_request(&fixture.root, &test_run_timestamp());
    named_req["owner"] = json!("Named Display Owner");
    let mut named_res = passed_results();
    named_res["runId"] = json!(named_run_id);
    write_run(&main_runs, named_run_id, named_req, Some(named_res));

    let deleted_owner_run_id = "test-deleted-owner-ref";
    let mut deleted_req = full_request(&fixture.root, &test_run_timestamp());
    deleted_req["owner"] = json!("session-deleted-999");
    let mut deleted_res = passed_results();
    deleted_res["runId"] = json!(deleted_owner_run_id);
    write_run(
        &main_runs,
        deleted_owner_run_id,
        deleted_req,
        Some(deleted_res),
    );

    let live_id = "test-fast-gate-live";
    let mut live_req = full_request(&fixture.root, &test_run_timestamp());
    live_req["owner"] = json!(parent_owner_id);
    let mut live_res = running_results(Some(std::process::id()));
    live_res["runId"] = json!(live_id);
    write_run(&main_runs, live_id, live_req, Some(live_res));

    let t0 = std::time::Instant::now();
    assert!(
        fixture
            .state
            .refresh_test_runs_from_with_clock("initial", &|| t0)
    );
    assert_eq!(
        fixture.summary(named_run_id).owner_session_id.as_deref(),
        Some(named_owner_id.as_str()),
        "display-name owner must resolve to matching root session"
    );
    assert_eq!(fixture.summary(deleted_owner_run_id).owner_session_id, None);

    // Unchanged active tick MUST fast-commit even with display-name and stale owners.
    TEST_RUN_PROJECTION_BUILDS.with(|c| c.set(0));
    TEST_RUN_PROJECTION_SKIPPED_FAST.with(|c| c.set(0));
    assert!(
        fixture
            .state
            .refresh_test_runs_from_with_clock("active", &|| t0 + Duration::from_secs(2))
    );
    assert_eq!(
        TEST_RUN_PROJECTION_SKIPPED_FAST.with(|c| c.get()),
        1,
        "display-name owner and stale deleted owner ID must not disable fast commit"
    );
    assert_eq!(TEST_RUN_PROJECTION_BUILDS.with(|c| c.get()), 0);

    // Making `named_owner_id` a delegation child mutates `inner.delegations`
    // (bumping its PersistTracked stamp) and MUST invalidate fast commit once.
    {
        let mut inner = fixture.state.inner.lock().unwrap();
        let delegation = serde_json::from_value::<DelegationRecord>(json!({
            "id": "delegation-name-child",
            "parentSessionId": parent_owner_id,
            "childSessionId": named_owner_id,
            "title": "child",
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
    TEST_RUN_PROJECTION_SKIPPED_FAST.with(|c| c.set(0));
    assert!(
        fixture
            .state
            .refresh_test_runs_from_with_clock("active", &|| t0 + Duration::from_secs(4))
    );
    assert_eq!(
        TEST_RUN_PROJECTION_SKIPPED_FAST.with(|c| c.get()),
        0,
        "delegations change must invalidate fast commit"
    );
    assert_eq!(
        fixture.summary(named_run_id).owner_session_id,
        None,
        "display-name reference must stop resolving once session becomes a delegation child"
    );
    // Next unchanged tick returns immediately to fast commit.
    TEST_RUN_PROJECTION_SKIPPED_FAST.with(|c| c.set(0));
    assert!(
        fixture
            .state
            .refresh_test_runs_from_with_clock("active", &|| t0 + Duration::from_secs(6))
    );
    assert_eq!(TEST_RUN_PROJECTION_SKIPPED_FAST.with(|c| c.get()), 1);

    // Part B: Settled `Unknown(NotIndexed)` orphan card and `Cold` card must
    // not permanently disable fast commit, and reloading a cold transcript
    // (changing `message_start_index`) must wake card sync again.
    let card_fixture = RunFixture::new("fast-commit-orphan-and-cold-cards");
    assert!(card_fixture.state.ensure_test_run_cards_epoch());
    let card_owner = running_owner(&card_fixture, "card-owner");
    let card_runs = card_fixture.runs_dir();

    let orphan_id = "test-orphan-card-run";
    let mut orphan_req = full_request(&card_fixture.root, &test_run_timestamp());
    orphan_req["owner"] = json!(card_owner);
    let mut orphan_res = running_results(Some(std::process::id()));
    orphan_res["runId"] = json!(orphan_id);
    let orphan_dir = write_run(&card_runs, orphan_id, orphan_req, Some(orphan_res));

    let failed_cold_id = "test-cold-card-failed";
    let mut failed_req = full_request(&card_fixture.root, &test_run_timestamp());
    failed_req["owner"] = json!(card_owner);
    let mut failed_res = passed_results();
    failed_res["runId"] = json!(failed_cold_id);
    failed_res["state"] = json!("failed");
    failed_res["exitCode"] = json!(1);
    failed_res["error"] = json!("failed excerpt pending");
    write_run(&card_runs, failed_cold_id, failed_req, Some(failed_res));

    let t_card = std::time::Instant::now();
    assert!(
        card_fixture
            .state
            .refresh_test_runs_from_with_clock("initial", &|| t_card)
    );
    assert!(
        card_fixture
            .state
            .inner
            .lock()
            .unwrap()
            .test_run_cards
            .contains_key(orphan_id),
        "initial scan must create a card for the running orphan run"
    );
    assert!(
        card_fixture
            .state
            .inner
            .lock()
            .unwrap()
            .test_run_cards
            .contains_key(failed_cold_id),
        "initial scan must create a card for the failed run"
    );

    // Remove the running orphan directory; one scan transitions its card to
    // `Unknown(NotIndexed)` while keeping `card.terminal == false`.
    fs::remove_dir_all(&orphan_dir).unwrap();
    assert!(
        !card_fixture
            .state
            .refresh_test_runs_from_with_clock("direct", &|| t_card + Duration::from_secs(2))
    );
    {
        let inner = card_fixture.state.inner.lock().unwrap();
        let orphan_ref = inner
            .test_run_cards
            .get(orphan_id)
            .expect("orphan card ref stays retained");
        assert!(!orphan_ref.terminal);
    }

    // Evict the failed card's message from the in-memory window (making it Cold)
    // and clear its `failure_detail_version` so it looks un-applied while Cold.
    let saved_cold_card_msg = {
        let mut inner = card_fixture.state.inner.lock().unwrap();
        let cold_msg_id = inner.test_run_cards[failed_cold_id].message_id.clone();
        inner
            .test_run_cards
            .get_mut(failed_cold_id)
            .unwrap()
            .failure_detail_version = None;
        let idx = inner.find_session_index(&card_owner).unwrap();
        let pos = inner.sessions[idx]
            .session
            .messages
            .iter()
            .position(|msg| msg.id() == cold_msg_id)
            .unwrap();
        let removed = inner.sessions[idx].session.messages.remove(pos);
        inner.sessions[idx].message_start_index = 1;
        removed
    };
    // One scan settles stamps with both the Unknown(NotIndexed) orphan card and
    // the Cold failed card present.
    assert!(
        !card_fixture
            .state
            .refresh_test_runs_from_with_clock("active", &|| t_card + Duration::from_secs(4))
    );
    // Next unchanged tick MUST fast-commit (neither settled orphan card nor Cold
    // failed card may latch fast commit off).
    TEST_RUN_PROJECTION_BUILDS.with(|c| c.set(0));
    TEST_RUN_PROJECTION_SKIPPED_FAST.with(|c| c.set(0));
    assert!(
        !card_fixture
            .state
            .refresh_test_runs_from_with_clock("active", &|| t_card + Duration::from_secs(6))
    );
    assert_eq!(
        TEST_RUN_PROJECTION_SKIPPED_FAST.with(|c| c.get()),
        1,
        "settled Unknown(NotIndexed) orphan card and Cold card must preserve fast commit"
    );
    assert_eq!(TEST_RUN_PROJECTION_BUILDS.with(|c| c.get()), 0);

    // Reloading the cold transcript (`message_start_index` drops back to 0 and
    // message becomes resident again) MUST bump `relevant_session_generation`,
    // bypass fast commit, and update `failure_detail_version`.
    {
        let mut inner = card_fixture.state.inner.lock().unwrap();
        let idx = inner.find_session_index(&card_owner).unwrap();
        inner.sessions[idx].message_start_index = 0;
        push_message_on_record(&mut inner.sessions[idx], saved_cold_card_msg);
    }
    TEST_RUN_PROJECTION_SKIPPED_FAST.with(|c| c.set(0));
    assert!(
        !card_fixture
            .state
            .refresh_test_runs_from_with_clock("active", &|| t_card + Duration::from_secs(8))
    );
    assert_eq!(
        TEST_RUN_PROJECTION_SKIPPED_FAST.with(|c| c.get()),
        0,
        "cold transcript reload must invalidate fast commit and wake card sync"
    );
    assert!(
        card_fixture.state.inner.lock().unwrap().test_run_cards[failed_cold_id]
            .failure_detail_version
            .is_some(),
        "woken card sync must populate failure_detail_version once transcript is resident"
    );
}

#[test]
fn pending_symlink_is_rejected_and_retired() {
    // Pending run directory replaced by a directory symlink/junction is
    // rejected by admission (never follows the link) and retired from pending.
    // Keep the production settle window so `initial` does not mark a freshly
    // modified `review-runs` directory settled before `pending_dir` is created
    // within the same coarse filesystem mtime tick.
    let fixture = RunFixture::new("pending-symlink-reject");
    let main_runs = fixture.runs_dir();
    let live_id = "test-pending-sym-live";
    let mut live_res = running_results(Some(std::process::id()));
    live_res["runId"] = json!(live_id);
    write_run(
        &main_runs,
        live_id,
        full_request(&fixture.root, &test_run_timestamp()),
        Some(live_res),
    );
    let t0 = std::time::Instant::now();
    assert!(
        fixture
            .state
            .refresh_test_runs_from_with_clock("initial", &|| t0)
    );

    let pending_id = "test-pending-symlink-target";
    let pending_dir = main_runs.join(pending_id);
    fs::create_dir_all(&pending_dir).unwrap();
    assert!(
        fixture
            .state
            .refresh_test_runs_from_with_clock("active", &|| t0 + Duration::from_secs(2))
    );
    assert!(
        fixture
            .state
            .inner
            .lock()
            .unwrap()
            .test_runs
            .tracked_dirs
            .pending
            .keys()
            .any(|path| path.file_name().and_then(|n| n.to_str()) == Some(pending_id)),
        "empty test-* directory must be tracked as pending"
    );

    // Replace the pending directory with a directory link pointing outside
    // `review-runs` to an external directory containing valid artifacts.
    let external_parent = fixture.root.join(".tmp").join("external-symlink-runs");
    fs::create_dir_all(&external_parent).unwrap();
    let mut ext_res = passed_results();
    ext_res["runId"] = json!(pending_id);
    let external_target = write_run(
        &external_parent,
        pending_id,
        full_request(&fixture.root, &test_run_timestamp()),
        Some(ext_res),
    );
    fs::remove_dir_all(&pending_dir).unwrap();
    let native_main_runs = fs::canonicalize(&main_runs).unwrap();
    let native_external_target = fs::canonicalize(&external_target).unwrap();
    crate::tests::engram_child_temp::link_directory(
        &native_main_runs.join(pending_id),
        &native_external_target,
    );

    assert!(
        fixture
            .state
            .refresh_test_runs_from_with_clock("active", &|| t0 + Duration::from_secs(4))
    );
    assert!(
        fixture.state.test_run_entry(pending_id).is_none(),
        "symlink/junction replacing a pending run directory must never be indexed"
    );
    assert!(
        !fixture
            .state
            .inner
            .lock()
            .unwrap()
            .test_runs
            .tracked_dirs
            .pending
            .keys()
            .any(|path| path.file_name().and_then(|n| n.to_str()) == Some(pending_id)),
        "rejected symlink pending path must be retired from tracked_dirs.pending"
    );
    #[cfg(windows)]
    fs::remove_dir(&pending_dir).unwrap();
    #[cfg(unix)]
    fs::remove_file(&pending_dir).unwrap();
}

#[test]
fn pending_symlink_is_rejected_and_retired_with_settled_parent_cache() {
    // Even when the parent `review-runs` directory is cached as settled with an
    // unchanged mtime across the symlink swap (so `active` skips `read_dir`),
    // direct tracked-pending admission still rejects and retires the link.
    let fixture = RunFixture::new("pending-symlink-settled-parent");
    let main_runs = fixture.runs_dir();
    let live_id = "test-pending-sym-settled-live";
    let mut live_res = running_results(Some(std::process::id()));
    live_res["runId"] = json!(live_id);
    write_run(
        &main_runs,
        live_id,
        full_request(&fixture.root, &test_run_timestamp()),
        Some(live_res),
    );
    let t0 = std::time::Instant::now();
    assert!(
        fixture
            .state
            .refresh_test_runs_from_with_clock("initial", &|| t0)
    );

    let pending_id = "test-pending-symlink-settled-target";
    let pending_dir = main_runs.join(pending_id);
    fs::create_dir_all(&pending_dir).unwrap();
    assert!(
        fixture
            .state
            .refresh_test_runs_from_with_clock("active", &|| t0 + Duration::from_secs(2))
    );
    assert!(
        fixture
            .state
            .inner
            .lock()
            .unwrap()
            .test_runs
            .tracked_dirs
            .pending
            .keys()
            .any(|path| path.file_name().and_then(|n| n.to_str()) == Some(pending_id)),
        "empty test-* directory must be tracked as pending"
    );

    let external_parent = fixture
        .root
        .join(".tmp")
        .join("external-symlink-settled-runs");
    fs::create_dir_all(&external_parent).unwrap();
    let mut ext_res = passed_results();
    ext_res["runId"] = json!(pending_id);
    let external_target = write_run(
        &external_parent,
        pending_id,
        full_request(&fixture.root, &test_run_timestamp()),
        Some(ext_res),
    );
    fs::remove_dir_all(&pending_dir).unwrap();
    let native_main_runs = fs::canonicalize(&main_runs).unwrap();
    let native_external_target = fs::canonicalize(&external_target).unwrap();
    crate::tests::engram_child_temp::link_directory(
        &native_main_runs.join(pending_id),
        &native_external_target,
    );

    // Explicitly pin the parent directory as settled with its current stamp so
    // the post-swap `active` tick takes the settled-cache fast path.
    let main_runs_canonical = normalize_user_facing_path(&native_main_runs);
    let preserved_stamp = test_run_dir_stamp(&main_runs_canonical);
    {
        let mut inner = fixture.state.inner.lock().unwrap();
        let cached = inner
            .test_runs
            .dir_cache
            .review_dirs
            .get_mut(&main_runs_canonical)
            .expect("main review-runs cached");
        cached.stamp = preserved_stamp;
        inner
            .test_runs
            .dir_cache
            .mark_review_dir_settled_for_test(&main_runs_canonical);
    }

    assert!(
        fixture
            .state
            .refresh_test_runs_from_with_clock("active", &|| t0 + Duration::from_secs(4))
    );
    assert!(
        fixture.state.test_run_entry(pending_id).is_none(),
        "symlink/junction replacing a pending run directory must never be indexed under a settled parent cache"
    );
    assert!(
        !fixture
            .state
            .inner
            .lock()
            .unwrap()
            .test_runs
            .tracked_dirs
            .pending
            .keys()
            .any(|path| path.file_name().and_then(|n| n.to_str()) == Some(pending_id)),
        "rejected symlink pending path must be retired from tracked_dirs.pending under a settled parent cache"
    );
    #[cfg(windows)]
    fs::remove_dir(&pending_dir).unwrap();
    #[cfg(unix)]
    fs::remove_file(&pending_dir).unwrap();
}

#[test]
fn carried_poll_avoids_spurious_mutable_borrows_and_retires_eligible_checks() {
    struct PollGuard;
    impl Drop for PollGuard {
        fn drop(&mut self) {
            TEST_RUN_DIR_SETTLE_WINDOW_OVERRIDE.with(|slot| slot.set(None));
            TEST_RUN_HOT_REVIEW_DIR_WINDOW_OVERRIDE.with(|slot| slot.set(None));
        }
    }
    let _guard = PollGuard;
    TEST_RUN_DIR_SETTLE_WINDOW_OVERRIDE.with(|slot| slot.set(Some(Duration::ZERO)));
    TEST_RUN_HOT_REVIEW_DIR_WINDOW_OVERRIDE.with(|slot| slot.set(Some(Duration::ZERO)));

    let make_carried = |root: &FsPath,
                        idx: usize,
                        ends_by_report: bool,
                        ended: bool,
                        fenced: bool,
                        started_at: String,
                        run_directory: Option<PathBuf>| {
        let binding = EngramControlWorkBinding {
            root_execution_id: format!("exec-poll-{idx}"),
            work_id: format!("w-poll-{idx}"),
            run_id: format!("run-poll-{idx}"),
            work_revision: 1,
            claim_id: format!("c-poll-{idx}"),
            claim_fence: 1,
        };
        let mut carried = engram_new_carried_check(
            &binding,
            10 + idx as u64,
            EngramTurnCheck {
                host_turn_ref: format!("turn-poll-{idx}"),
                key: format!("key-poll-{idx}"),
                sequence: 1,
                command: EngramCheckCommand {
                    kind: EngramVerificationKind::Test,
                    normalized: "node scripts/test-launcher.mjs focused".to_owned(),
                    simple: true,
                    program: "node".to_owned(),
                    argv: vec![
                        "node".to_owned(),
                        "scripts/test-launcher.mjs".to_owned(),
                        "focused".to_owned(),
                    ],
                    literal_pipe: false,
                    dialect: EngramShellDialect::Unknown,
                    directory: None,
                },
                declared: None,
                target: EngramCheckTarget {
                    root: root.to_path_buf(),
                    directory: root.to_path_buf(),
                    common_dir_key: None,
                },
                toolchain: Arc::default(),
                started_at,
                sandbox: None,
                start_basis: Arc::default(),
                overlapped: false,
                overlap_cause: None,
                fenced_by_outstanding: None,
                runtime_output_cut: false,
                end: None,
                ended_at: None,
                keyed_by_line: false,
            },
            None,
        );
        carried.ends_by_report = ends_by_report;
        if ended {
            carried.terminal_digest = Some(format!("digest-{idx}"));
        }
        if fenced {
            carried.fence = Some("overlap-fence".to_owned());
        }
        carried.run_directory = run_directory;
        carried
    };

    // Part A: Minimal boundary fixture with 1 `ends_by_report` passive session,
    // 1 unexpired fenced passive session, and 1 live polling session placed LAST
    // behind passive history, reading an unchanged running run. Exact operation
    // counts prove passive rows are skipped on both poll phases and the next
    // active rescan stays on fast commit with 0 session scans.
    let fixture = RunFixture::new("carried-poll-minimal");
    let main_runs = fixture.runs_dir();
    let live_id = "test-carried-poll-live";
    let mut live_res = running_results(Some(std::process::id()));
    live_res["runId"] = json!(live_id);
    let live_run_dir = write_run(
        &main_runs,
        live_id,
        full_request(&fixture.root, &test_run_timestamp()),
        Some(live_res),
    );
    let now_ts = test_run_timestamp();

    let (report_session_id, fenced_session_id) = {
        let mut inner = fixture.state.inner.lock().unwrap();
        let report = inner.create_session(
            Agent::Codex,
            Some("Report Carried 0".to_owned()),
            fixture.root.to_string_lossy().into_owned(),
            Some(fixture.project_id.clone()),
            None,
        );
        let r_idx = inner.find_session_index(&report.session.id).unwrap();
        inner.sessions[r_idx].session.status = SessionStatus::Idle;
        inner.sessions[r_idx]
            .engram
            .carried_checks
            .push(make_carried(
                &fixture.root,
                0,
                true,
                false,
                false,
                now_ts.clone(),
                None,
            ));

        let fenced = inner.create_session(
            Agent::Codex,
            Some("Fenced Carried 0".to_owned()),
            fixture.root.to_string_lossy().into_owned(),
            Some(fixture.project_id.clone()),
            None,
        );
        let f_idx = inner.find_session_index(&fenced.session.id).unwrap();
        inner.sessions[f_idx].session.status = SessionStatus::Idle;
        inner.sessions[f_idx]
            .engram
            .carried_checks
            .push(make_carried(
                &fixture.root,
                1,
                false,
                false,
                true,
                now_ts.clone(),
                None,
            ));
        (report.session.id, fenced.session.id)
    };

    // Put the sole live polling session LAST in history, pointing at the
    // known still-running directory so its off-lock read is a pure no-op.
    let live_session_id = {
        let mut inner = fixture.state.inner.lock().unwrap();
        let live = inner.create_session(
            Agent::Codex,
            Some("Live Polling Tail".to_owned()),
            fixture.root.to_string_lossy().into_owned(),
            Some(fixture.project_id.clone()),
            None,
        );
        let l_idx = inner.find_session_index(&live.session.id).unwrap();
        inner.sessions[l_idx].session.status = SessionStatus::Idle;
        inner.sessions[l_idx]
            .engram
            .carried_checks
            .push(make_carried(
                &fixture.root,
                10_000,
                false,
                false,
                false,
                now_ts.clone(),
                Some(live_run_dir.clone()),
            ));
        live.session.id
    };

    let t0 = std::time::Instant::now();
    assert!(
        fixture
            .state
            .refresh_test_runs_from_with_clock("initial", &|| t0)
    );
    assert!(
        fixture
            .state
            .refresh_test_runs_from_with_clock("active", &|| t0 + Duration::from_secs(2))
    );

    let stamp_before = fixture.state.inner.lock().unwrap().sessions.stamp();
    TEST_CARRIED_POLL_SESSIONS_SCANNED.with(|c| c.set(0));
    TEST_CARRIED_POLL_MUTABLE_BORROWS.with(|c| c.set(0));
    TEST_CARRIED_POLL_POST_READ_REINDEXES.with(|c| c.set(0));
    TEST_CARRIED_POLL_POST_READ_NOOPS.with(|c| c.set(0));
    fixture.state.engram_host().test_run_tick();
    let stamp_after = fixture.state.inner.lock().unwrap().sessions.stamp();
    assert_eq!(
        stamp_before, stamp_after,
        "unchanged live poll behind passive history must not mutate inner.sessions"
    );
    let poll_counts = (
        TEST_CARRIED_POLL_SESSIONS_SCANNED.with(|c| c.get()),
        TEST_CARRIED_POLL_MUTABLE_BORROWS.with(|c| c.get()),
        TEST_CARRIED_POLL_POST_READ_REINDEXES.with(|c| c.get()),
        TEST_CARRIED_POLL_POST_READ_NOOPS.with(|c| c.get()),
    );
    assert_eq!(
        poll_counts,
        (2, 0, 0, 1),
        "1 Phase-1 polling session + 1 Phase-2 O(1) slot hit, 0 mutable borrows, 0 reindexes, 1 no-op"
    );

    // The following 2 s active rescan must stay on fast commit with 0 session
    // scans and no dirty-log overflow.
    TEST_RUN_SESSION_WORKDIRS_SCANNED.with(|c| c.set(0));
    TEST_RUN_PROJECTION_SKIPPED_FAST.with(|c| c.set(0));
    assert!(
        fixture
            .state
            .refresh_test_runs_from_with_clock("active", &|| t0 + Duration::from_secs(4))
    );
    assert_eq!(
        (
            TEST_RUN_SESSION_WORKDIRS_SCANNED.with(|c| c.get()),
            TEST_RUN_PROJECTION_SKIPPED_FAST.with(|c| c.get()),
        ),
        (0, 1)
    );

    // Adding a genuinely retirable launcher check AND expiring one fenced
    // check's TTL MUST retire only those two without touching passive rows.
    let expired_ts = (chrono::Utc::now()
        - chrono::TimeDelta::seconds(ENGRAM_CARRIED_CHECK_TTL_SECONDS + 10))
    .to_rfc3339();
    {
        let mut inner = fixture.state.inner.lock().unwrap();
        let r_idx = inner.find_session_index(&report_session_id).unwrap();
        inner.sessions[r_idx]
            .engram
            .carried_checks
            .push(make_carried(
                &fixture.root,
                20_000,
                false,
                true,
                false,
                now_ts.clone(),
                None,
            ));
        let f_idx = inner.find_session_index(&fenced_session_id).unwrap();
        inner.sessions[f_idx].engram.carried_checks[0]
            .check
            .started_at = expired_ts;
    }
    TEST_CARRIED_POLL_MUTABLE_BORROWS.with(|c| c.set(0));
    fixture.state.engram_host().test_run_tick();
    assert_eq!(
        TEST_CARRIED_POLL_MUTABLE_BORROWS.with(|c| c.get()),
        2,
        "poll must take mutable borrows only for the 2 sessions with genuinely retiring checks"
    );
    {
        let inner = fixture.state.inner.lock().unwrap();
        let r_idx = inner.find_session_index(&report_session_id).unwrap();
        assert_eq!(
            inner.sessions[r_idx].engram.carried_checks.len(),
            1,
            "retirable launcher check must be retired while report-ended check stays"
        );
        assert!(inner.sessions[r_idx].engram.carried_checks[0].ends_by_report);
        let f_idx = inner.find_session_index(&fenced_session_id).unwrap();
        assert!(
            inner.sessions[f_idx].engram.carried_checks.is_empty(),
            "expired fenced check must be retired once past TTL"
        );
        let l_idx = inner.find_session_index(&live_session_id).unwrap();
        assert_eq!(
            inner.sessions[l_idx].engram.carried_checks.len(),
            1,
            "live still-running carried check must remain intact"
        );
    }

    // Part B: Reordering or retiring a session between off-lock read and commit
    // must re-resolve by stable session ID and keep results off the wrong session.
    let fixture = RunFixture::new("carried-poll-reorder-and-retire");
    let main_runs = fixture.runs_dir();
    let now_ts = test_run_timestamp();
    let run_a_id = "test-carried-reorder-a";
    let mut run_a_pass = passed_results();
    run_a_pass["runId"] = json!(run_a_id);
    let run_a_dir = write_run(
        &main_runs,
        run_a_id,
        full_request(&fixture.root, &now_ts),
        Some(run_a_pass),
    );
    let (live_id, decoy_id) = {
        let mut inner = fixture.state.inner.lock().unwrap();
        let filler = inner.create_session(
            Agent::Codex,
            Some("Filler".to_owned()),
            fixture.root.to_string_lossy().into_owned(),
            Some(fixture.project_id.clone()),
            None,
        );
        let live = inner.create_session(
            Agent::Codex,
            Some("Live Poll Target".to_owned()),
            fixture.root.to_string_lossy().into_owned(),
            Some(fixture.project_id.clone()),
            None,
        );
        let decoy = inner.create_session(
            Agent::Codex,
            Some("Decoy Next Slot".to_owned()),
            fixture.root.to_string_lossy().into_owned(),
            Some(fixture.project_id.clone()),
            None,
        );
        let _ = filler;
        let live_idx = inner.find_session_index(&live.session.id).unwrap();
        inner.sessions[live_idx]
            .engram
            .carried_checks
            .push(make_carried(
                &fixture.root,
                500,
                false,
                false,
                false,
                now_ts.clone(),
                Some(run_a_dir.clone()),
            ));
        // Give Decoy a passive check with the SAME `(host_turn_ref, sequence)`
        // so an unvalidated slot hint would corrupt Decoy instead of re-resolving.
        let decoy_idx = inner.find_session_index(&decoy.session.id).unwrap();
        inner.sessions[decoy_idx]
            .engram
            .carried_checks
            .push(make_carried(
                &fixture.root,
                500,
                true,
                false,
                false,
                now_ts.clone(),
                None,
            ));
        (live.session.id, decoy.session.id)
    };

    let (paused_rx, release_tx) = install_test_engram_carried_poll_pause(&fixture.state);
    let state_clone = fixture.state.clone();
    let poll_thread = std::thread::spawn(move || {
        TEST_CARRIED_POLL_MUTABLE_BORROWS.with(|c| c.set(0));
        TEST_CARRIED_POLL_POST_READ_REINDEXES.with(|c| c.set(0));
        state_clone.poll_engram_carried_runs();
        (
            TEST_CARRIED_POLL_MUTABLE_BORROWS.with(|c| c.get()),
            TEST_CARRIED_POLL_POST_READ_REINDEXES.with(|c| c.get()),
        )
    });
    paused_rx
        .recv_timeout(crate::TEST_PHASE_DEADLOCK_GUARD)
        .expect("poll paused after off-lock read");
    // Remove Filler at index 0 so Live shifts left and Decoy slides directly
    // into Live's original `session_index`.
    {
        let mut inner = fixture.state.inner.lock().unwrap();
        let _ = inner.sessions.remove(0);
    }
    release_tx.send(()).unwrap();
    let (borrows, reindexes) = poll_thread.join().unwrap();
    assert_eq!(
        reindexes, 1,
        "reordered session must trigger post-read re-resolution by stable session ID"
    );
    assert_eq!(borrows, 1);
    {
        let inner = fixture.state.inner.lock().unwrap();
        let live_idx = inner.find_session_index(&live_id).unwrap();
        let decoy_idx = inner.find_session_index(&decoy_id).unwrap();
        assert!(
            inner.sessions[live_idx].engram.carried_checks.is_empty(),
            "reordered live session must still receive its terminal read and retire"
        );
        assert!(
            inner.sessions[live_idx]
                .engram
                .carried_consumed_runs
                .contains(&run_a_dir),
            "reordered live session must reserve its consumed run"
        );
        assert_eq!(
            inner.sessions[decoy_idx].engram.carried_checks.len(),
            1,
            "decoy session now occupying old slot must remain completely untouched"
        );
        assert!(
            inner.sessions[decoy_idx].engram.carried_checks[0]
                .terminal_digest
                .is_none()
        );
        assert!(
            inner.sessions[decoy_idx]
                .engram
                .carried_consumed_runs
                .is_empty()
        );
    }

    // Subcase: retiring/removing a session while off-lock read is in flight
    // must leave all remaining sessions untouched with 0 mutable borrows.
    let doomed_id = {
        let mut inner = fixture.state.inner.lock().unwrap();
        let doomed = inner.create_session(
            Agent::Codex,
            Some("Doomed Poll Target".to_owned()),
            fixture.root.to_string_lossy().into_owned(),
            Some(fixture.project_id.clone()),
            None,
        );
        let d_idx = inner.find_session_index(&doomed.session.id).unwrap();
        inner.sessions[d_idx]
            .engram
            .carried_checks
            .push(make_carried(
                &fixture.root,
                501,
                false,
                false,
                false,
                now_ts,
                Some(run_a_dir),
            ));
        doomed.session.id
    };
    let (paused_rx, release_tx) = install_test_engram_carried_poll_pause(&fixture.state);
    let state_clone = fixture.state.clone();
    let poll_thread = std::thread::spawn(move || {
        TEST_CARRIED_POLL_MUTABLE_BORROWS.with(|c| c.set(0));
        TEST_CARRIED_POLL_POST_READ_REINDEXES.with(|c| c.set(0));
        state_clone.poll_engram_carried_runs();
        (
            TEST_CARRIED_POLL_MUTABLE_BORROWS.with(|c| c.get()),
            TEST_CARRIED_POLL_POST_READ_REINDEXES.with(|c| c.get()),
        )
    });
    paused_rx
        .recv_timeout(crate::TEST_PHASE_DEADLOCK_GUARD)
        .expect("poll paused for doomed session");
    {
        let mut inner = fixture.state.inner.lock().unwrap();
        let d_idx = inner.find_session_index(&doomed_id).unwrap();
        let _ = inner.sessions.remove(d_idx);
    }
    release_tx.send(()).unwrap();
    let (borrows, reindexes) = poll_thread.join().unwrap();
    assert_eq!(reindexes, 1);
    assert_eq!(
        borrows, 0,
        "removed session during off-lock read must not borrow or mutate any remaining session"
    );

    // Part C: Interleaving a carried poll inside a rescan's off-lock phase
    // must not trigger a false clock-rollback sweep over passive carried rows,
    // while a genuine backward wall-clock step must still re-evaluate actionability.
    let clock_fixture = RunFixture::new("carried-poll-interleave-and-rollback");
    let clock_runs = clock_fixture.runs_dir();
    let clock_now = chrono::Utc::now();
    let clock_now_ts = clock_now.to_rfc3339();
    let running_id = "test-clock-interleave-live";
    let mut running_res = running_results(Some(std::process::id()));
    running_res["runId"] = json!(running_id);
    let running_dir = write_run(
        &clock_runs,
        running_id,
        full_request(&clock_fixture.root, &clock_now_ts),
        Some(running_res),
    );
    let live_clock_idx = {
        let mut inner = clock_fixture.state.inner.lock().unwrap();
        let report = inner.create_session(
            Agent::Codex,
            Some("Clock Passive Report".to_owned()),
            clock_fixture.root.to_string_lossy().into_owned(),
            Some(clock_fixture.project_id.clone()),
            None,
        );
        let r_idx = inner.find_session_index(&report.session.id).unwrap();
        inner.sessions[r_idx].session.status = SessionStatus::Idle;
        inner.sessions[r_idx]
            .engram
            .carried_checks
            .push(make_carried(
                &clock_fixture.root,
                700,
                true,
                false,
                false,
                clock_now_ts.clone(),
                None,
            ));

        let fenced = inner.create_session(
            Agent::Codex,
            Some("Clock Passive Fenced".to_owned()),
            clock_fixture.root.to_string_lossy().into_owned(),
            Some(clock_fixture.project_id.clone()),
            None,
        );
        let f_idx = inner.find_session_index(&fenced.session.id).unwrap();
        inner.sessions[f_idx].session.status = SessionStatus::Idle;
        inner.sessions[f_idx]
            .engram
            .carried_checks
            .push(make_carried(
                &clock_fixture.root,
                701,
                false,
                false,
                true,
                clock_now_ts.clone(),
                None,
            ));

        let live = inner.create_session(
            Agent::Codex,
            Some("Clock Live Poll".to_owned()),
            clock_fixture.root.to_string_lossy().into_owned(),
            Some(clock_fixture.project_id.clone()),
            None,
        );
        let l_idx = inner.find_session_index(&live.session.id).unwrap();
        inner.sessions[l_idx].session.status = SessionStatus::Idle;
        inner.sessions[l_idx]
            .engram
            .carried_checks
            .push(make_carried(
                &clock_fixture.root,
                702,
                false,
                false,
                false,
                clock_now_ts,
                Some(running_dir),
            ));
        l_idx
    };
    // Warm the hot-session cache with an initial rescan.
    assert!(clock_fixture.state.refresh_test_runs_from("initial"));
    // Run a rescan whose off-lock liveness callback interleaves a live carried
    // poll (reading fresh `Utc::now()`). Sampling wall time under `StateInner`
    // keeps `now` monotonic so zero passive carried sessions are rescanned.
    let polled_during_scan = Arc::new(AtomicBool::new(false));
    let polled_flag = Arc::clone(&polled_during_scan);
    let clock_state_for_liveness = clock_fixture.state.clone();
    TEST_RUN_SESSION_WORKDIRS_SCANNED.with(|c| c.set(0));
    assert!(clock_fixture.state.refresh_test_runs_with(
        &move |_, _| {
            if !polled_flag.swap(true, Ordering::SeqCst) {
                clock_state_for_liveness.poll_engram_carried_runs();
            }
            true
        },
        &|_, _| {},
    ));
    assert!(polled_during_scan.load(Ordering::SeqCst));
    assert_eq!(
        TEST_RUN_SESSION_WORKDIRS_SCANNED.with(|c| c.get()),
        0,
        "interleaved carried poll during rescan off-lock phase must not trigger a clock-rollback sweep"
    );

    // Genuine backward wall-clock step: evaluate cache past TTL so the live
    // polling check leaves `polling_carried_sessions`, then step wall time back
    // to `clock_now` and verify actionability is restored.
    let future_past_ttl =
        clock_now + chrono::TimeDelta::seconds(ENGRAM_CARRIED_CHECK_TTL_SECONDS + 10);
    clock_fixture
        .state
        .refresh_test_runs_at_with(future_past_ttl, &|_, _| true, &|_, _| {});
    assert!(
        !clock_fixture
            .state
            .inner
            .lock()
            .unwrap()
            .test_runs
            .hot_session_workdirs_cache
            .polling_carried_sessions
            .contains(&live_clock_idx),
        "live check past TTL must leave polling_carried_sessions"
    );
    clock_fixture
        .state
        .refresh_test_runs_at_with(clock_now, &|_, _| true, &|_, _| {});
    assert!(
        clock_fixture
            .state
            .inner
            .lock()
            .unwrap()
            .test_runs
            .hot_session_workdirs_cache
            .polling_carried_sessions
            .contains(&live_clock_idx),
        "genuine backward wall-clock step must re-evaluate carried-check actionability"
    );
}

#[test]
fn cached_listing_symlink_unsupported_repair_cold_card_unavailable_and_state_only_off_lock() {
    struct R4EdgesGuard;
    impl Drop for R4EdgesGuard {
        fn drop(&mut self) {
            TEST_RUN_DIR_SETTLE_WINDOW_OVERRIDE.with(|slot| slot.set(None));
            TEST_RUN_HOT_REVIEW_DIR_WINDOW_OVERRIDE.with(|slot| slot.set(None));
        }
    }
    let _guard = R4EdgesGuard;
    TEST_RUN_DIR_SETTLE_WINDOW_OVERRIDE.with(|slot| slot.set(Some(Duration::ZERO)));
    TEST_RUN_HOT_REVIEW_DIR_WINDOW_OVERRIDE.with(|slot| slot.set(Some(Duration::ZERO)));

    let fixture = RunFixture::new("r4-edges-combined");
    assert!(fixture.state.ensure_test_run_cards_epoch());
    let owner = running_owner(&fixture, "r4-owner");
    let _parent = running_owner(&fixture, "r4-parent");
    let main_runs = fixture.runs_dir();
    let wt_cached_runs = fixture
        .root
        .join(".git")
        .join("worktrees")
        .join("wt-cached")
        .join("review-runs");
    fs::create_dir_all(&wt_cached_runs).unwrap();

    // 1. Correctable `Unsupported` request (over-limit owner string).
    let unsup_id = "test-unsupported-repair";
    let mut bad_req = full_request(&fixture.root, &test_run_timestamp());
    bad_req["owner"] = json!("x".repeat(TEST_RUN_TEXT_MAX_BYTES + 16));
    let mut unsup_res = passed_results();
    unsup_res["runId"] = json!(unsup_id);
    let unsup_dir = write_run(&main_runs, unsup_id, bad_req, Some(unsup_res));

    // 2. Cached-listing run directory in `wt-cached/review-runs`.
    let cached_sym_id = "test-cached-symlink";
    let mut cached_res = passed_results();
    cached_res["runId"] = json!(cached_sym_id);
    let cached_sym_dir = write_run(
        &wt_cached_runs,
        cached_sym_id,
        full_request(&fixture.root, &test_run_timestamp()),
        Some(cached_res),
    );

    // 3. Failed run with a card that we will make Cold.
    let cold_fail_id = "test-cold-card-unreadable-excerpt";
    let mut fail_req = full_request(&fixture.root, &test_run_timestamp());
    fail_req["owner"] = json!(owner);
    let mut fail_res = passed_results();
    fail_res["runId"] = json!(cold_fail_id);
    fail_res["state"] = json!("failed");
    fail_res["exitCode"] = json!(1);
    fail_res["error"] = json!("cold failure");
    write_run(&main_runs, cold_fail_id, fail_req, Some(fail_res));

    let t0 = std::time::Instant::now();
    fixture
        .state
        .refresh_test_runs_from_with_clock("initial", &|| t0);
    assert!(
        fixture.state.test_run_entry(unsup_id).is_none(),
        "over-limit owner request must be rejected as Unsupported initially"
    );
    assert_eq!(fixture.summary(cached_sym_id).state, TestRunState::Passed);

    // Repair `test-unsupported-repair/request.json` in-place while leaving
    // `main_runs` stamp unchanged; next 10 s periodic sweep must rediscover it.
    let mut fixed_req = full_request(&fixture.root, &test_run_timestamp());
    fixed_req["runId"] = json!(unsup_id);
    fs::write(unsup_dir.join("request.json"), fixed_req.to_string()).unwrap();
    fixture
        .state
        .refresh_test_runs_from_with_clock("active", &|| t0 + TEST_RUN_IDLE_RESCAN_INTERVAL);
    assert_eq!(
        fixture.summary(unsup_id).state,
        TestRunState::Passed,
        "repaired Unsupported request must be rediscovered on periodic sweep without forced scan"
    );

    // Replace `wt-cached/review-runs/test-cached-symlink` with a directory
    // junction pointing outside `review-runs`, keep `wt-cached/review-runs`
    // cached stamp equal, AND add `wt-topo-change` so `.git/worktrees` changes
    // (forcing a per-repo full scan that reuses `wt-cached`'s cached listing).
    let ext_parent = fixture.root.join(".tmp").join("external-cached-sym");
    fs::create_dir_all(&ext_parent).unwrap();
    let mut ext_res = passed_results();
    ext_res["runId"] = json!(cached_sym_id);
    ext_res["state"] = json!("failed");
    ext_res["exitCode"] = json!(1);
    let ext_target = write_run(
        &ext_parent,
        cached_sym_id,
        full_request(&fixture.root, &test_run_timestamp()),
        Some(ext_res),
    );
    fs::remove_dir_all(&cached_sym_dir).unwrap();
    let native_wt_cached = fs::canonicalize(&wt_cached_runs).unwrap();
    let native_ext_target = fs::canonicalize(&ext_target).unwrap();
    crate::tests::engram_child_temp::link_directory(
        &native_wt_cached.join(cached_sym_id),
        &native_ext_target,
    );
    fs::create_dir_all(
        fixture
            .root
            .join(".git")
            .join("worktrees")
            .join("wt-topo-change")
            .join("review-runs"),
    )
    .unwrap();
    let canonical_wt_cached: PathBuf =
        normalize_user_facing_path(&fs::canonicalize(&wt_cached_runs).unwrap())
            .components()
            .collect();
    let canonical_worktrees: PathBuf =
        normalize_user_facing_path(&fs::canonicalize(fixture.root.join(".git/worktrees")).unwrap())
            .components()
            .collect();
    let wt_cached_disk_stamp = test_run_dir_stamp(&canonical_wt_cached);
    {
        let mut inner = fixture.state.inner.lock().unwrap();
        if let Some(cached) = inner
            .test_runs
            .dir_cache
            .review_dirs
            .get_mut(&canonical_wt_cached)
        {
            cached.stamp = wt_cached_disk_stamp;
            inner
                .test_runs
                .dir_cache
                .mark_review_dir_settled_for_test(&canonical_wt_cached);
        }
        // Evict the cached `.git/worktrees` listing while keeping
        // `wt-cached/review-runs` cached so the active tick triggers a
        // per-repo full scan that reuses `wt-cached`'s cached listing.
        inner
            .test_runs
            .dir_cache
            .worktrees
            .remove(&canonical_worktrees);
        inner
            .test_runs
            .dir_cache
            .worktree_sets
            .remove(&canonical_worktrees);
        inner
            .test_runs
            .dir_cache
            .settled_worktree_review_dirs
            .remove(&canonical_worktrees);
    }
    fixture
        .state
        .refresh_test_runs_from_with_clock("active", &|| {
            t0 + TEST_RUN_IDLE_RESCAN_INTERVAL + Duration::from_secs(2)
        });
    assert!(
        fixture.state.test_run_entry(cached_sym_id).is_none(),
        "symlink replacing a cached-listing run dir must be rejected during per-repo full scan"
    );
    #[cfg(windows)]
    fs::remove_dir(&cached_sym_dir).unwrap();
    #[cfg(unix)]
    fs::remove_file(&cached_sym_dir).unwrap();

    // Evict `cold_fail_id`'s card so it is Cold and verify:
    // (a) `test_run_cold_card_run_ids` includes it,
    // (b) `test_run_cards_pending_work` ignores an `Unavailable` entry for it,
    // (c) an off-lock state-only invalidation (`delegations` push) takes
    //     `CutOutcome::CollectOffLock` with `StateInner` unlocked AND performs
    //     0 failure-excerpt reads for the Cold card.
    {
        let mut inner = fixture.state.inner.lock().unwrap();
        let cold_msg_id = inner.test_run_cards[cold_fail_id].message_id.clone();
        inner
            .test_run_cards
            .get_mut(cold_fail_id)
            .unwrap()
            .failure_detail_version = None;
        let idx = inner.find_session_index(&owner).unwrap();
        let pos = inner.sessions[idx]
            .session
            .messages
            .iter()
            .position(|msg| msg.id() == cold_msg_id)
            .unwrap();
        inner.sessions[idx].session.messages.remove(pos);
        inner.sessions[idx].message_start_index = 1;

        // First verify stale `message_positions` falls back cleanly and still
        // classifies the evicted card as Cold.
        TEST_RUN_CARD_LINEAR_SCANS.with(|c| c.set(0));
        assert!(
            test_run_cold_card_run_ids(&inner).contains(cold_fail_id),
            "Cold card must be excluded from off-lock excerpt reads even on stale message_positions"
        );
        assert!(
            TEST_RUN_CARD_LINEAR_SCANS.with(|c| c.get()) >= 1,
            "stale message_positions must fall back to linear scan"
        );
        // With warm `message_positions` (normal production state after trim),
        // both `test_run_cold_card_run_ids` and `test_run_cards_pending_work`
        // must resolve Cold cards in O(1) with zero linear transcript scans.
        let rebuilt = build_message_positions(&inner.sessions[idx].session.messages);
        inner.sessions[idx].message_positions = rebuilt;
        TEST_RUN_CARD_LINEAR_SCANS.with(|c| c.set(0));
        assert!(
            test_run_cold_card_run_ids(&inner).contains(cold_fail_id),
            "Cold card must be excluded from off-lock excerpt reads"
        );
        let mut fake_unavailable = HashMap::new();
        fake_unavailable.insert(cold_fail_id.to_owned(), TestRunCardFailureRead::Unavailable);
        let pending = test_run_cards_pending_work(&inner, &fake_unavailable, chrono::Utc::now());
        assert!(
            !pending.immediate,
            "Unavailable failure excerpt for a Cold card must not force immediate retry"
        );
        assert_eq!(
            TEST_RUN_CARD_LINEAR_SCANS.with(|c| c.get()),
            0,
            "warm message_positions must resolve Cold cards without linear transcript walks"
        );
    }
    // Settle stamps with the Cold card present.
    fixture
        .state
        .refresh_test_runs_from_with_clock("active", &|| {
            t0 + TEST_RUN_IDLE_RESCAN_INTERVAL + Duration::from_secs(4)
        });
    // Trigger a state-only invalidation (hiding the referenced owner session)
    // without touching disk so full off-lock winner collection is exercised.
    {
        let mut inner = fixture.state.inner.lock().unwrap();
        let idx = inner.find_session_index(&owner).unwrap();
        inner.sessions[idx].hidden = true;
    }
    TEST_RUN_COLLECT_SCANNED_OFF_LOCK.with(|c| c.set(0));
    TEST_RUN_PROJECTION_SKIPPED_FAST.with(|c| c.set(0));
    fixture
        .state
        .refresh_test_runs_from_with_clock("active", &|| {
            t0 + TEST_RUN_IDLE_RESCAN_INTERVAL + Duration::from_secs(6)
        });
    assert_eq!(
        TEST_RUN_COLLECT_SCANNED_OFF_LOCK.with(|c| c.get()),
        1,
        "state-only referenced-session invalidation must collect winners off-lock"
    );
    assert_eq!(TEST_RUN_PROJECTION_SKIPPED_FAST.with(|c| c.get()), 0);
}

#[test]
fn recoverable_unknown_cli_run_surfaces_recovery_without_heating_closed_worktree() {
    struct RecoverGuard;
    impl Drop for RecoverGuard {
        fn drop(&mut self) {
            TEST_RUN_DIR_SETTLE_WINDOW_OVERRIDE.with(|slot| slot.set(None));
            TEST_RUN_HOT_REVIEW_DIR_WINDOW_OVERRIDE.with(|slot| slot.set(None));
            TEST_RUN_TERMINAL_REVALIDATION_BATCH_OVERRIDE.with(|slot| slot.set(None));
        }
    }
    let _guard = RecoverGuard;
    TEST_RUN_DIR_SETTLE_WINDOW_OVERRIDE.with(|slot| slot.set(Some(Duration::ZERO)));
    TEST_RUN_HOT_REVIEW_DIR_WINDOW_OVERRIDE.with(|slot| slot.set(Some(Duration::ZERO)));
    TEST_RUN_TERMINAL_REVALIDATION_BATCH_OVERRIDE.with(|slot| slot.set(Some(1)));

    let fixture = RunFixture::new("recoverable-unknown-linked-wt");
    let main_runs = fixture.runs_dir();
    let closed_wt_dir = fixture.root.join(".tmp").join("wt-closed-recover");
    let closed_admin_dir = fixture
        .root
        .join(".git")
        .join("worktrees")
        .join("wt-closed-recover");
    let closed_wt_runs = closed_admin_dir.join("review-runs");
    fs::create_dir_all(&closed_wt_dir).unwrap();
    fs::create_dir_all(&closed_wt_runs).unwrap();
    fs::write(
        closed_wt_dir.join(".git"),
        format!("gitdir: {}\n", closed_admin_dir.display()),
    )
    .unwrap();

    let rec_ts = test_run_timestamp();
    let preceding_id = "test-00-preceding-terminal";
    let mut preceding_res = passed_results();
    preceding_res["runId"] = json!(preceding_id);
    write_run(
        &closed_wt_runs,
        preceding_id,
        full_request(&closed_wt_dir, &rec_ts),
        Some(preceding_res),
    );
    let active_keep_id = "test-01-active-keeper";
    let mut active_keep_res = running_results(Some(std::process::id()));
    active_keep_res["runId"] = json!(active_keep_id);
    let active_keep_dir = write_run(
        &main_runs,
        active_keep_id,
        full_request(&fixture.root, &rec_ts),
        Some(active_keep_res),
    );
    let gone_id = "test-99-recoverable-gone";
    let mut gone_res = json!({
        "runId": gone_id,
        "state": "running",
        "started": rec_ts,
        "pid": 999_999_999u32,
        "stages": []
    });
    gone_res["updatedAt"] = json!(rec_ts);
    let gone_dir = write_run(
        &closed_wt_runs,
        gone_id,
        full_request(&closed_wt_dir, &rec_ts),
        Some(gone_res),
    );

    let live_pid = std::process::id();
    let rec_t0 = std::time::Instant::now();
    // Initial scan confirms `ProcessGone` for `gone_id` in the closed linked
    // worktree while `active_keep_id` in main stays running.
    assert!(
        fixture
            .state
            .refresh_test_runs_with(&move |pid, _| pid == live_pid, &|_, _| {},)
    );
    let gone_before = fixture.summary(gone_id);
    assert_eq!(gone_before.state, TestRunState::Unknown);
    assert_eq!(
        gone_before.unknown_reason,
        Some(TestRunUnknownReason::ProcessGone)
    );

    // Warm an active scan: the closed linked worktree's `review-runs` parent
    // MUST NOT stay in `tracked_dirs.hot_dirs`, and the confirmed-Unknown run
    // MUST stay settled (not in `incremental.active_dirs`, 0 evaluations on
    // unchanged steady-state active ticks).
    assert!(
        fixture
            .state
            .refresh_test_runs_from_with_clock("active", &|| rec_t0 + Duration::from_secs(2))
    );
    let canonical_closed_wt_runs: PathBuf =
        normalize_user_facing_path(&fs::canonicalize(&closed_wt_runs).unwrap())
            .components()
            .collect();
    {
        let inner = fixture.state.inner.lock().unwrap();
        assert!(
            !inner
                .test_runs
                .tracked_dirs
                .hot_dirs
                .contains_key(&canonical_closed_wt_runs),
            "confirmed-Unknown run must not heat its closed linked worktree's parent review-runs"
        );
        assert!(
            !inner
                .test_runs
                .incremental_scan
                .active_dirs
                .iter()
                .any(|dir| dir.file_name().and_then(|n| n.to_str()) == Some(gone_id)),
            "confirmed-Unknown run must stay settled out of incremental.active_dirs"
        );
    }

    // Unchanged active scan skips re-evaluating `gone_id` (only `active_keep_id`
    // is evaluated) and stays on fast commit.
    TEST_RUN_SCANNED_EVALUATIONS.with(|c| c.set(0));
    TEST_RUN_PROJECTION_SKIPPED_FAST.with(|c| c.set(0));
    assert!(
        fixture
            .state
            .refresh_test_runs_from_with_clock("active", &|| rec_t0 + Duration::from_secs(4))
    );
    assert_eq!(
        TEST_RUN_SCANNED_EVALUATIONS.with(|c| c.get()),
        1,
        "unchanged confirmed-Unknown run must not run full evaluation or PID probes per active tick"
    );
    assert_eq!(TEST_RUN_PROJECTION_SKIPPED_FAST.with(|c| c.get()), 1);

    // Simulate local CLI `recover`: atomic temp+rename of terminal `Failed`
    // inside `gone_dir` under an unchanged parent `closed_wt_runs` mtime.
    let mut recovered_res = passed_results();
    recovered_res["runId"] = json!(gone_id);
    recovered_res["state"] = json!("failed");
    recovered_res["exitCode"] = json!(1);
    recovered_res["interrupted"] = json!(true);
    recovered_res["error"] = json!("interrupted: recovered; no stage was rerun");
    let tmp_path = gone_dir.join("results.json.recover.tmp");
    fs::write(&tmp_path, recovered_res.to_string()).unwrap();
    fs::rename(&tmp_path, gone_dir.join("results.json")).unwrap();

    // Very next active tick (no periodic sweep due, parent listing cached,
    // terminal revalidation batch = 1 occupied by `preceding_id`) MUST surface
    // the recovered terminal `Failed` state immediately and retire `gone_dir`
    // from `tracked_dirs.recoverable_unknown` (and keep `pending` empty).
    {
        let inner = fixture.state.inner.lock().unwrap();
        assert!(
            !inner
                .test_runs
                .tracked_dirs
                .pending
                .keys()
                .any(|dir| dir.file_name().and_then(|n| n.to_str()) == Some(gone_id)),
            "settled confirmed-Unknown run must live in bounded recoverable_unknown, not eager pending"
        );
        assert!(
            inner
                .test_runs
                .tracked_dirs
                .recoverable_unknown
                .keys()
                .any(|dir| dir.file_name().and_then(|n| n.to_str()) == Some(gone_id)),
            "settled confirmed-Unknown run must be tracked in recoverable_unknown before recovery"
        );
    }
    assert!(
        fixture
            .state
            .refresh_test_runs_from_with_clock("active", &|| rec_t0 + Duration::from_secs(6))
    );
    let gone_after = fixture.summary(gone_id);
    assert_eq!(
        gone_after.state,
        TestRunState::Failed,
        "recoverable ProcessGone run must surface CLI recovery immediately on the next active scan"
    );
    assert!(gone_after.interrupted);
    {
        let inner = fixture.state.inner.lock().unwrap();
        assert!(
            !inner
                .test_runs
                .tracked_dirs
                .pending
                .keys()
                .any(|dir| dir.file_name().and_then(|n| n.to_str()) == Some(gone_id)),
            "recovered terminal run must not remain in tracked_dirs.pending"
        );
        assert!(
            !inner
                .test_runs
                .tracked_dirs
                .recoverable_unknown
                .keys()
                .any(|dir| dir.file_name().and_then(|n| n.to_str()) == Some(gone_id)),
            "recovered terminal run must be retired from tracked_dirs.recoverable_unknown"
        );
    }

    // Also verify idle watcher discovery: finish `active_keep_id`, add a second
    // confirmed-Unknown run in the closed linked worktree, confirm idle state
    // does not heat `closed_wt_runs`, then verify `test_run_tracked_dirs_changed`
    // triggers on `gone_2_dir` change and surfaces recovery on `"directory-change"`.
    let mut keep_done = passed_results();
    keep_done["runId"] = json!(active_keep_id);
    fs::write(active_keep_dir.join("results.json"), keep_done.to_string()).unwrap();
    let gone_2_id = "test-98-recoverable-idle";
    let mut gone_2_res = json!({
        "runId": gone_2_id,
        "state": "running",
        "started": rec_ts,
        "pid": 999_999_998u32,
        "stages": []
    });
    gone_2_res["updatedAt"] = json!(rec_ts);
    let gone_2_dir = write_run(
        &closed_wt_runs,
        gone_2_id,
        full_request(&closed_wt_dir, &rec_ts),
        Some(gone_2_res),
    );
    assert!(
        !fixture
            .state
            .refresh_test_runs_with(&move |pid, _| pid == live_pid, &|_, _| {},)
    );
    assert_eq!(fixture.summary(gone_2_id).state, TestRunState::Unknown);
    assert!(
        !fixture
            .state
            .inner
            .lock()
            .unwrap()
            .test_runs
            .tracked_dirs
            .hot_dirs
            .contains_key(&canonical_closed_wt_runs),
        "idle confirmed-Unknown run must not heat closed linked worktree parent"
    );
    let mut recovered_2 = passed_results();
    recovered_2["runId"] = json!(gone_2_id);
    recovered_2["state"] = json!("failed");
    recovered_2["exitCode"] = json!(1);
    recovered_2["interrupted"] = json!(true);
    let tmp_2 = gone_2_dir.join("results.json.recover.tmp");
    fs::write(&tmp_2, recovered_2.to_string()).unwrap();
    fs::rename(&tmp_2, gone_2_dir.join("results.json")).unwrap();
    {
        let mut inner = fixture.state.inner.lock().unwrap();
        assert!(
            !inner
                .test_runs
                .tracked_dirs
                .pending
                .keys()
                .any(|dir| dir.file_name().and_then(|n| n.to_str()) == Some(gone_2_id)),
            "idle confirmed-Unknown run must not live in eager tracked_dirs.pending"
        );
        let mut adjusted = false;
        for (dir, stamp) in &mut inner.test_runs.tracked_dirs.recoverable_unknown {
            if dir.file_name().and_then(|n| n.to_str()) == Some(gone_2_id) {
                *stamp = stamp.and_then(|ts| ts.checked_sub(Duration::from_secs(2)));
                adjusted = true;
            }
        }
        assert!(
            adjusted,
            "idle confirmed-Unknown run must be present in tracked_dirs.recoverable_unknown"
        );
    }
    assert!(
        fixture.state.test_run_tracked_dirs_changed(),
        "idle watcher must detect run-directory stamp change on recoverable Unknown run"
    );
    assert!(
        !fixture
            .state
            .refresh_test_runs_from_with_clock("directory-change", &|| {
                rec_t0 + Duration::from_secs(8)
            })
    );
    assert_eq!(
        fixture.summary(gone_2_id).state,
        TestRunState::Failed,
        "idle directory-change rescan must surface recovered terminal Failed state"
    );
    assert!(
        !fixture
            .state
            .inner
            .lock()
            .unwrap()
            .test_runs
            .tracked_dirs
            .recoverable_unknown
            .keys()
            .any(|dir| dir.file_name().and_then(|n| n.to_str()) == Some(gone_2_id)),
        "recovered idle run must be retired from tracked_dirs.recoverable_unknown"
    );
}

#[test]
fn settled_unknown_history_stays_bounded_with_zero_pid_probes_on_active_and_idle_ticks() {
    struct UnknownBudgetGuard;
    impl Drop for UnknownBudgetGuard {
        fn drop(&mut self) {
            TEST_RUN_DIR_SETTLE_WINDOW_OVERRIDE.with(|slot| slot.set(None));
            TEST_RUN_HOT_REVIEW_DIR_WINDOW_OVERRIDE.with(|slot| slot.set(None));
            TEST_RUN_TERMINAL_REVALIDATION_BATCH_OVERRIDE.with(|slot| slot.set(None));
            TEST_RUN_UNKNOWN_PROBE_BUDGET_OVERRIDE.with(|slot| slot.set(None));
        }
    }
    let _guard = UnknownBudgetGuard;
    TEST_RUN_DIR_SETTLE_WINDOW_OVERRIDE.with(|slot| slot.set(Some(Duration::ZERO)));
    TEST_RUN_HOT_REVIEW_DIR_WINDOW_OVERRIDE.with(|slot| slot.set(Some(Duration::ZERO)));
    TEST_RUN_TERMINAL_REVALIDATION_BATCH_OVERRIDE.with(|slot| slot.set(Some(1)));
    TEST_RUN_UNKNOWN_PROBE_BUDGET_OVERRIDE.with(|slot| slot.set(Some(1)));

    // Single minimal boundary fixture crossing cap 1: 2 settled Unknown runs
    // under `TEST_RUN_UNKNOWN_PROBE_BUDGET_OVERRIDE = Some(1)` + 1 active run.
    let fixture = RunFixture::new("settled-unknown-bounded-minimal");
    let main_runs = fixture.runs_dir();
    let closed_wt_dir = fixture.root.join(".tmp").join("wt-closed-unknown-history");
    let closed_admin_dir = fixture
        .root
        .join(".git")
        .join("worktrees")
        .join("wt-closed-unknown-history");
    let closed_wt_runs = closed_admin_dir.join("review-runs");
    fs::create_dir_all(&closed_wt_dir).unwrap();
    fs::create_dir_all(&closed_wt_runs).unwrap();
    fs::write(
        closed_wt_dir.join(".git"),
        format!("gitdir: {}\n", closed_admin_dir.display()),
    )
    .unwrap();
    let live_pid = std::process::id();
    let ts = test_run_timestamp();

    let active_id = "test-00-active-keep";
    let mut active_res = running_results(Some(live_pid));
    active_res["runId"] = json!(active_id);
    let active_dir = write_run(
        &main_runs,
        active_id,
        full_request(&fixture.root, &ts),
        Some(active_res),
    );

    let mut unknown_dirs = Vec::new();
    for idx in 0..2 {
        let run_id = format!("test-{:02}-settled-unknown", idx + 1);
        let mut res = json!({
            "runId": run_id,
            "state": "running",
            "started": ts,
            "pid": 999_999_900u32 + idx as u32,
            "stages": []
        });
        res["updatedAt"] = json!(ts);
        let dir = write_run(
            &closed_wt_runs,
            &run_id,
            full_request(&closed_wt_dir, &ts),
            Some(res),
        );
        unknown_dirs.push((run_id, dir));
    }

    let dead_pid_probes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let dead_pid_probes_cb = dead_pid_probes.clone();
    let revived_pid = Arc::new(std::sync::atomic::AtomicU32::new(0));
    let revived_pid_cb = revived_pid.clone();
    let liveness = move |pid: u32, _written: Option<std::time::SystemTime>| -> bool {
        if pid == live_pid || pid == revived_pid_cb.load(std::sync::atomic::Ordering::Relaxed) {
            true
        } else {
            dead_pid_probes_cb.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            false
        }
    };

    let t0 = std::time::Instant::now();
    assert!(
        fixture
            .state
            .refresh_test_runs_from_with_liveness_and_clock("initial", &liveness, &|| t0)
    );
    for (run_id, _) in &unknown_dirs {
        assert_eq!(fixture.summary(run_id).state, TestRunState::Unknown);
    }
    // Warm one active scan so caches and tracked dirs settle.
    assert!(
        fixture
            .state
            .refresh_test_runs_from_with_liveness_and_clock("active", &liveness, &|| t0
                + Duration::from_secs(2),)
    );
    {
        let inner = fixture.state.inner.lock().unwrap();
        assert!(
            inner.test_runs.tracked_dirs.pending.is_empty(),
            "settled confirmed-Unknown runs must not accumulate in eager pending"
        );
        assert_eq!(inner.test_runs.tracked_dirs.recoverable_unknown.len(), 2);
    }

    // 1. Steady-state active tick: only 1 of the 2 settled Unknown runs is
    // probed (budget = 1 -> 1 results.json stat + 2 active stats = 3 file stats;
    // 1 active evaluation; 0 PID probes).
    dead_pid_probes.store(0, std::sync::atomic::Ordering::Relaxed);
    TEST_RUN_LOCK_TRACKED_OPS.with(|c| c.set(0));
    TEST_RUN_DIR_STATS.with(|c| c.set(0));
    TEST_RUN_FILE_STATS.with(|c| c.set(0));
    TEST_RUN_SCANNED_EVALUATIONS.with(|c| c.set(0));
    assert!(
        fixture
            .state
            .refresh_test_runs_from_with_liveness_and_clock("active", &liveness, &|| t0
                + Duration::from_secs(4),)
    );
    assert_eq!(
        dead_pid_probes.load(std::sync::atomic::Ordering::Relaxed),
        0,
        "unchanged settled Unknown runs must not call PID liveness probes on active ticks"
    );
    assert_eq!(
        TEST_RUN_FILE_STATS.with(|c| c.get()),
        3,
        "active tick must stat only 1 active run (2) + 1 budgeted Unknown run (1) = 3, deferring the 2nd Unknown run"
    );
    assert_eq!(
        TEST_RUN_SCANNED_EVALUATIONS.with(|c| c.get()),
        1,
        "only the 1 active run is evaluated on unchanged active ticks"
    );

    // 2. Periodic revalidation sweep (+12 s) where `revalidation_batch` cap is 1:
    // PID probes remain bounded to <= 1 even with 2 settled Unknown runs.
    dead_pid_probes.store(0, std::sync::atomic::Ordering::Relaxed);
    assert!(
        fixture
            .state
            .refresh_test_runs_from_with_liveness_and_clock("active", &liveness, &|| t0
                + Duration::from_secs(12),)
    );
    assert!(
        dead_pid_probes.load(std::sync::atomic::Ordering::Relaxed) <= 1,
        "periodic revalidation must bound PID liveness probes to the revalidation batch budget"
    );

    // 3. Transition to idle and verify `test_run_tracked_dirs_changed` probes
    // only 1 of the 2 settled Unknown runs (hot_dirs + 1 cold dir + 1 unknown = 4).
    let mut active_done = passed_results();
    active_done["runId"] = json!(active_id);
    fs::write(active_dir.join("results.json"), active_done.to_string()).unwrap();
    assert!(
        !fixture
            .state
            .refresh_test_runs_from_with_liveness_and_clock("active", &liveness, &|| t0
                + Duration::from_secs(14),)
    );
    let expected_idle_probes = {
        let inner = fixture.state.inner.lock().unwrap();
        // hot_dirs (.git/worktrees + main review-runs) + 1 cold linked worktree
        // review-runs + 1 budgeted recoverable_unknown run (not 2!).
        inner.test_runs.tracked_dirs.hot_dirs.len() + 1 + 1
    };
    TEST_RUN_LOCK_TRACKED_OPS.with(|c| c.set(0));
    TEST_RUN_DIR_STATS.with(|c| c.set(0));
    assert!(!fixture.state.test_run_tracked_dirs_changed());
    assert_eq!(
        TEST_RUN_LOCK_TRACKED_OPS.with(|c| c.get()),
        expected_idle_probes,
        "idle probe batch must cap recoverable_unknown to budget=1 instead of probing both Unknown runs"
    );
    assert_eq!(
        TEST_RUN_DIR_STATS.with(|c| c.get()),
        expected_idle_probes,
        "idle probe dir stats must match the exact bounded batch size"
    );

    // 4. Recover `unknown_dirs[0]` while `unknown_dirs[1]` remains settled:
    // `apply_scan` removes only the recovered entry via BTreeMap range rotation
    // (0 extra lock_ops for rebuilding an order vector over remaining entries).
    let (first_id, first_dir) = &unknown_dirs[0];
    let mut recovered = passed_results();
    recovered["runId"] = json!(first_id);
    recovered["state"] = json!("failed");
    recovered["exitCode"] = json!(1);
    recovered["interrupted"] = json!(true);
    let tmp_path = first_dir.join("results.json.recover.tmp");
    fs::write(&tmp_path, recovered.to_string()).unwrap();
    fs::rename(&tmp_path, first_dir.join("results.json")).unwrap();
    fixture
        .state
        .inner
        .lock()
        .unwrap()
        .test_runs
        .tracked_dirs
        .recoverable_unknown_cursor = None;
    let hot_count = fixture
        .state
        .inner
        .lock()
        .unwrap()
        .test_runs
        .tracked_dirs
        .hot_dirs
        .len();
    TEST_RUN_LOCK_TRACKED_OPS.with(|c| c.set(0));
    let _ = fixture
        .state
        .refresh_test_runs_from_with_liveness_and_clock("active", &liveness, &|| {
            t0 + Duration::from_secs(16)
        });
    assert_eq!(
        fixture.summary(first_id).state,
        TestRunState::Failed,
        "bounded rotating recoverable_unknown probe must surface CLI recovery"
    );
    // Exact lock_ops: next_unknown_probe_batch (1) + apply_scan hot_dirs (hot_count)
    // + apply_scan tracked updates (hot_count) + recoverable_unknown_remove (1).
    // Rebuilding a Vec over remaining entries would add `recoverable_unknown.len()`.
    assert_eq!(
        TEST_RUN_LOCK_TRACKED_OPS.with(|c| c.get()),
        1 + hot_count * 2 + 1,
        "recovering one run must not rebuild an order vector over remaining settled Unknown entries"
    );

    // 5. Verify liveness recovery boundary (e.g. after a Linux wall-clock
    // correction makes the writer PID observable again): both bounded rotating
    // periodic revalidation and an explicit forced refresh clear `ProcessGone`.
    let (second_id, _) = &unknown_dirs[1];
    revived_pid.store(999_999_901u32, std::sync::atomic::Ordering::Relaxed);
    let mut revived = false;
    for step in 0..4 {
        let _ = fixture
            .state
            .refresh_test_runs_from_with_liveness_and_clock("active", &liveness, &|| {
                t0 + Duration::from_secs(26 + step * 10)
            });
        if fixture.summary(second_id).state == TestRunState::Running {
            revived = true;
            break;
        }
    }
    assert!(
        revived,
        "bounded periodic revalidation must clear ProcessGone when liveness becomes observable again"
    );
    // Re-confirm ProcessGone, then verify an explicit forced refresh (`direct`)
    // also re-checks liveness and restores `Running` immediately.
    revived_pid.store(0, std::sync::atomic::Ordering::Relaxed);
    assert!(
        !fixture
            .state
            .refresh_test_runs_from_with_liveness_and_clock("active", &liveness, &|| t0
                + Duration::from_secs(70),)
    );
    assert_eq!(fixture.summary(second_id).state, TestRunState::Unknown);
    revived_pid.store(999_999_901u32, std::sync::atomic::Ordering::Relaxed);
    assert!(
        fixture
            .state
            .refresh_test_runs_from_with_liveness_and_clock("direct", &liveness, &|| t0
                + Duration::from_secs(72),)
    );
    assert_eq!(
        fixture.summary(second_id).state,
        TestRunState::Running,
        "explicit forced refresh must re-check liveness and clear ProcessGone"
    );
}

#[test]
fn transient_run_dir_metadata_error_preserves_live_run_and_recovers() {
    struct MetaErrGuard;
    impl Drop for MetaErrGuard {
        fn drop(&mut self) {
            TEST_RUN_DIR_SETTLE_WINDOW_OVERRIDE.with(|slot| slot.set(None));
            TEST_RUN_HOT_REVIEW_DIR_WINDOW_OVERRIDE.with(|slot| slot.set(None));
            TEST_RUN_SYMLINK_METADATA_ERROR_PATH.with(|slot| *slot.borrow_mut() = None);
        }
    }
    let _guard = MetaErrGuard;
    TEST_RUN_DIR_SETTLE_WINDOW_OVERRIDE.with(|slot| slot.set(Some(Duration::ZERO)));
    TEST_RUN_HOT_REVIEW_DIR_WINDOW_OVERRIDE.with(|slot| slot.set(Some(Duration::ZERO)));

    let fixture = RunFixture::new("transient-metadata-err");
    let main_runs = fixture.runs_dir();
    let live_pid = std::process::id();
    let ts = test_run_timestamp();
    let live_id = "test-transient-meta-live";
    let mut live_res = running_results(Some(live_pid));
    live_res["runId"] = json!(live_id);
    let live_dir = write_run(
        &main_runs,
        live_id,
        full_request(&fixture.root, &ts),
        Some(live_res),
    );
    let canonical_live_dir: PathBuf =
        normalize_user_facing_path(&fs::canonicalize(&live_dir).unwrap())
            .components()
            .collect();

    let t0 = std::time::Instant::now();
    assert!(
        fixture
            .state
            .refresh_test_runs_from_with_clock("initial", &|| t0)
    );
    assert_eq!(fixture.summary(live_id).state, TestRunState::Running);

    // Write terminal `Passed` results BEFORE the error scans so that observing
    // `Running` during the injected `Inconclusive` scans proves admission error
    // handling prevented re-reading and preserved the cached state.
    let mut done_res = passed_results();
    done_res["runId"] = json!(live_id);
    fs::write(live_dir.join("results.json"), done_res.to_string()).unwrap();

    TEST_RUN_SYMLINK_METADATA_ERROR_PATH
        .with(|slot| *slot.borrow_mut() = Some(canonical_live_dir.clone()));
    // Cached-listing full-mode (`directory-change`) Inconclusive must carry
    // forward cached `Running` verbatim even if the writer already exited
    // after writing `Passed` (never recomputing `state_at` -> `Unknown`).
    assert!(
        fixture
            .state
            .refresh_test_runs_from_with_liveness_and_clock(
                "directory-change",
                &|_, _| false,
                &|| t0 + Duration::from_secs(2),
            )
    );
    let live_full_mode = fixture.summary(live_id);
    assert_eq!(
        live_full_mode.state,
        TestRunState::Running,
        "full-mode Inconclusive must carry forward cached Running state even after writer exit"
    );
    assert_eq!(live_full_mode.unknown_reason, None);

    // Incremental active scan under the same Inconclusive fault must ALSO block
    // reading and preserve cached `Running` state.
    assert!(
        fixture
            .state
            .refresh_test_runs_from_with_clock("active", &|| t0 + Duration::from_secs(3))
    );
    assert_eq!(
        fixture.summary(live_id).state,
        TestRunState::Running,
        "transient metadata error must block reading and preserve cached Running state instead of evicting or reading past the fault"
    );

    // Clear the injected error without rewriting any file; the next active
    // scan must immediately read the already-written `Passed` results.
    TEST_RUN_SYMLINK_METADATA_ERROR_PATH.with(|slot| *slot.borrow_mut() = None);
    assert!(
        !fixture
            .state
            .refresh_test_runs_from_with_clock("active", &|| t0 + Duration::from_secs(4))
    );
    assert_eq!(
        fixture.summary(live_id).state,
        TestRunState::Passed,
        "live run must recover cleanly and publish Passed once the transient metadata error clears"
    );

    // Full-mode `Inconclusive` on a confirmed `ProcessGone` run must preserve
    // `ProcessGone` (not `ResultsUnreadable`) and keep it settled out of
    // `active_dirs` and `pending`.
    let gone_id = "test-transient-meta-gone";
    let mut gone_res = json!({
        "runId": gone_id,
        "state": "running",
        "started": ts,
        "pid": 999_999_997u32,
        "stages": []
    });
    gone_res["updatedAt"] = json!(ts);
    let gone_dir = write_run(
        &main_runs,
        gone_id,
        full_request(&fixture.root, &ts),
        Some(gone_res),
    );
    let canonical_gone_dir: PathBuf =
        normalize_user_facing_path(&fs::canonicalize(&gone_dir).unwrap())
            .components()
            .collect();
    assert!(
        !fixture
            .state
            .refresh_test_runs_with(&move |pid, _| pid == live_pid, &|_, _| {},)
    );
    assert_eq!(
        fixture.summary(gone_id).unknown_reason,
        Some(TestRunUnknownReason::ProcessGone)
    );
    // Write terminal `Passed` results BEFORE the full-mode (`directory-change`)
    // Inconclusive scan so preserving `Unknown`/`ProcessGone` proves the
    // `!incremental_mode` admission fault path actually executed and kept
    // `ProcessGone` instead of reading `Passed` or misreporting `ResultsUnreadable`.
    let mut gone_done = passed_results();
    gone_done["runId"] = json!(gone_id);
    fs::write(gone_dir.join("results.json"), gone_done.to_string()).unwrap();
    TEST_RUN_SYMLINK_METADATA_ERROR_PATH
        .with(|slot| *slot.borrow_mut() = Some(canonical_gone_dir.clone()));
    assert!(
        !fixture
            .state
            .refresh_test_runs_from_with_liveness_and_clock(
                "directory-change",
                &move |pid, _| pid == live_pid,
                &|| t0 + Duration::from_secs(5),
            )
    );
    let gone_during_err = fixture.summary(gone_id);
    assert_eq!(gone_during_err.state, TestRunState::Unknown);
    assert_eq!(
        gone_during_err.unknown_reason,
        Some(TestRunUnknownReason::ProcessGone),
        "full-mode Inconclusive must preserve ProcessGone instead of misreporting ResultsUnreadable"
    );
    {
        let inner = fixture.state.inner.lock().unwrap();
        assert!(
            !inner
                .test_runs
                .incremental_scan
                .active_dirs
                .contains(&canonical_gone_dir),
            "full-mode Inconclusive on a settled Unknown run must keep it settled out of active_dirs"
        );
        assert!(
            !inner
                .test_runs
                .tracked_dirs
                .pending
                .contains_key(&canonical_gone_dir),
            "full-mode Inconclusive on a settled Unknown run must not push it into eager pending"
        );
    }
    // Verify no-follow admission runs BEFORE metadata-following stamp helpers
    // on both active (`UnknownProbe`) and idle (`test_run_tracked_dirs_changed`)
    // settled-Unknown probes: while `canonical_gone_dir` returns Inconclusive,
    // neither `test_run_file_stamp(results.json)` nor `test_run_dir_stamp` is
    // followed on the faulted run dir.
    TEST_RUN_FILE_STATS.with(|c| c.set(0));
    assert!(
        !fixture
            .state
            .refresh_test_runs_from_with_liveness_and_clock(
                "active",
                &move |pid, _| pid == live_pid,
                &|| t0 + Duration::from_secs(5),
            )
    );
    assert_eq!(
        TEST_RUN_FILE_STATS.with(|c| c.get()),
        0,
        "settled-Unknown active probe must check no-follow admission before statting results.json"
    );
    let baseline_idle_dir_stats = {
        let inner = fixture.state.inner.lock().unwrap();
        inner.test_runs.tracked_dirs.hot_dirs.len()
    };
    TEST_RUN_DIR_STATS.with(|c| c.set(0));
    assert!(
        fixture.state.test_run_tracked_dirs_changed(),
        "idle probe must surface Inconclusive/Rejected run dir without following metadata"
    );
    assert_eq!(
        TEST_RUN_DIR_STATS.with(|c| c.get()),
        baseline_idle_dir_stats,
        "idle probe must check no-follow admission before calling fs::metadata on the run dir"
    );
    // Drain the queued dirty probe before moving to the persistent-exhaustion check.
    fixture
        .state
        .inner
        .lock()
        .unwrap()
        .test_runs
        .tracked_dirs
        .dirty_probe_dirs
        .clear();
    TEST_RUN_SYMLINK_METADATA_ERROR_PATH.with(|slot| *slot.borrow_mut() = None);

    // Persistent `Inconclusive` errors on a live run must exhaust the bounded
    // retry budget (`TEST_RUN_REGISTERED_DIR_RETRY_LIMIT`) and evict the run
    // instead of pinning `Running` forever.
    let stuck_id = "test-persistent-meta-stuck";
    let mut stuck_res = running_results(Some(live_pid));
    stuck_res["runId"] = json!(stuck_id);
    let stuck_dir = write_run(
        &main_runs,
        stuck_id,
        full_request(&fixture.root, &ts),
        Some(stuck_res),
    );
    let canonical_stuck_dir: PathBuf =
        normalize_user_facing_path(&fs::canonicalize(&stuck_dir).unwrap())
            .components()
            .collect();
    assert!(
        fixture
            .state
            .refresh_test_runs_from_with_clock("initial", &|| t0 + Duration::from_secs(6))
    );
    assert_eq!(fixture.summary(stuck_id).state, TestRunState::Running);
    TEST_RUN_SYMLINK_METADATA_ERROR_PATH
        .with(|slot| *slot.borrow_mut() = Some(canonical_stuck_dir.clone()));
    for attempt in 1..=TEST_RUN_REGISTERED_DIR_RETRY_LIMIT {
        let active = fixture
            .state
            .refresh_test_runs_from_with_clock("active", &|| {
                t0 + Duration::from_secs(6 + u64::from(attempt) * 2)
            });
        assert!(
            active,
            "live run must stay preserved through retry attempt {attempt}"
        );
        assert_eq!(fixture.summary(stuck_id).state, TestRunState::Running);
    }
    // Next scan exceeds `TEST_RUN_REGISTERED_DIR_RETRY_LIMIT` and evicts the run.
    let active_after_exhaust = fixture
        .state
        .refresh_test_runs_from_with_clock("active", &|| {
            t0 + Duration::from_secs(6 + u64::from(TEST_RUN_REGISTERED_DIR_RETRY_LIMIT + 1) * 2)
        });
    assert!(
        !active_after_exhaust,
        "persistent Inconclusive metadata error must stop pinning Running once retry budget exhausts"
    );
    assert!(
        fixture.state.test_run_entry(stuck_id).is_none(),
        "persistently unreadable run must be evicted from live indexed entries after retry budget exhausts"
    );
    assert!(
        !fixture
            .state
            .inner
            .lock()
            .unwrap()
            .test_runs
            .incremental_scan
            .active_dirs
            .contains(&canonical_stuck_dir),
        "evicted run must not remain in incremental_scan.active_dirs"
    );
    assert!(
        !fixture
            .state
            .inner
            .lock()
            .unwrap()
            .test_runs
            .tracked_dirs
            .pending
            .contains_key(&canonical_stuck_dir),
        "evicted run must not remain in tracked_dirs.pending"
    );
    assert!(
        fixture
            .state
            .inner
            .lock()
            .unwrap()
            .test_runs
            .incremental_scan
            .unsupported_dirs
            .contains_key(&canonical_stuck_dir),
        "exhausted run dir must stay parked in bounded periodic revalidation"
    );

    // Restore access and write terminal `Passed` inside the same run directory
    // while keeping parent `main_runs` stamp/listing unchanged: a normal
    // periodic background scan (no forced scan) MUST rediscover `Passed`.
    let mut stuck_done = passed_results();
    stuck_done["runId"] = json!(stuck_id);
    fs::write(stuck_dir.join("results.json"), stuck_done.to_string()).unwrap();
    TEST_RUN_SYMLINK_METADATA_ERROR_PATH.with(|slot| *slot.borrow_mut() = None);
    let _ = fixture
        .state
        .refresh_test_runs_from_with_clock("active", &|| {
            t0 + Duration::from_secs(
                6 + u64::from(TEST_RUN_REGISTERED_DIR_RETRY_LIMIT + 1) * 2 + 12,
            )
        });
    assert_eq!(
        fixture.summary(stuck_id).state,
        TestRunState::Passed,
        "clearing metadata fault after retry exhaustion must rediscover terminal Passed on bounded periodic revalidation without a forced scan"
    );
}

#[test]
fn failure_card_excerpt_read_checks_admission_and_retries_after_inconclusive() {
    struct ExcerptAdmissionGuard;
    impl Drop for ExcerptAdmissionGuard {
        fn drop(&mut self) {
            TEST_RUN_DIR_SETTLE_WINDOW_OVERRIDE.with(|slot| slot.set(None));
            TEST_RUN_HOT_REVIEW_DIR_WINDOW_OVERRIDE.with(|slot| slot.set(None));
            TEST_RUN_SYMLINK_METADATA_ERROR_PATH.with(|slot| *slot.borrow_mut() = None);
            crate::TEST_HISTORY_EXCERPT.with(|slot| *slot.borrow_mut() = None);
        }
    }
    let _guard = ExcerptAdmissionGuard;
    TEST_RUN_DIR_SETTLE_WINDOW_OVERRIDE.with(|slot| slot.set(Some(Duration::ZERO)));
    TEST_RUN_HOT_REVIEW_DIR_WINDOW_OVERRIDE.with(|slot| slot.set(Some(Duration::ZERO)));

    let fixture = RunFixture::new("excerpt-admission-grace");
    assert!(fixture.state.ensure_test_run_cards_epoch());
    let owner = running_owner(&fixture, "excerpt-owner");
    let main_runs = fixture.runs_dir();
    let ts = test_run_timestamp();

    let fail_id = "test-failed-card-admission";
    let mut fail_req = full_request(&fixture.root, &ts);
    fail_req["owner"] = json!(owner);
    let mut fail_res = passed_results();
    fail_res["runId"] = json!(fail_id);
    fail_res["state"] = json!("failed");
    fail_res["exitCode"] = json!(1);
    fail_res["stages"] = json!([{
        "name": "rust-tests",
        "state": "failed",
        "code": 1,
        "diagnostics": { "text": "boom failure excerpt", "truncated": false }
    }]);
    let fail_dir = write_run(&main_runs, fail_id, fail_req, Some(fail_res));
    let canonical_fail_dir: PathBuf =
        normalize_user_facing_path(&fs::canonicalize(&fail_dir).unwrap())
            .components()
            .collect();

    let t0 = std::time::Instant::now();
    fixture
        .state
        .refresh_test_runs_from_with_clock("initial", &|| t0);
    assert_eq!(fixture.summary(fail_id).state, TestRunState::Failed);
    {
        let mut inner = fixture.state.inner.lock().unwrap();
        let card = inner
            .test_run_cards
            .get_mut(fail_id)
            .expect("resident failure card must exist");
        assert!(card.failure_detail_version.is_some());
        card.failure_detail_version = None;
    }

    let observed = Arc::new(std::sync::Mutex::new(Vec::<(bool, bool)>::new()));
    let observed_cb = observed.clone();
    crate::TEST_HISTORY_EXCERPT.with(|slot| {
        *slot.borrow_mut() = Some(Box::new(move |_dir, read| {
            let is_read = matches!(read, TestRunCardFailureRead::Read { .. });
            let is_unavailable = matches!(read, TestRunCardFailureRead::Unavailable);
            observed_cb.lock().unwrap().push((is_read, is_unavailable));
        }));
    });

    // Cached-listing full-mode scan under `Inconclusive` preserves cached
    // `Failed` row, MUST NOT open `results.json` for the failure excerpt, and
    // leaves `failure_detail_version` unset (pending retry).
    TEST_RUN_SYMLINK_METADATA_ERROR_PATH
        .with(|slot| *slot.borrow_mut() = Some(canonical_fail_dir.clone()));
    fixture
        .state
        .refresh_test_runs_from_with_clock("directory-change", &|| t0 + Duration::from_secs(2));
    assert_eq!(fixture.summary(fail_id).state, TestRunState::Failed);
    {
        let reads = observed.lock().unwrap();
        assert_eq!(
            reads.as_slice(),
            &[(false, true)],
            "Inconclusive admission must return Unavailable instead of reading results.json"
        );
    }
    assert!(
        fixture
            .state
            .inner
            .lock()
            .unwrap()
            .test_run_cards
            .get(fail_id)
            .unwrap()
            .failure_detail_version
            .is_none(),
        "failure_detail_version must remain pending while admission is Inconclusive"
    );

    // Clear the metadata fault: the very next active scan retries the pending
    // card excerpt and populates `failure_detail_version`.
    observed.lock().unwrap().clear();
    TEST_RUN_SYMLINK_METADATA_ERROR_PATH.with(|slot| *slot.borrow_mut() = None);
    fixture
        .state
        .refresh_test_runs_from_with_clock("active", &|| t0 + Duration::from_secs(4));
    {
        let reads = observed.lock().unwrap();
        assert_eq!(
            reads.as_slice(),
            &[(true, false)],
            "clearing admission fault must read and populate the pending failure excerpt"
        );
    }
    assert!(
        fixture
            .state
            .inner
            .lock()
            .unwrap()
            .test_run_cards
            .get(fail_id)
            .unwrap()
            .failure_detail_version
            .is_some(),
        "failure_detail_version must be populated once admission succeeds"
    );
}

#[test]
fn tracked_dirs_apply_scan_parent_removal_prunes_only_removed_parent_unknowns() {
    let mut tracked = TestRunTrackedDirs::default();
    let common = PathBuf::from("repo-common");
    let parent_a = common.join("worktrees").join("wt-a").join("review-runs");
    let parent_b = common.join("worktrees").join("wt-b").join("review-runs");
    let parent_empty = common
        .join("worktrees")
        .join("wt-empty")
        .join("review-runs");
    let a_child_1 = parent_a.join("test-a-1");
    let a_child_2 = parent_a.join("test-a-2");
    let b_child_1 = parent_b.join("test-b-1");
    let mut by_parent = BTreeMap::new();
    by_parent.insert(parent_a.clone(), None);
    by_parent.insert(parent_b.clone(), None);
    by_parent.insert(parent_empty.clone(), None);
    tracked.by_common.insert(common.clone(), by_parent);
    let current_commons = HashSet::from([common.clone()]);
    tracked.apply_scan(
        &current_commons,
        Vec::new(),
        BTreeMap::new(),
        false,
        vec![
            (a_child_1.clone(), None),
            (a_child_2.clone(), None),
            (b_child_1.clone(), None),
        ],
        Vec::new(),
    );
    assert_eq!(tracked.recoverable_unknown.len(), 3);
    assert_eq!(tracked.recoverable_unknown_by_parent.len(), 2);

    // Removing `parent_a` drops both of its children from `recoverable_unknown`
    // and removes `parent_a` from `recoverable_unknown_by_parent`, while keeping
    // `parent_b`'s child intact in both structures.
    TEST_RUN_LOCK_TRACKED_OPS.with(|c| c.set(0));
    tracked.apply_scan(
        &current_commons,
        vec![TestRunTrackedRepoUpdate {
            common_dir: common.clone(),
            full_scan: false,
            tracked: BTreeMap::new(),
            removed: vec![parent_a.clone()],
            hot_tracked: Vec::new(),
        }],
        BTreeMap::new(),
        false,
        Vec::new(),
        Vec::new(),
    );
    // Exact lock_ops: 1 removed parent + 2 children of `parent_a` + 2 remaining
    // cold dirs in `cold_order` = 5 (0 visits to `parent_b`'s child).
    assert_eq!(TEST_RUN_LOCK_TRACKED_OPS.with(|c| c.get()), 5);
    assert!(!tracked.recoverable_unknown.contains_key(&a_child_1));
    assert!(!tracked.recoverable_unknown.contains_key(&a_child_2));
    assert!(
        !tracked
            .recoverable_unknown_by_parent
            .contains_key(&parent_a)
    );
    assert!(tracked.recoverable_unknown.contains_key(&b_child_1));
    assert!(
        tracked
            .recoverable_unknown_by_parent
            .get(&parent_b)
            .is_some_and(|children| children.contains(&b_child_1))
    );

    // Removing an empty parent visits zero unrelated children under `parent_b`:
    // 1 removed parent + 1 remaining cold dir in `cold_order` = 2 lock_ops.
    TEST_RUN_LOCK_TRACKED_OPS.with(|c| c.set(0));
    tracked.apply_scan(
        &current_commons,
        vec![TestRunTrackedRepoUpdate {
            common_dir: common,
            full_scan: false,
            tracked: BTreeMap::new(),
            removed: vec![parent_empty],
            hot_tracked: Vec::new(),
        }],
        BTreeMap::new(),
        false,
        Vec::new(),
        Vec::new(),
    );
    assert_eq!(TEST_RUN_LOCK_TRACKED_OPS.with(|c| c.get()), 2);
    assert!(tracked.recoverable_unknown.contains_key(&b_child_1));
}

#[test]
fn unsupported_only_dir_survives_project_catalog_change_for_repair() {
    struct UnsupCatalogGuard;
    impl Drop for UnsupCatalogGuard {
        fn drop(&mut self) {
            TEST_RUN_DIR_SETTLE_WINDOW_OVERRIDE.with(|slot| slot.set(None));
            TEST_RUN_HOT_REVIEW_DIR_WINDOW_OVERRIDE.with(|slot| slot.set(None));
        }
    }
    let _guard = UnsupCatalogGuard;
    TEST_RUN_DIR_SETTLE_WINDOW_OVERRIDE.with(|slot| slot.set(Some(Duration::ZERO)));
    TEST_RUN_HOT_REVIEW_DIR_WINDOW_OVERRIDE.with(|slot| slot.set(Some(Duration::ZERO)));

    let fixture = RunFixture::new("unsup-catalog-change");
    let main_runs = fixture.runs_dir();
    let wt_compacted_runs = fixture
        .root
        .join(".git")
        .join("worktrees")
        .join("wt-compacted")
        .join("review-runs");
    fs::create_dir_all(&wt_compacted_runs).unwrap();
    let sub_root = fixture.root.join("subdir-project");
    fs::create_dir_all(&sub_root).unwrap();

    // Seed one installed compacted run in a separate linked worktree so
    // `compacted_cache.membership_generation > 0`.
    let compacted_id = "test-installed-compacted-other-wt";
    let mut comp_res = passed_results();
    comp_res["runId"] = json!(compacted_id);
    let comp_dir = write_run(
        &wt_compacted_runs,
        compacted_id,
        full_request(&fixture.root, &test_run_timestamp()),
        Some(comp_res),
    );
    // Main `review-runs` contains ONLY an Unsupported run (over-limit owner).
    let unsup_id = "test-unsupported-only-main";
    let mut bad_req = full_request(&fixture.root, &test_run_timestamp());
    bad_req["owner"] = json!("x".repeat(TEST_RUN_TEXT_MAX_BYTES + 16));
    let mut unsup_res = passed_results();
    unsup_res["runId"] = json!(unsup_id);
    let unsup_dir = write_run(&main_runs, unsup_id, bad_req, Some(unsup_res));

    let t0 = std::time::Instant::now();
    fixture
        .state
        .refresh_test_runs_from_with_clock("initial", &|| t0);
    // Mark `compacted_id` as an installed compacted run so membership_generation > 0.
    {
        let mut inner = fixture.state.inner.lock().unwrap();
        let entry = inner
            .test_runs
            .find(compacted_id)
            .expect("compacted_id indexed")
            .clone();
        inner.test_run_compacted.insert(
            compacted_id.to_owned(),
            TestRunCompacted {
                compacted: true,
                request_identity: entry.disk.request_identity.clone(),
                summary: test_run_minimal_summary(entry.summary.clone()),
                registration: None,
                observations: Vec::new(),
                request_stamp: entry.disk.request_stamp,
                results_stamp: entry.disk.results_stamp,
                reason: "test installed compaction".to_owned(),
                artifact_conflict: false,
                artifact_unavailable: false,
            },
        );
        inner
            .test_runs
            .compactions_durable
            .insert(compacted_id.to_owned());
        inner
            .test_runs
            .entries
            .retain(|e| e.summary.run_id != compacted_id);
    }
    let _ = comp_dir;

    // Run an unchanged incremental scan so `dir_cache` evaluates compacted-only
    // markers; `main_runs` MUST NOT be marked `compacted_only_at_gen`.
    fixture
        .state
        .refresh_test_runs_from_with_clock("active", &|| t0 + Duration::from_secs(2));
    let canonical_main_runs: PathBuf =
        normalize_user_facing_path(&fs::canonicalize(&main_runs).unwrap())
            .components()
            .collect();
    assert_eq!(
        fixture
            .state
            .inner
            .lock()
            .unwrap()
            .test_runs
            .dir_cache
            .review_dirs
            .get(&canonical_main_runs)
            .and_then(|cached| cached.compacted_only_at_gen),
        None,
        "Unsupported-only review-runs dir must never be labeled compacted-only"
    );

    // Add a second local project rooted at a subdirectory of the same Git repo
    // (changing `projects_key`, forcing a non-incremental rebuild).
    {
        let mut inner = fixture.state.inner.lock().unwrap();
        let mut sub_project = inner.projects[0].clone();
        sub_project.id = "project-subdir".to_owned();
        sub_project.name = "subdir".to_owned();
        sub_project.root_path = sub_root.to_string_lossy().into_owned();
        inner.projects.push(sub_project);
    }
    fixture
        .state
        .refresh_test_runs_from_with_clock("active", &|| t0 + Duration::from_secs(4));

    // Repair `request.json` in place under unchanged `main_runs` mtime; the
    // next periodic background sweep MUST rediscover `Passed`.
    let mut fixed_req = full_request(&fixture.root, &test_run_timestamp());
    fixed_req["runId"] = json!(unsup_id);
    fs::write(unsup_dir.join("request.json"), fixed_req.to_string()).unwrap();
    fixture
        .state
        .refresh_test_runs_from_with_clock("active", &|| {
            t0 + TEST_RUN_IDLE_RESCAN_INTERVAL + Duration::from_secs(4)
        });
    assert_eq!(
        fixture.summary(unsup_id).state,
        TestRunState::Passed,
        "repaired Unsupported run must still be rediscovered after a project-catalog change"
    );
}

#[test]
fn transcript_replacement_invalidates_fast_commit_for_orphan_card_cleanup() {
    struct RollbackCardGuard;
    impl Drop for RollbackCardGuard {
        fn drop(&mut self) {
            TEST_RUN_DIR_SETTLE_WINDOW_OVERRIDE.with(|slot| slot.set(None));
            TEST_RUN_HOT_REVIEW_DIR_WINDOW_OVERRIDE.with(|slot| slot.set(None));
        }
    }
    let _guard = RollbackCardGuard;
    TEST_RUN_DIR_SETTLE_WINDOW_OVERRIDE.with(|slot| slot.set(Some(Duration::ZERO)));
    TEST_RUN_HOT_REVIEW_DIR_WINDOW_OVERRIDE.with(|slot| slot.set(Some(Duration::ZERO)));

    let fixture = RunFixture::new("rollback-orphan-card-cleanup");
    assert!(fixture.state.ensure_test_run_cards_epoch());
    let owner = running_owner(&fixture, "rollback-owner");
    let main_runs = fixture.runs_dir();
    let run_id = "test-rollback-orphan-card";
    let mut req = full_request(&fixture.root, &test_run_timestamp());
    req["owner"] = json!(owner);
    let mut res = passed_results();
    res["runId"] = json!(run_id);
    let run_dir = write_run(&main_runs, run_id, req, Some(res));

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
            .contains_key(run_id)
    );

    // Delete the run directory so the card settles to `Unknown(NotIndexed)`
    // after the disappearance grace window.
    fs::remove_dir_all(&run_dir).unwrap();
    fixture
        .state
        .refresh_test_runs_from_with_clock("direct", &|| t0 + Duration::from_secs(2));
    // Advance past the disappearance grace window using the card's recorded
    // disappearance timestamp so it settles cleanly.
    let settle_now = chrono::Utc::now() + chrono::TimeDelta::seconds(120);
    fixture
        .state
        .refresh_test_runs_at_with(settle_now, &|_, _| false, &|_, _| {});
    // Warm one unchanged active scan to confirm fast-commit is active.
    TEST_RUN_PROJECTION_SKIPPED_FAST.with(|c| c.set(0));
    fixture
        .state
        .refresh_test_runs_from_with_clock("active", &|| t0 + Duration::from_secs(4));
    assert_eq!(TEST_RUN_PROJECTION_SKIPPED_FAST.with(|c| c.get()), 1);
    assert!(
        fixture
            .state
            .inner
            .lock()
            .unwrap()
            .test_run_cards
            .contains_key(run_id)
    );

    // Simulate Codex thread rollback supplying replacement history that drops
    // the card message while keeping `message_start_index == 0`.
    {
        let mut inner = fixture.state.inner.lock().unwrap();
        let idx = inner.find_session_index(&owner).unwrap();
        let record = inner.session_mut_by_index(idx).unwrap();
        replace_session_messages_on_record(record, Vec::new(), None);
        assert_eq!(record.message_start_index, 0);
    }

    // Next unchanged active scan must invalidate fast-commit and run orphan
    // card cleanup, removing the stale `test_run_cards` reference.
    fixture
        .state
        .refresh_test_runs_from_with_clock("active", &|| t0 + Duration::from_secs(6));
    assert!(
        !fixture
            .state
            .inner
            .lock()
            .unwrap()
            .test_run_cards
            .contains_key(run_id),
        "transcript replacement dropping a card message must trigger orphan card cleanup"
    );
}
