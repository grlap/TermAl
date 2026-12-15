// Test-only child of src/tests/test_run_compaction.rs.
// Verifies that `.git/worktrees` mtime changes (adding or removing linked
// worktrees) perform incremental membership diffs and bounded partial scans
// whose stat/read_dir counts stay O(changed + hot + cold_budget) — independent
// of total historical worktree count — without breaking same-stamp audit
// triggers, initial discovery, or transient read_dir failure recovery.
use super::*;

struct WorktreeStampScanGuard;

impl Drop for WorktreeStampScanGuard {
    fn drop(&mut self) {
        TEST_RUN_DIR_SETTLE_WINDOW_OVERRIDE.with(|slot| slot.set(None));
        TEST_RUN_HOT_REVIEW_DIR_WINDOW_OVERRIDE.with(|slot| slot.set(None));
        TEST_RUN_READ_DIR_FAILURE_PATH.with(|slot| *slot.borrow_mut() = None);
        TEST_RUN_DIR_STATS.with(|c| c.set(0));
        TEST_RUN_DIR_ENUMERATIONS.with(|c| c.set(0));
    }
}

fn new_worktree_stamp_guard() -> WorktreeStampScanGuard {
    let guard = WorktreeStampScanGuard;
    TEST_RUN_DIR_SETTLE_WINDOW_OVERRIDE.with(|slot| slot.set(Some(Duration::ZERO)));
    TEST_RUN_HOT_REVIEW_DIR_WINDOW_OVERRIDE.with(|slot| slot.set(Some(Duration::ZERO)));
    TEST_RUN_READ_DIR_FAILURE_PATH.with(|slot| *slot.borrow_mut() = None);
    TEST_RUN_DIR_STATS.with(|c| c.set(0));
    TEST_RUN_DIR_ENUMERATIONS.with(|c| c.set(0));
    guard
}

fn backdated_stamp(stamp: Option<std::time::SystemTime>) -> Option<std::time::SystemTime> {
    stamp.map(|ts| ts.checked_sub(Duration::from_secs(10)).unwrap_or(ts))
}

fn make_worktree_review_dir(worktrees_dir: &FsPath, name: &str) -> PathBuf {
    let review_dir = worktrees_dir.join(name).join("review-runs");
    fs::create_dir_all(&review_dir).unwrap();
    review_dir
}

