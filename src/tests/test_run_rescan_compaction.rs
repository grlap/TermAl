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
        // Make only repo A's cached worktrees stamp differ from disk. The
        // active tick must re-enumerate it even on coarse-timestamp filesystems.
        runs.dir_cache
            .worktrees
            .get_mut(&repo_a_worktrees)
            .expect("repo A worktrees cached")
            .stamp = None;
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
        cached_review.settled_when_enumerated = true;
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

    // 2. Separate 60 s audit cold cursor: with 192 (= 6 * 32) cold worktrees,
    // interleaving 5 normal 10 s sweeps with each 60 s equal-stamp bypass sweep
    // must advance the audit sweep across distinct slices instead of landing on
    // the same slice [0..32) every time.
    let audit_fixture = RunFixture::new("separate-audit-cold-cursor");
    let common_dir =
        normalize_user_facing_path(&fs::canonicalize(audit_fixture.root.join(".git")).unwrap());
    let total_cold = TEST_RUN_COLD_DIR_SWEEP_BATCH * 6;
    for idx in 0..total_cold {
        fs::create_dir_all(common_dir.join(format!("worktrees/wt-{idx:03}/review-runs"))).unwrap();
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
        Some(TEST_RUN_COLD_DIR_SWEEP_BATCH),
        true,
        None,
        &empty_uninstalled,
    );
    for _ in 0..5 {
        let _ = test_runs_directories_cached(
            &common_dir,
            &mut cache,
            now,
            Some(&empty_hot),
            false,
            false,
            Some(TEST_RUN_COLD_DIR_SWEEP_BATCH),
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
        Some(TEST_RUN_COLD_DIR_SWEEP_BATCH),
        true,
        None,
        &empty_uninstalled,
    );
    let main_review_dir = common_dir.join("review-runs");
    let cold_1: HashSet<_> = audit_1
        .visited_review_dirs
        .into_iter()
        .filter(|dir| dir != &main_review_dir)
        .collect();
    let cold_2: HashSet<_> = audit_2
        .visited_review_dirs
        .into_iter()
        .filter(|dir| dir != &main_review_dir)
        .collect();
    assert_eq!(cold_1.len(), TEST_RUN_COLD_DIR_SWEEP_BATCH);
    assert_eq!(cold_2.len(), TEST_RUN_COLD_DIR_SWEEP_BATCH);
    assert!(
        cold_1.is_disjoint(&cold_2),
        "consecutive 60 s audit sweeps must rotate across disjoint cold slices despite 5 interleaved 10 s sweeps"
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
        cached.settled_when_enumerated = true;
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
    let (batch1_id, batch2_tamper_id, batch2_loss_id, batch3_tamper_id) = {
        let inner = audit_fixture.state.inner.lock().unwrap();
        let cache = &inner.test_runs.compacted_targets_cache;
        assert_eq!(cache.audit_order.len(), total_compacted);
        assert_eq!(
            cache.audit_cursor, 0,
            "initial forced scan must leave periodic audit_cursor at 0"
        );
        let id_at = |idx: usize| cache.targets[&cache.audit_order[idx]].run_id.clone();
        (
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
            inner.test_runs.compacted_targets_cache.audit_cursor, TEST_RUN_COMPACTED_AUDIT_BATCH,
            "audit_cursor must advance to 64 and persist across conflict metadata updates"
        );
    }

    // Ordinary non-audit tick (t0 + 62 s): 0 file stats, cursor stays at 64.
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
            .audit_cursor,
        TEST_RUN_COMPACTED_AUDIT_BATCH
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
            inner.test_runs.compacted_targets_cache.audit_cursor,
            (TEST_RUN_COMPACTED_AUDIT_BATCH * 2) % total_compacted,
            "audit_cursor must wrap cleanly to 62 after tick #2"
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
            inner.test_runs.compacted_targets_cache.audit_cursor,
            (TEST_RUN_COMPACTED_AUDIT_BATCH * 3) % total_compacted,
            "audit_cursor must advance to 60 after tick #3"
        );
    }
}