fn make_terminal_run(root: &FsPath, review_dir: &FsPath, run_id: &str) -> PathBuf {
    let mut results = passed_results();
    results["runId"] = json!(run_id);
    write_run(
        review_dir,
        run_id,
        full_request(root, &test_run_timestamp()),
        Some(results),
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ScanOpCounts {
    add_with_budget_stats: usize,
    add_with_budget_enums: usize,
    add_zero_budget_stats: usize,
    add_zero_budget_enums: usize,
    remove_with_budget_stats: usize,
    remove_with_budget_enums: usize,
}

fn run_incremental_worktree_churn_case(
    label: &str,
    historical_worktrees: usize,
    cold_budget: usize,
) -> ScanOpCounts {
    let fixture = RunFixture::new(label);
    let git_dir = fixture.root.join(".git");
    let common_dir = normalize_user_facing_path(&fs::canonicalize(&git_dir).unwrap_or(git_dir));
    let worktrees_dir = common_dir.join("worktrees");
    let main_review_dir = common_dir.join("review-runs");
    fs::create_dir_all(&main_review_dir).unwrap();
    fs::create_dir_all(&worktrees_dir).unwrap();

    let mut review_dirs = Vec::with_capacity(historical_worktrees);
    for idx in 0..historical_worktrees {
        let review_dir = make_worktree_review_dir(&worktrees_dir, &format!("wt-{idx:03}"));
        let run_dir = review_dir.join(format!("test-hist-{idx:03}"));
        fs::create_dir_all(&run_dir).unwrap();
        review_dirs.push(review_dir);
    }

    let now = std::time::SystemTime::now() + Duration::from_secs(60);
    let empty = HashSet::new();
    let mut hot = HashSet::new();
    hot.insert(review_dirs[0].clone());

    // 1. Initial uncached scan (`!had_cached_worktrees`) must still run a full
    // repo scan even when a bounded `cold_sweep_budget` is passed.
    let mut cache = TestRunDirCache::default();
    let initial = test_runs_directories_cached_incremental(
        &common_dir,
        &mut cache,
        now,
        Some(&hot),
        false,
        false,
        Some(cold_budget),
        false,
        None,
        None,
        &empty,
        true,
        &empty,
        Duration::ZERO,
    );
    assert!(
        initial.full_scan_performed && !initial.active_partial_scan,
        "initial uncached scan must still perform a full repository scan"
    );
    assert_eq!(
        initial.runs.len(),
        historical_worktrees,
        "initial uncached scan must discover every historical worktree run"
    );

    // 2. Adding one worktree (with `.git/worktrees` mtime changed) must keep a
    // bounded partial scan, probe the new worktree immediately, preserve the
    // full `cold_budget` for unchanged cold dirs, and never walk unchanged
    // historical worktrees.
    let added_review = make_worktree_review_dir(&worktrees_dir, "wt-added-budget");
    let added_run = added_review.join("test-added-budget");
    fs::create_dir_all(&added_run).unwrap();
    let current_stamp = test_run_dir_stamp(&worktrees_dir);
    cache.worktrees.get_mut(&worktrees_dir).unwrap().stamp = backdated_stamp(current_stamp);

    TEST_RUN_DIR_STATS.with(|c| c.set(0));
    TEST_RUN_DIR_ENUMERATIONS.with(|c| c.set(0));
    let add_scan = test_runs_directories_cached_incremental(
        &common_dir,
        &mut cache,
        now,
        Some(&hot),
        false,
        false,
        Some(cold_budget),
        false,
        None,
        None,
        &empty,
        true,
        &empty,
        Duration::ZERO,
    );
    let add_with_budget_stats = TEST_RUN_DIR_STATS.with(|c| c.get());
    let add_with_budget_enums = TEST_RUN_DIR_ENUMERATIONS.with(|c| c.get());
    assert!(
        add_scan.active_partial_scan && !add_scan.full_scan_performed,
        "adding a worktree with cached membership must stay a bounded partial scan"
    );
    assert!(
        add_scan.runs.contains(&added_run),
        "newly added worktree run must be discovered immediately"
    );
    assert_eq!(
        add_scan.cold_dirs_probed, cold_budget,
        "newly added worktree must not consume the normal cold-sweep budget"
    );
    // Exact stats: .git/worktrees (1) + main (1) + hot (1) + added (1) + cold_budget.
    assert_eq!(
        add_with_budget_stats,
        4 + cold_budget,
        "add-worktree dir stats must equal .git/worktrees + main + hot + added + cold_budget"
    );
    // Exact enums: .git/worktrees (1) + wt-added-budget/review-runs (1).
    assert_eq!(
        add_with_budget_enums, 2,
        "add-worktree dir enumerations must only read .git/worktrees and the new worktree"
    );

    // 3. Adding another worktree with `cold_sweep_budget = Some(0)` (e.g.
    // non-periodic active tick) must STILL discover it immediately with zero
    // cold probes.
    let added_zero_review = make_worktree_review_dir(&worktrees_dir, "wt-added-zero");
    let added_zero_run = added_zero_review.join("test-added-zero");
    fs::create_dir_all(&added_zero_run).unwrap();
    let current_stamp = test_run_dir_stamp(&worktrees_dir);
    cache.worktrees.get_mut(&worktrees_dir).unwrap().stamp = backdated_stamp(current_stamp);

    TEST_RUN_DIR_STATS.with(|c| c.set(0));
    TEST_RUN_DIR_ENUMERATIONS.with(|c| c.set(0));
    let add_zero_scan = test_runs_directories_cached_incremental(
        &common_dir,
        &mut cache,
        now,
        Some(&hot),
        false,
        false,
        Some(0),
        false,
        None,
        None,
        &empty,
        true,
        &empty,
        Duration::ZERO,
    );
    let add_zero_budget_stats = TEST_RUN_DIR_STATS.with(|c| c.get());
    let add_zero_budget_enums = TEST_RUN_DIR_ENUMERATIONS.with(|c| c.get());
    assert!(add_zero_scan.active_partial_scan && !add_zero_scan.full_scan_performed);
    assert!(
        add_zero_scan.runs.contains(&added_zero_run),
        "newly added worktree must be probed immediately even when cold_sweep_budget is 0"
    );
    assert_eq!(add_zero_scan.cold_dirs_probed, 0);
    assert_eq!(add_zero_budget_stats, 4);
    assert_eq!(add_zero_budget_enums, 2);

    // 4. Removing one cold worktree (changing `.git/worktrees` mtime) must
    // report it in `removed_review_dirs`, keep a bounded partial scan, preserve
    // `cold_budget`, and never walk unchanged historical worktrees.
    let removed_review = review_dirs[1].clone();
    fs::remove_dir_all(worktrees_dir.join("wt-001")).unwrap();
    let current_stamp = test_run_dir_stamp(&worktrees_dir);
    cache.worktrees.get_mut(&worktrees_dir).unwrap().stamp = backdated_stamp(current_stamp);

    TEST_RUN_DIR_STATS.with(|c| c.set(0));
    TEST_RUN_DIR_ENUMERATIONS.with(|c| c.set(0));
    let remove_scan = test_runs_directories_cached_incremental(
        &common_dir,
        &mut cache,
        now,
        Some(&hot),
        false,
        false,
        Some(cold_budget),
        false,
        None,
        None,
        &empty,
        true,
        &empty,
        Duration::ZERO,
    );
    let remove_with_budget_stats = TEST_RUN_DIR_STATS.with(|c| c.get());
    let remove_with_budget_enums = TEST_RUN_DIR_ENUMERATIONS.with(|c| c.get());
    assert!(
        remove_scan.active_partial_scan && !remove_scan.full_scan_performed,
        "removing a worktree with cached membership must stay a bounded partial scan"
    );
    assert_eq!(
        remove_scan.removed_review_dirs,
        vec![removed_review],
        "removed worktree review-runs directory must be surfaced in removed_review_dirs"
    );
    assert_eq!(remove_scan.cold_dirs_probed, cold_budget);
    // Exact stats: .git/worktrees (1) + main (1) + hot (1) + cold_budget.
    assert_eq!(remove_with_budget_stats, 3 + cold_budget);
    // Exact enums: .git/worktrees (1).
    assert_eq!(remove_with_budget_enums, 1);

    ScanOpCounts {
        add_with_budget_stats,
        add_with_budget_enums,
        add_zero_budget_stats,
        add_zero_budget_enums,
        remove_with_budget_stats,
        remove_with_budget_enums,
    }
}

#[test]
fn worktree_add_and_remove_mtime_change_stays_bounded_and_independent_of_history() {
    let _guard = new_worktree_stamp_guard();

    let small = run_incremental_worktree_churn_case("wt-stamp-scan-small", 6, 2);
    let larger = run_incremental_worktree_churn_case("wt-stamp-scan-larger", 18, 2);
    assert_eq!(
        small, larger,
        "directory stat/read_dir counts on worktree add/remove must be independent of historical worktree count"
    );
}

#[test]
fn worktree_mtime_change_preserves_same_stamp_audit_transient_fault_and_empty_transitions() {
    let _guard = new_worktree_stamp_guard();

    let fixture = RunFixture::new("wt-stamp-scan-edge-cases");
    let git_dir = fixture.root.join(".git");
    let common_dir = normalize_user_facing_path(&fs::canonicalize(&git_dir).unwrap_or(git_dir));
    let worktrees_dir = common_dir.join("worktrees");
    let main_review_dir = common_dir.join("review-runs");
    fs::create_dir_all(&main_review_dir).unwrap();
    fs::create_dir_all(&worktrees_dir).unwrap();

    for idx in 0..8 {
        make_worktree_review_dir(&worktrees_dir, &format!("wt-{idx:02}"));
    }

    let now = std::time::SystemTime::now() + Duration::from_secs(60);
    let empty = HashSet::new();
    let mut cache = TestRunDirCache::default();
    let _ = test_runs_directories_cached_incremental(
        &common_dir,
        &mut cache,
        now,
        Some(&empty),
        true,
        true,
        None,
        false,
        None,
        None,
        &empty,
        false,
        &empty,
        Duration::ZERO,
    );

    // 1. `.git/worktrees` mtime change on a periodic same-stamp audit tick
    // (`bypass_periodic_cache = true`, `same_stamp_audit_budget = Some(...)`)
    // must keep bounded stats and preserve the same-stamp audit cap.
    let audit_added_review = make_worktree_review_dir(&worktrees_dir, "wt-audit-add");
    let audit_added_run = audit_added_review.join("test-audit-add");
    fs::create_dir_all(&audit_added_run).unwrap();
    let current_stamp = test_run_dir_stamp(&worktrees_dir);
    cache.worktrees.get_mut(&worktrees_dir).unwrap().stamp = backdated_stamp(current_stamp);

    TEST_RUN_DIR_STATS.with(|c| c.set(0));
    TEST_RUN_DIR_ENUMERATIONS.with(|c| c.set(0));
    let audit_scan = test_runs_directories_cached_incremental(
        &common_dir,
        &mut cache,
        now,
        Some(&empty),
        false,
        false,
        Some(2),
        true,
        Some(TEST_RUN_SAME_STAMP_REENUM_BUDGET),
        None,
        &empty,
        true,
        &empty,
        Duration::ZERO,
    );
    let audit_stats = TEST_RUN_DIR_STATS.with(|c| c.get());
    let audit_enums = TEST_RUN_DIR_ENUMERATIONS.with(|c| c.get());
    assert!(audit_scan.active_partial_scan && !audit_scan.full_scan_performed);
    assert!(
        audit_scan.runs.contains(&audit_added_run),
        "new worktree must be discovered on periodic same-stamp audit tick"
    );
    assert_eq!(audit_scan.cold_dirs_probed, 2);
    assert!(
        audit_scan.same_stamp_audited <= TEST_RUN_SAME_STAMP_REENUM_BUDGET,
        "same-stamp audit count must stay within budget (got {})",
        audit_scan.same_stamp_audited
    );
    // .git/worktrees (1) + main (1) + wt-audit-add (1) + 2 cold = 5 (never all 9+ worktrees).
    assert_eq!(audit_stats, 5);
    assert!(
        audit_enums <= 2 + TEST_RUN_SAME_STAMP_REENUM_BUDGET,
        "enumerations must cover .git/worktrees + new worktree + bounded same-stamp audit (got {audit_enums})"
    );

    // 2. Transient `read_dir` error on `.git/worktrees` when its mtime changed
    // must keep a bounded partial scan instead of walking all historical
    // worktrees, and must recover the added worktree once the error clears.
    let fault_added_review = make_worktree_review_dir(&worktrees_dir, "wt-after-fault");
    let fault_added_run = fault_added_review.join("test-after-fault");
    fs::create_dir_all(&fault_added_run).unwrap();
    let current_stamp = test_run_dir_stamp(&worktrees_dir);
    cache.worktrees.get_mut(&worktrees_dir).unwrap().stamp = backdated_stamp(current_stamp);

    TEST_RUN_READ_DIR_FAILURE_PATH.with(|slot| *slot.borrow_mut() = Some(worktrees_dir.clone()));
    TEST_RUN_DIR_STATS.with(|c| c.set(0));
    TEST_RUN_DIR_ENUMERATIONS.with(|c| c.set(0));
    let failed_scan = test_runs_directories_cached_incremental(
        &common_dir,
        &mut cache,
        now,
        Some(&empty),
        false,
        false,
        Some(2),
        false,
        None,
        None,
        &empty,
        true,
        &empty,
        Duration::ZERO,
    );
    let failed_stats = TEST_RUN_DIR_STATS.with(|c| c.get());
    let failed_enums = TEST_RUN_DIR_ENUMERATIONS.with(|c| c.get());
    assert!(failed_scan.worktrees_read_failed);
    assert!(
        failed_scan.active_partial_scan && !failed_scan.full_scan_performed,
        "transient .git/worktrees read_dir failure on changed stamp must keep bounded partial scan"
    );
    // .git/worktrees (1) + main (1) + 2 cold = 4 (never all 9 cached worktrees).
    assert_eq!(failed_stats, 4);
    assert_eq!(failed_enums, 1);

    TEST_RUN_READ_DIR_FAILURE_PATH.with(|slot| *slot.borrow_mut() = None);
    let recovered = test_runs_directories_cached_incremental(
        &common_dir,
        &mut cache,
        now,
        Some(&empty),
        false,
        false,
        Some(0),
        false,
        None,
        None,
        &empty,
        true,
        &empty,
        Duration::ZERO,
    );
    assert!(!recovered.worktrees_read_failed);
    assert!(recovered.active_partial_scan);
    assert!(
        recovered.runs.contains(&fault_added_run),
        "clearing transient failure must retry .git/worktrees and discover wt-after-fault"
    );

    // 3. Removing `.git/worktrees` completely (`Some` -> `None`) and later
    // recreating it (`None` -> `Some`) must surface removals and new worktrees
    // cleanly while staying in bounded partial scan mode.
    let expected_removed_count = cache.worktrees[&worktrees_dir].entries.len();
    fs::remove_dir_all(&worktrees_dir).unwrap();
    let vanished = test_runs_directories_cached_incremental(
        &common_dir,
        &mut cache,
        now,
        Some(&empty),
        false,
        false,
        Some(2),
        false,
        None,
        None,
        &empty,
        true,
        &empty,
        Duration::ZERO,
    );
    assert!(vanished.active_partial_scan);
    assert_eq!(
        vanished.removed_review_dirs.len(),
        expected_removed_count,
        "removing .git/worktrees must emit all prior worktree review-runs in removed_review_dirs"
    );

    let recreated_review = make_worktree_review_dir(&worktrees_dir, "wt-recreated");
    let recreated_run = recreated_review.join("test-recreated");
    fs::create_dir_all(&recreated_run).unwrap();
    let recreated = test_runs_directories_cached_incremental(
        &common_dir,
        &mut cache,
        now,
        Some(&empty),
        false,
        false,
        Some(0),
        false,
        None,
        None,
        &empty,
        true,
        &empty,
        Duration::ZERO,
    );
    assert!(recreated.active_partial_scan);
    assert!(
        recreated.runs.contains(&recreated_run),
        "recreating .git/worktrees from None -> Some must immediately probe new worktree"
    );
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct AppStateChurnCounts {
    active_add_stats: usize,
    active_add_enums: usize,
    active_remove_stats: usize,
    active_remove_enums: usize,
    idle_add_probe_stats: usize,
    idle_add_scan_stats: usize,
    idle_add_scan_enums: usize,
    idle_remove_probe_stats: usize,
    idle_remove_scan_stats: usize,
    idle_remove_scan_enums: usize,
}

fn run_app_state_worktree_churn_case(
    label: &str,
    historical_worktrees: usize,
    periodic_due: bool,
) -> AppStateChurnCounts {
    let fixture = RunFixture::new(label);
    let git_dir = fixture.root.join(".git");
    let common_dir = normalize_user_facing_path(&fs::canonicalize(&git_dir).unwrap_or(git_dir));
    let worktrees_dir = common_dir.join("worktrees");
    fs::create_dir_all(&worktrees_dir).unwrap();

    for idx in 0..historical_worktrees {
        let review_dir = make_worktree_review_dir(&worktrees_dir, &format!("wt-{idx:03}"));
        if idx == 1 {
            make_terminal_run(&fixture.root, &review_dir, "test-cold-removed");
        }
    }
    let removed_review_dir = worktrees_dir.join("wt-001").join("review-runs");

    let base_instant = std::time::Instant::now();
    assert!(
        !fixture
            .state
            .refresh_test_runs_from_with_clock("initial", &|| base_instant)
    );
    assert_eq!(
        fixture.summary("test-cold-removed").state,
        TestRunState::Passed,
        "initial scan must index test-cold-removed"
    );

    let backdate_worktrees_in_state = |fixture: &RunFixture, periodic: bool| {
        let current_stamp = test_run_dir_stamp(&worktrees_dir);
        let backdated = backdated_stamp(current_stamp);
        let mut inner = fixture.state.inner.lock().unwrap();
        let entry = inner
            .test_runs
            .dir_cache
            .worktrees
            .get_mut(&worktrees_dir)
            .expect("worktrees dir cached after initial scan");
        entry.stamp = backdated;
        entry.settled_when_enumerated = true;
        inner
            .test_runs
            .tracked_dirs
            .set_stamp_for_test(|dir| dir == &worktrees_dir, backdated);
        if periodic {
            inner.test_runs.last_full_dir_scan =
                Some(base_instant - TEST_RUN_IDLE_RESCAN_INTERVAL - Duration::from_secs(5));
            inner.test_runs.last_compacted_audit = Some(base_instant);
        } else {
            inner.test_runs.last_full_dir_scan = Some(base_instant);
            inner.test_runs.last_compacted_audit = Some(base_instant);
        }
    };

    // 1. `"active"` tick after adding one worktree with a terminal run.
    let active_add_review = make_worktree_review_dir(&worktrees_dir, "wt-active-add");
    make_terminal_run(&fixture.root, &active_add_review, "test-active-add");
    backdate_worktrees_in_state(&fixture, periodic_due);

    TEST_RUN_DIR_STATS.with(|c| c.set(0));
    TEST_RUN_DIR_ENUMERATIONS.with(|c| c.set(0));
    fixture
        .state
        .refresh_test_runs_from_with_clock("active", &|| base_instant + Duration::from_secs(2));
    let active_add_stats = TEST_RUN_DIR_STATS.with(|c| c.get());
    let active_add_enums = TEST_RUN_DIR_ENUMERATIONS.with(|c| c.get());
    assert_eq!(
        fixture.summary("test-active-add").state,
        TestRunState::Passed,
        "active tick must immediately index run in newly added worktree"
    );

    // 2. `"active"` tick after removing one cold worktree (`wt-001`).
    fs::remove_dir_all(worktrees_dir.join("wt-001")).unwrap();
    backdate_worktrees_in_state(&fixture, periodic_due);

    TEST_RUN_DIR_STATS.with(|c| c.set(0));
    TEST_RUN_DIR_ENUMERATIONS.with(|c| c.set(0));
    fixture
        .state
        .refresh_test_runs_from_with_clock("active", &|| base_instant + Duration::from_secs(4));
    let active_remove_stats = TEST_RUN_DIR_STATS.with(|c| c.get());
    let active_remove_enums = TEST_RUN_DIR_ENUMERATIONS.with(|c| c.get());
    assert!(
        fixture.state.test_run_entry("test-cold-removed").is_none(),
        "active tick must immediately remove indexed run from deleted worktree"
    );
    assert!(
        !fixture
            .state
            .inner
            .lock()
            .unwrap()
            .test_runs
            .tracked_dirs
            .by_common
            .values()
            .any(|dirs| dirs.contains_key(&removed_review_dir)),
        "deleted worktree review-runs must be pruned from tracked_dirs"
    );

    // 3. Idle `test_run_tracked_dirs_changed()` -> `"directory-change"` after
    // adding one worktree with a terminal run.
    let idle_add_review = make_worktree_review_dir(&worktrees_dir, "wt-idle-add");
    make_terminal_run(&fixture.root, &idle_add_review, "test-idle-add");
    backdate_worktrees_in_state(&fixture, periodic_due);

    TEST_RUN_DIR_STATS.with(|c| c.set(0));
    assert!(
        fixture.state.test_run_tracked_dirs_changed(),
        "idle probe must detect .git/worktrees mtime change on worktree add"
    );
    let idle_add_probe_stats = TEST_RUN_DIR_STATS.with(|c| c.get());

    TEST_RUN_DIR_STATS.with(|c| c.set(0));
    TEST_RUN_DIR_ENUMERATIONS.with(|c| c.set(0));
    fixture
        .state
        .refresh_test_runs_from_with_clock("directory-change", &|| {
            base_instant + Duration::from_secs(6)
        });
    let idle_add_scan_stats = TEST_RUN_DIR_STATS.with(|c| c.get());
    let idle_add_scan_enums = TEST_RUN_DIR_ENUMERATIONS.with(|c| c.get());
    assert_eq!(
        fixture.summary("test-idle-add").state,
        TestRunState::Passed,
        "directory-change tick must immediately index run in newly added worktree"
    );

    // 4. Idle `test_run_tracked_dirs_changed()` -> `"directory-change"` after
    // removing `wt-idle-add`.
    fs::remove_dir_all(worktrees_dir.join("wt-idle-add")).unwrap();
    backdate_worktrees_in_state(&fixture, periodic_due);

    TEST_RUN_DIR_STATS.with(|c| c.set(0));
    assert!(
        fixture.state.test_run_tracked_dirs_changed(),
        "idle probe must detect .git/worktrees mtime change on worktree remove"
    );
    let idle_remove_probe_stats = TEST_RUN_DIR_STATS.with(|c| c.get());

    TEST_RUN_DIR_STATS.with(|c| c.set(0));
    TEST_RUN_DIR_ENUMERATIONS.with(|c| c.set(0));
    fixture
        .state
        .refresh_test_runs_from_with_clock("directory-change", &|| {
            base_instant + Duration::from_secs(8)
        });
    let idle_remove_scan_stats = TEST_RUN_DIR_STATS.with(|c| c.get());
    let idle_remove_scan_enums = TEST_RUN_DIR_ENUMERATIONS.with(|c| c.get());
    assert!(
        fixture.state.test_run_entry("test-idle-add").is_none(),
        "directory-change tick must immediately remove indexed run from deleted worktree"
    );
    assert!(
        !fixture
            .state
            .inner
            .lock()
            .unwrap()
            .test_runs
            .tracked_dirs
            .by_common
            .values()
            .any(|dirs| dirs.contains_key(&idle_add_review)),
        "deleted idle worktree review-runs must be pruned from tracked_dirs"
    );

    AppStateChurnCounts {
        active_add_stats,
        active_add_enums,
        active_remove_stats,
        active_remove_enums,
        idle_add_probe_stats,
        idle_add_scan_stats,
        idle_add_scan_enums,
        idle_remove_probe_stats,
        idle_remove_scan_stats,
        idle_remove_scan_enums,
    }
}

#[test]
fn app_state_worktree_add_and_remove_rescan_stays_bounded_across_active_and_directory_change() {
    let _guard = new_worktree_stamp_guard();

    // Non-periodic ticks (`cold_sweep_budget = Some(0)`): compare 18 vs 28
    // historical worktrees (both > TEST_RUN_IDLE_PROBE_COLD_BUDGET = 16).
    let non_periodic_small =
        run_app_state_worktree_churn_case("app-wt-churn-non-periodic-18", 18, false);
    let non_periodic_large =
        run_app_state_worktree_churn_case("app-wt-churn-non-periodic-28", 28, false);
    assert_eq!(
        non_periodic_small, non_periodic_large,
        "non-periodic active and directory-change worktree add/remove counts must be independent of historical worktree count"
    );
    // `.git/worktrees` (1) + main (1) + newly added worktree review-runs (1) +
    // newly discovered run dir (1) = 4 stats on add; 2 on remove.
    assert_eq!(non_periodic_small.active_add_stats, 4);
    assert_eq!(non_periodic_small.active_add_enums, 2);
    assert_eq!(non_periodic_small.active_remove_stats, 2);
    assert_eq!(non_periodic_small.active_remove_enums, 1);
    assert_eq!(non_periodic_small.idle_add_scan_stats, 4);
    assert_eq!(non_periodic_small.idle_add_scan_enums, 2);
    assert_eq!(non_periodic_small.idle_remove_scan_stats, 2);
    assert_eq!(non_periodic_small.idle_remove_scan_enums, 1);

    // Periodic ticks (`cold_sweep_budget = Some(TEST_RUN_COLD_DIR_SWEEP_BATCH)` = 32):
    // compare 36 vs 44 historical worktrees (smallest counts crossing 32).
    let periodic_small = run_app_state_worktree_churn_case("app-wt-churn-periodic-36", 36, true);
    let periodic_large = run_app_state_worktree_churn_case("app-wt-churn-periodic-44", 44, true);
    assert_eq!(
        periodic_small, periodic_large,
        "periodic active and directory-change worktree add/remove counts must stay O(changed + hot + cold_budget), independent of historical worktree count"
    );
    assert_eq!(
        periodic_small.active_add_stats,
        4 + TEST_RUN_COLD_DIR_SWEEP_BATCH
    );
    assert_eq!(periodic_small.active_add_enums, 2);
    assert_eq!(
        periodic_small.active_remove_stats,
        2 + TEST_RUN_COLD_DIR_SWEEP_BATCH
    );
    assert_eq!(periodic_small.active_remove_enums, 1);
    assert_eq!(
        periodic_small.idle_add_scan_stats,
        4 + TEST_RUN_COLD_DIR_SWEEP_BATCH
    );
    assert_eq!(periodic_small.idle_add_scan_enums, 2);
    assert_eq!(
        periodic_small.idle_remove_scan_stats,
        2 + TEST_RUN_COLD_DIR_SWEEP_BATCH
    );
    assert_eq!(periodic_small.idle_remove_scan_enums, 1);
}

#[test]
fn same_name_worktree_replacement_converges_via_hot_path_and_bounded_cold_rotation() {
    let _guard = new_worktree_stamp_guard();

    let fixture = RunFixture::new("wt-same-name-hot-and-cold-rotation");
    let git_dir = fixture.root.join(".git");
    let common_dir = normalize_user_facing_path(&fs::canonicalize(&git_dir).unwrap_or(git_dir));
    let worktrees_dir = common_dir.join("worktrees");
    fs::create_dir_all(&worktrees_dir).unwrap();

    // 1 hot worktree backed by an active session + 36 cold historical worktrees
    // (> TEST_RUN_COLD_DIR_SWEEP_BATCH = 32 so convergence requires bounded
    // multi-tick rotation rather than a full-repo scan).
    let hot_admin = worktrees_dir.join("wt-hot");
    let hot_review = hot_admin.join("review-runs");
    let hot_checkout = fixture.root.join(".tmp").join("wt-hot");
    fs::create_dir_all(&hot_review).unwrap();
    fs::create_dir_all(&hot_checkout).unwrap();
    fs::write(
        hot_checkout.join(".git"),
        format!("gitdir: {}\n", hot_admin.display()),
    )
    .unwrap();
    make_terminal_run(&fixture.root, &hot_review, "test-hot-replaced-old");

    let hot_session_id = fixture
        .state
        .create_session(CreateSessionRequest {
            gemini_inherited_effort: None,
            gemini_requested_effort: None,
            kimi_approval_mode: None,
            kimi_mode: None,
            opencode_approval_mode: None,
            agent: Some(Agent::Codex),
            name: Some("wt-hot-session".to_owned()),
            workdir: Some(hot_checkout.to_string_lossy().into_owned()),
            project_id: Some(fixture.project_id.clone()),
            model: None,
            approval_policy: None,
            reasoning_effort: None,
            sandbox_mode: None,
            cursor_mode: None,
            claude_approval_mode: None,
            claude_effort: None,
            gemini_approval_mode: None,
        })
        .unwrap()
        .session_id;
    {
        let mut inner = fixture.state.inner.lock().unwrap();
        let idx = inner.find_session_index(&hot_session_id).unwrap();
        inner.sessions[idx].session.status = SessionStatus::Active;
    }

    let cold_count = TEST_RUN_COLD_DIR_SWEEP_BATCH + 4;
    for idx in 0..cold_count {
        let review_dir = make_worktree_review_dir(&worktrees_dir, &format!("wt-cold-{idx:03}"));
        if idx == 1 {
            make_terminal_run(&fixture.root, &review_dir, "test-cold-replaced-absent");
        } else if idx == 2 {
            make_terminal_run(&fixture.root, &review_dir, "test-cold-replaced-old");
        }
    }
    let cold_1_review = worktrees_dir.join("wt-cold-001").join("review-runs");
    let cold_2_review = worktrees_dir.join("wt-cold-002").join("review-runs");

    let mut now = std::time::Instant::now();
    assert!(
        !fixture
            .state
            .refresh_test_runs_from_with_clock("initial", &|| now)
    );
    assert_eq!(
        fixture.summary("test-hot-replaced-old").state,
        TestRunState::Passed
    );
    assert_eq!(
        fixture.summary("test-cold-replaced-absent").state,
        TestRunState::Passed
    );
    assert_eq!(
        fixture.summary("test-cold-replaced-old").state,
        TestRunState::Passed
    );

    // Replace the hot active-session worktree under the exact same admin name
    // without `review-runs`, AND replace cold `wt-cold-001` (without
    // `review-runs`) and cold `wt-cold-002` (with a fresh run).
    fs::remove_dir_all(&hot_admin).unwrap();
    fs::create_dir_all(&hot_admin).unwrap();

    fs::remove_dir_all(worktrees_dir.join("wt-cold-001")).unwrap();
    fs::create_dir_all(worktrees_dir.join("wt-cold-001")).unwrap();

    fs::remove_dir_all(worktrees_dir.join("wt-cold-002")).unwrap();
    let recreated_cold_2 = make_worktree_review_dir(&worktrees_dir, "wt-cold-002");
    make_terminal_run(&fixture.root, &recreated_cold_2, "test-cold-replaced-new");

    // Deterministically mark `.git/worktrees` and recreated `wt-cold-002/review-runs`
    // stamps older in cache so mtime changes are visible on coarse-granularity filesystems.
    let wt_stamp = test_run_dir_stamp(&worktrees_dir);
    let cold_2_stamp = test_run_dir_stamp(&cold_2_review);
    {
        let mut inner = fixture.state.inner.lock().unwrap();
        let wt_entry = inner
            .test_runs
            .dir_cache
            .worktrees
            .get_mut(&worktrees_dir)
            .expect("worktrees cached");
        wt_entry.stamp = backdated_stamp(wt_stamp);
        wt_entry.settled_when_enumerated = true;
        if let Some(cold_2_entry) = inner
            .test_runs
            .dir_cache
            .review_dirs
            .get_mut(&cold_2_review)
        {
            cold_2_entry.stamp = backdated_stamp(cold_2_stamp);
            cold_2_entry.settled_when_enumerated = true;
        }
        inner.test_runs.last_full_dir_scan = Some(now);
        inner.test_runs.last_compacted_audit = Some(now);
    }

    // 1. Immediate zero-cold-budget active tick: hot worktree replacement is
    // reconciled immediately, while all 36 cold worktrees are skipped (O(hot)).
    now += Duration::from_secs(2);
    TEST_RUN_DIR_STATS.with(|c| c.set(0));
    TEST_RUN_DIR_ENUMERATIONS.with(|c| c.set(0));
    fixture
        .state
        .refresh_test_runs_from_with_clock("active", &|| now);
    let hot_remove_stats = TEST_RUN_DIR_STATS.with(|c| c.get());
    let hot_remove_enums = TEST_RUN_DIR_ENUMERATIONS.with(|c| c.get());
    assert!(
        fixture
            .state
            .test_run_entry("test-hot-replaced-old")
            .is_none(),
        "active-session worktree replaced under the same admin name must evict stale runs immediately on the hot path"
    );
    // `.git/worktrees` (1) + main (1) + wt-hot (1) = 3 stats; `.git/worktrees` (1) enum.
    assert_eq!(hot_remove_stats, 3);
    assert_eq!(hot_remove_enums, 1);

    // Creating a new run in the recreated hot worktree is also visible
    // immediately on the next zero-cold-budget tick.
    fs::create_dir_all(&hot_review).unwrap();
    make_terminal_run(&fixture.root, &hot_review, "test-hot-replaced-new");
    now += Duration::from_secs(2);
    TEST_RUN_DIR_STATS.with(|c| c.set(0));
    TEST_RUN_DIR_ENUMERATIONS.with(|c| c.set(0));
    fixture
        .state
        .refresh_test_runs_from_with_clock("active", &|| now);
    assert_eq!(
        fixture.summary("test-hot-replaced-new").state,
        TestRunState::Passed,
        "recreated active-session worktree must index new runs immediately on the hot path"
    );
    // `.git/worktrees` (1) + main (1) + wt-hot (1) + new run dir (1) = 4 stats.
    assert_eq!(TEST_RUN_DIR_STATS.with(|c| c.get()), 4);
    assert_eq!(TEST_RUN_DIR_ENUMERATIONS.with(|c| c.get()), 1);

    // 2. Bounded cold-sweep rotation (`TEST_RUN_COLD_DIR_SWEEP_BATCH = 32` per
    // periodic tick) deterministically reconciles BOTH cold same-name
    // replacements within `ceil(cold_count / TEST_RUN_COLD_DIR_SWEEP_BATCH)`
    // (= 2) ticks, while every tick stays strictly bounded.
    let max_rotation_ticks = cold_count.div_ceil(TEST_RUN_COLD_DIR_SWEEP_BATCH);
    assert_eq!(max_rotation_ticks, 2);
    for _ in 0..max_rotation_ticks {
        now += TEST_RUN_IDLE_RESCAN_INTERVAL + Duration::from_secs(1);
        {
            let mut inner = fixture.state.inner.lock().unwrap();
            inner.test_runs.last_compacted_audit = Some(now);
        }
        TEST_RUN_DIR_STATS.with(|c| c.set(0));
        fixture
            .state
            .refresh_test_runs_from_with_clock("active", &|| now);
        let tick_stats = TEST_RUN_DIR_STATS.with(|c| c.get());
        assert!(
            tick_stats <= 4 + TEST_RUN_COLD_DIR_SWEEP_BATCH,
            "each bounded rotation tick must cap dir stats to .git/worktrees + main + hot + new run + cold_budget (got {tick_stats})"
        );
    }
    assert!(
        fixture
            .state
            .test_run_entry("test-cold-replaced-absent")
            .is_none(),
        "cold worktree replaced without review-runs must evict stale runs within one full cold-sweep rotation"
    );
    assert!(
        fixture
            .state
            .test_run_entry("test-cold-replaced-old")
            .is_none(),
        "cold worktree replaced with a fresh review-runs must evict stale runs within one full cold-sweep rotation"
    );
    assert_eq!(
        fixture.summary("test-cold-replaced-new").state,
        TestRunState::Passed,
        "cold worktree replaced with a fresh review-runs must index the new run within one full cold-sweep rotation"
    );
    assert!(
        fixture
            .state
            .inner
            .lock()
            .unwrap()
            .test_runs
            .tracked_dirs
            .by_common
            .values()
            .any(|dirs| dirs.get(&cold_1_review) == Some(&None)),
        "cold worktree replaced without review-runs must stay tracked with stamp None for future runs"
    );
}
