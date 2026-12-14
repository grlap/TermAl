// Test-only child of src/tests/test_run_compaction.rs.
// Owns bounded periodic same-stamp directory audit rotation tests: cross-repo
// budget sharing, independent path-ordered priority/cold cursor fairness,
// shared cold metadata probe limits, and transient `.git/worktrees` failure
// bounding and recovery.
use super::*;

struct SameStampAuditGuard;

impl Drop for SameStampAuditGuard {
    fn drop(&mut self) {
        TEST_RUN_DIR_SETTLE_WINDOW_OVERRIDE.with(|slot| slot.set(None));
        TEST_RUN_HOT_REVIEW_DIR_WINDOW_OVERRIDE.with(|slot| slot.set(None));
        TEST_RUN_READ_DIR_FAILURE_PATH.with(|slot| *slot.borrow_mut() = None);
        TEST_RUN_DIR_STATS.with(|c| c.set(0));
        TEST_RUN_DIR_ENUMERATIONS.with(|c| c.set(0));
    }
}

fn new_same_stamp_guard() -> SameStampAuditGuard {
    let guard = SameStampAuditGuard;
    TEST_RUN_DIR_SETTLE_WINDOW_OVERRIDE.with(|slot| slot.set(Some(Duration::ZERO)));
    TEST_RUN_HOT_REVIEW_DIR_WINDOW_OVERRIDE.with(|slot| slot.set(Some(Duration::ZERO)));
    TEST_RUN_READ_DIR_FAILURE_PATH.with(|slot| *slot.borrow_mut() = None);
    TEST_RUN_DIR_STATS.with(|c| c.set(0));
    TEST_RUN_DIR_ENUMERATIONS.with(|c| c.set(0));
    guard
}

fn create_linked_worktree(
    repo_root: &FsPath,
    git_dir: &FsPath,
    name: &str,
) -> (PathBuf, PathBuf, PathBuf) {
    let admin_dir = git_dir.join("worktrees").join(name);
    let review_dir = admin_dir.join("review-runs");
    let wt_checkout = repo_root.join(".tmp").join(name);
    fs::create_dir_all(&review_dir).unwrap();
    fs::create_dir_all(&wt_checkout).unwrap();
    fs::write(
        wt_checkout.join(".git"),
        format!("gitdir: {}\n", admin_dir.display()),
    )
    .unwrap();
    let canonical_admin = fs::canonicalize(&admin_dir).unwrap_or(admin_dir);
    let canonical_review = normalize_user_facing_path(&canonical_admin).join("review-runs");
    (wt_checkout, review_dir, canonical_review)
}

fn create_active_session_in_workdir(
    fixture: &RunFixture,
    project_id: &str,
    name: &str,
    workdir: &FsPath,
) {
    let _ = fixture
        .state
        .create_session(CreateSessionRequest {
            gemini_inherited_effort: None,
            gemini_requested_effort: None,
            kimi_approval_mode: None,
            kimi_mode: None,
            opencode_approval_mode: None,
            agent: Some(Agent::Codex),
            name: Some(name.to_owned()),
            workdir: Some(workdir.to_string_lossy().into_owned()),
            project_id: Some(project_id.to_owned()),
            model: None,
            approval_policy: None,
            reasoning_effort: None,
            sandbox_mode: None,
            cursor_mode: None,
            claude_approval_mode: None,
            claude_effort: None,
            gemini_approval_mode: None,
        })
        .unwrap();
}

#[test]
fn same_stamp_periodic_audit_caps_enumerations_across_repos_and_rotates_all_classes() {
    let _guard = new_same_stamp_guard();

    let fixture = RunFixture::new("same-stamp-audit-multi-repo");
    // Second repository in the same TermAl host so the tick-wide shared
    // `TEST_RUN_SAME_STAMP_REENUM_BUDGET` rotates across repositories.
    let repo_b_root = fixture.root.parent().unwrap().join("repo-b");
    let repo_b_git = repo_b_root.join(".git");
    fs::create_dir_all(repo_b_git.join("review-runs")).unwrap();
    fs::create_dir_all(repo_b_git.join("worktrees")).unwrap();
    let repo_b_project_id = fixture
        .state
        .create_project(CreateProjectRequest {
            name: Some("repo-b".to_owned()),
            root_path: repo_b_root.to_string_lossy().into_owned(),
            remote_id: default_local_remote_id(),
        })
        .unwrap()
        .project_id;
    assert!(!repo_b_project_id.is_empty());

    // Repo A: 3 linked worktrees (1 hot, 2 cold) + main + .git/worktrees = 5 settled dirs.
    let (wt_a1_root, _wt_a1_review, _wt_a1_key) =
        create_linked_worktree(&fixture.root, &fixture.root.join(".git"), "wt-a1");
    let (_wt_a2_root, _wt_a2_review, _wt_a2_key) =
        create_linked_worktree(&fixture.root, &fixture.root.join(".git"), "wt-a2");
    let (wt_a3_root, wt_a3_review, wt_a3_key) =
        create_linked_worktree(&fixture.root, &fixture.root.join(".git"), "wt-a3");

    // Repo B: 2 linked worktrees (1 hot, 1 cold) + main + .git/worktrees = 4 settled dirs.
    let (wt_b1_root, wt_b1_review, wt_b1_key) =
        create_linked_worktree(&repo_b_root, &repo_b_git, "wt-b1");
    let (_wt_b2_root, _wt_b2_review, _wt_b2_key) =
        create_linked_worktree(&repo_b_root, &repo_b_git, "wt-b2");

    create_active_session_in_workdir(&fixture, &fixture.project_id, "hot-a1", &wt_a1_root);
    create_active_session_in_workdir(&fixture, &repo_b_project_id, "hot-b1", &wt_b1_root);
    {
        let mut inner = fixture.state.inner.lock().unwrap();
        for session in inner.sessions.iter_mut() {
            session.session.status = SessionStatus::Active;
        }
    }

    let t0 = std::time::Instant::now();
    fixture
        .state
        .refresh_test_runs_from_with_clock("initial", &|| t0);

    // Inject three same-mtime additions whose parent stamps are matched to the
    // cached stamps so only bounded same-stamp periodic audits can discover them:
    // (1) cold worktree in Repo A, (2) hot worktree in Repo B, (3) new linked worktree in Repo B.
    let cold_a_id = "test-same-stamp-cold-a3";
    write_run(
        &wt_a3_review,
        cold_a_id,
        full_request(&wt_a3_root, &test_run_timestamp()),
        Some({
            let mut r = passed_results();
            r["runId"] = json!(cold_a_id);
            r
        }),
    );
    let hot_b_id = "test-same-stamp-hot-b1";
    write_run(
        &wt_b1_review,
        hot_b_id,
        full_request(&wt_b1_root, &test_run_timestamp()),
        Some({
            let mut r = passed_results();
            r["runId"] = json!(hot_b_id);
            r
        }),
    );
    let (wt_b3_root, wt_b3_review, _wt_b3_key) =
        create_linked_worktree(&repo_b_root, &repo_b_git, "wt-b3-same-stamp");
    let new_wt_b_id = "test-same-stamp-new-wt-b3";
    write_run(
        &wt_b3_review,
        new_wt_b_id,
        full_request(&wt_b3_root, &test_run_timestamp()),
        Some({
            let mut r = passed_results();
            r["runId"] = json!(new_wt_b_id);
            r
        }),
    );

    let wt_a3_stamp = test_run_dir_stamp(&wt_a3_review);
    let wt_b1_stamp = test_run_dir_stamp(&wt_b1_review);
    let repo_b_wt_dir = normalize_user_facing_path(
        &fs::canonicalize(&repo_b_git).unwrap_or_else(|_| repo_b_git.clone()),
    )
    .join("worktrees");
    let repo_b_wt_stamp = test_run_dir_stamp(&repo_b_wt_dir);
    {
        let mut inner = fixture.state.inner.lock().unwrap();
        let cache = &mut inner.test_runs.dir_cache;
        for cached in cache.worktrees.values_mut() {
            cached.settled_when_enumerated = true;
        }
        let review_keys: Vec<PathBuf> = cache.review_dirs.keys().cloned().collect();
        for key in review_keys {
            cache.mark_review_dir_settled_for_test(&key);
        }
        cache.review_dirs.get_mut(&wt_a3_key).unwrap().stamp = wt_a3_stamp;
        cache.review_dirs.get_mut(&wt_b1_key).unwrap().stamp = wt_b1_stamp;
        cache.worktrees.get_mut(&repo_b_wt_dir).unwrap().stamp = repo_b_wt_stamp;
        inner
            .test_runs
            .tracked_dirs
            .set_stamp_for_test(|dir| dir == &wt_a3_key, wt_a3_stamp);
        inner
            .test_runs
            .tracked_dirs
            .set_stamp_for_test(|dir| dir == &wt_b1_key, wt_b1_stamp);
        inner
            .test_runs
            .tracked_dirs
            .set_stamp_for_test(|dir| dir == &repo_b_wt_dir, repo_b_wt_stamp);
    }

    let mut found_cold_a = false;
    let mut found_hot_b = false;
    let mut found_new_wt_b = false;
    let mut discovered_new_wt_tick = false;
    for tick in 1..=6u64 {
        let now = t0 + (TEST_RUN_COMPACTED_AUDIT_INTERVAL + Duration::from_secs(1)) * tick as u32;
        TEST_RUN_DIR_ENUMERATIONS.with(|c| c.set(0));
        fixture
            .state
            .refresh_test_runs_from_with_clock("active", &|| now);
        let enums = TEST_RUN_DIR_ENUMERATIONS.with(|c| c.get());
        let had_new_before = discovered_new_wt_tick;
        let ids: HashSet<String> = fixture
            .state
            .inner
            .lock()
            .unwrap()
            .test_runs
            .entries
            .positions
            .keys()
            .cloned()
            .collect();
        found_cold_a |= ids.contains(cold_a_id);
        found_hot_b |= ids.contains(hot_b_id);
        if ids.contains(new_wt_b_id) {
            found_new_wt_b = true;
            discovered_new_wt_tick = true;
        }
        let max_allowed = if !had_new_before && discovered_new_wt_tick {
            TEST_RUN_SAME_STAMP_REENUM_BUDGET + 1
        } else {
            TEST_RUN_SAME_STAMP_REENUM_BUDGET
        };
        assert!(
            enums <= max_allowed,
            "audit tick {tick} must cap enumerations across all repos (got {enums}, max {max_allowed})"
        );
    }
    assert!(
        found_cold_a,
        "same-stamp audit must discover unregistered run in cold worktree of Repo A"
    );
    assert!(
        found_hot_b,
        "same-stamp audit must discover unregistered run in hot worktree of Repo B"
    );
    assert!(
        found_new_wt_b,
        "same-stamp audit must discover newly added linked worktree in Repo B"
    );
}

#[test]
fn same_stamp_audit_covers_every_cold_worktree_without_resonance_skips_or_hot_starvation() {
    let _guard = new_same_stamp_guard();

    let fixture = RunFixture::new("same-stamp-audit-fair-cursors");
    let git_dir = fixture.root.join(".git");
    let common_dir = normalize_user_facing_path(&fs::canonicalize(&git_dir).unwrap_or(git_dir));
    let worktrees_dir = common_dir.join("worktrees");
    let main_review_dir = common_dir.join("review-runs");
    fs::create_dir_all(&main_review_dir).unwrap();
    fs::create_dir_all(&worktrees_dir).unwrap();

    // Minimal boundary exceeding both `TEST_RUN_SAME_STAMP_REENUM_BUDGET` (4) and
    // per-class split (2 priority + 2 cold): 5 cold + 3 hot (+ main + worktrees = 5 priority).
    let mut cold_dirs = Vec::new();
    for idx in 1..=5 {
        let dir = worktrees_dir.join(format!("wt-c{idx}")).join("review-runs");
        fs::create_dir_all(&dir).unwrap();
        cold_dirs.push(dir);
    }
    let mut hot_dirs = HashSet::new();
    for idx in 1..=3 {
        let dir = worktrees_dir.join(format!("wt-h{idx}")).join("review-runs");
        fs::create_dir_all(&dir).unwrap();
        hot_dirs.insert(dir);
    }

    let now = std::time::SystemTime::now();
    let empty = HashSet::new();
    let mut cache = TestRunDirCache::default();
    let _ = test_runs_directories_cached_incremental(
        &common_dir,
        &mut cache,
        now,
        Some(&hot_dirs),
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

    // 1. Seed a same-mtime run in `main`, every hot worktree, and every cold
    // worktree, then run 3 audit ticks with a coprime `cold_sweep_budget` (3):
    // every single target must appear in `freshly_enumerated_runs` within
    // `ceil(5 / 2) = 3` ticks while each tick executes at most 4 enumerations.
    let mut all_targets = Vec::new();
    all_targets.push((main_review_dir.clone(), "test-main-same-stamp".to_owned()));
    for (idx, dir) in cold_dirs.iter().enumerate() {
        all_targets.push((dir.clone(), format!("test-cold-{idx}-same-stamp")));
    }
    for (idx, dir) in hot_dirs.iter().enumerate() {
        all_targets.push((dir.clone(), format!("test-hot-{idx}-same-stamp")));
    }
    for (dir, run_id) in &all_targets {
        fs::create_dir_all(dir.join(run_id)).unwrap();
        let new_stamp = test_run_dir_stamp(dir);
        cache.review_dirs.get_mut(dir).unwrap().stamp = new_stamp;
    }
    let discovery_now = std::time::SystemTime::now() + Duration::from_secs(5);
    let mut discovered_runs = HashSet::<PathBuf>::new();
    for tick in 1..=3 {
        TEST_RUN_DIR_ENUMERATIONS.with(|c| c.set(0));
        let scan = test_runs_directories_cached_incremental(
            &common_dir,
            &mut cache,
            discovery_now,
            Some(&hot_dirs),
            false,
            false,
            Some(3),
            true,
            Some(TEST_RUN_SAME_STAMP_REENUM_BUDGET),
            None,
            &empty,
            true,
            &empty,
            Duration::ZERO,
        );
        let enums = TEST_RUN_DIR_ENUMERATIONS.with(|c| c.get());
        assert_eq!(
            scan.same_stamp_audited, TEST_RUN_SAME_STAMP_REENUM_BUDGET,
            "discovery tick {tick} must use full 4-slot audit budget"
        );
        assert_eq!(
            enums, TEST_RUN_SAME_STAMP_REENUM_BUDGET,
            "discovery tick {tick} must execute exactly 4 directory enumerations"
        );
        discovered_runs.extend(scan.freshly_enumerated_runs);
    }
    for (dir, run_id) in &all_targets {
        let expected = dir.join(run_id);
        assert!(
            discovered_runs.contains(&expected),
            "every eligible directory ({}) must be audited within ceil(5/2)=3 ticks without resonance skip",
            expected.display()
        );
    }

    // 2. Odd 1-slot leftover budget must observably alternate between priority
    // and cold classes across consecutive ticks so neither class can starve.
    for (idx, dir) in cold_dirs.iter().enumerate() {
        fs::create_dir_all(dir.join(format!("test-odd-cold-{idx}"))).unwrap();
        let stamp = test_run_dir_stamp(dir);
        cache.review_dirs.get_mut(dir).unwrap().stamp = stamp;
    }
    for (idx, dir) in hot_dirs.iter().enumerate() {
        fs::create_dir_all(dir.join(format!("test-odd-hot-{idx}"))).unwrap();
        let stamp = test_run_dir_stamp(dir);
        cache.review_dirs.get_mut(dir).unwrap().stamp = stamp;
    }
    fs::create_dir_all(main_review_dir.join("test-odd-main")).unwrap();
    cache.review_dirs.get_mut(&main_review_dir).unwrap().stamp =
        test_run_dir_stamp(&main_review_dir);
    let odd_now = std::time::SystemTime::now() + Duration::from_secs(10);
    let cold_set: HashSet<PathBuf> = cold_dirs.iter().cloned().collect();
    let mut odd_cold_ticks = Vec::new();
    for tick in 1..=4 {
        let scan = test_runs_directories_cached_incremental(
            &common_dir,
            &mut cache,
            odd_now,
            Some(&hot_dirs),
            false,
            false,
            Some(1),
            true,
            Some(1),
            None,
            &empty,
            true,
            &empty,
            Duration::ZERO,
        );
        assert_eq!(scan.same_stamp_audited, 1, "odd tick {tick} audits 1 dir");
        let audited_cold = scan
            .freshly_enumerated_runs
            .iter()
            .any(|run| run.parent().is_some_and(|p| cold_set.contains(p)));
        odd_cold_ticks.push(audited_cold);
    }
    assert_eq!(
        odd_cold_ticks.iter().filter(|is_cold| **is_cold).count(),
        2,
        "4 consecutive 1-slot audit ticks must allocate exactly 2 ticks to cold dirs (got {odd_cold_ticks:?})"
    );
    for pair in odd_cold_ticks.windows(2) {
        assert_ne!(
            pair[0], pair[1],
            "consecutive 1-slot audit ticks must strictly alternate priority and cold classes (got {odd_cold_ticks:?})"
        );
    }

    // 3. Removing a cold linked worktree on disk (observed via a normal full
    // scan) must not cause the remaining cold directories to be skipped on the
    // following same-stamp audit rotation.
    fs::remove_dir_all(worktrees_dir.join("wt-c1")).unwrap();
    let post_delete_now = std::time::SystemTime::now() + Duration::from_secs(15);
    let _ = test_runs_directories_cached_incremental(
        &common_dir,
        &mut cache,
        post_delete_now,
        Some(&hot_dirs),
        true,
        false,
        None,
        false,
        None,
        None,
        &empty,
        false,
        &empty,
        Duration::ZERO,
    );
    let mut remaining_targets = Vec::new();
    for (idx, dir) in cold_dirs.iter().skip(1).enumerate() {
        let run_id = format!("test-after-delete-{idx}");
        fs::create_dir_all(dir.join(&run_id)).unwrap();
        let stamp = test_run_dir_stamp(dir);
        cache.review_dirs.get_mut(dir).unwrap().stamp = stamp;
        remaining_targets.push(dir.join(run_id));
    }
    let after_delete_now = std::time::SystemTime::now() + Duration::from_secs(20);
    let mut after_delete_discovered = HashSet::<PathBuf>::new();
    for _ in 0..2 {
        let scan = test_runs_directories_cached_incremental(
            &common_dir,
            &mut cache,
            after_delete_now,
            Some(&hot_dirs),
            false,
            false,
            Some(3),
            true,
            Some(TEST_RUN_SAME_STAMP_REENUM_BUDGET),
            None,
            &empty,
            true,
            &empty,
            Duration::ZERO,
        );
        after_delete_discovered.extend(scan.freshly_enumerated_runs);
    }
    for expected in &remaining_targets {
        assert!(
            after_delete_discovered.contains(expected),
            "on-disk deletion of wt-c1 must not skip remaining cold dir ({}) across 2 audit ticks",
            expected.display()
        );
    }
}

#[test]
fn same_stamp_audit_respects_shared_cold_probe_budget_across_repos() {
    let _guard = new_same_stamp_guard();

    let fixture = RunFixture::new("same-stamp-shared-cold-budget");
    let repo_a_git = fixture.root.join(".git");
    let repo_a_common =
        normalize_user_facing_path(&fs::canonicalize(&repo_a_git).unwrap_or(repo_a_git));
    fs::create_dir_all(repo_a_common.join("review-runs")).unwrap();
    fs::create_dir_all(repo_a_common.join("worktrees")).unwrap();
    // Small shared cold allowance (3) across two repos: Repo A has 3 empty
    // cold worktrees (consuming all 3 ordinary cold probes and 2 priority
    // same-stamp slots), leaving Repo B with `cold_budget = Some(0)` and 2
    // same-stamp audit slots. Repo B must NOT probe any cold worktree beyond
    // the shared cold cap.
    for idx in 1..=3 {
        fs::create_dir_all(
            repo_a_common
                .join("worktrees")
                .join(format!("wt-empty-{idx}")),
        )
        .unwrap();
    }

    let repo_b_root = fixture.root.parent().unwrap().join("repo-b-cold-cap");
    let repo_b_git = repo_b_root.join(".git");
    fs::create_dir_all(repo_b_git.join("review-runs")).unwrap();
    fs::create_dir_all(repo_b_git.join("worktrees")).unwrap();
    let repo_b_common =
        normalize_user_facing_path(&fs::canonicalize(&repo_b_git).unwrap_or(repo_b_git));
    for idx in 1..=3 {
        fs::create_dir_all(
            repo_b_common
                .join("worktrees")
                .join(format!("wt-cold-{idx}"))
                .join("review-runs"),
        )
        .unwrap();
    }

    let now = std::time::SystemTime::now();
    let empty = HashSet::new();
    let mut cache = TestRunDirCache::default();
    for common in [&repo_a_common, &repo_b_common] {
        let _ = test_runs_directories_cached_incremental(
            common,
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
    }

    let shared_cold_limit = 3usize;
    let mut remaining_cold = shared_cold_limit;
    let mut remaining_same_stamp = TEST_RUN_SAME_STAMP_REENUM_BUDGET;
    let scan_a = test_runs_directories_cached_incremental(
        &repo_a_common,
        &mut cache,
        now,
        Some(&empty),
        false,
        false,
        Some(remaining_cold),
        true,
        Some(remaining_same_stamp),
        None,
        &empty,
        true,
        &empty,
        Duration::ZERO,
    );
    remaining_cold = remaining_cold.saturating_sub(scan_a.cold_dirs_probed);
    remaining_same_stamp = remaining_same_stamp.saturating_sub(scan_a.same_stamp_audited);
    assert_eq!(
        remaining_cold, 0,
        "Repo A must consume the full 3-dir cold probe allowance"
    );
    assert!(
        remaining_same_stamp > 0,
        "Repo A must leave leftover same-stamp audit slots for Repo B"
    );

    let scan_b = test_runs_directories_cached_incremental(
        &repo_b_common,
        &mut cache,
        now,
        Some(&empty),
        false,
        false,
        Some(remaining_cold),
        true,
        Some(remaining_same_stamp),
        None,
        &empty,
        true,
        &empty,
        Duration::ZERO,
    );
    assert_eq!(
        scan_b.cold_dirs_probed, 0,
        "Repo B must not probe cold worktrees when remaining shared cold allowance is 0"
    );
    assert!(
        scan_a.cold_dirs_probed + scan_b.cold_dirs_probed <= shared_cold_limit,
        "combined cold probes across repos must never exceed the shared cold allowance"
    );
    assert!(
        scan_a.same_stamp_audited + scan_b.same_stamp_audited <= TEST_RUN_SAME_STAMP_REENUM_BUDGET,
        "combined same-stamp audits across repos must stay within the shared budget"
    );
    assert_eq!(
        scan_b.same_stamp_audited, 2,
        "Repo B must reallocate both leftover same-stamp slots to its priority directories when shared cold allowance is 0"
    );
}

#[test]
fn same_stamp_audit_transient_worktrees_failure_bounds_probes_enumerations_and_recovers() {
    let _guard = new_same_stamp_guard();

    let fixture = RunFixture::new("same-stamp-audit-worktrees-failure");
    let git_dir = fixture.root.join(".git");
    let common_dir = normalize_user_facing_path(&fs::canonicalize(&git_dir).unwrap_or(git_dir));
    let worktrees_dir = common_dir.join("worktrees");
    let main_review_dir = common_dir.join("review-runs");
    fs::create_dir_all(&main_review_dir).unwrap();
    fs::create_dir_all(&worktrees_dir).unwrap();
    // 5 cold worktrees exceeds `cold_sweep_budget = 2` so any full-repo walk
    // fallback is immediately visible in `TEST_RUN_DIR_STATS`.
    for idx in 1..=5 {
        fs::create_dir_all(worktrees_dir.join(format!("wt-{idx}")).join("review-runs")).unwrap();
    }

    let now = std::time::SystemTime::now();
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

    // Inject a transient `read_dir` failure on `.git/worktrees` during a
    // bounded same-stamp audit tick (`cold_sweep_budget = 2`). Because both
    // `main_review_dir` and `.git/worktrees` are the only 2 priority dirs,
    // `.git/worktrees` is always selected on tick 1.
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
        true,
        Some(TEST_RUN_SAME_STAMP_REENUM_BUDGET),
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
        failed_scan.active_partial_scan,
        "transient same-stamp .git/worktrees failure must stay a bounded partial scan"
    );
    assert!(
        failed_stats <= 4,
        "bounded partial scan on transient failure must stat only .git/worktrees + main + <=2 cold dirs (got {failed_stats}, all 7 would indicate full walk)"
    );
    assert!(
        failed_enums <= TEST_RUN_SAME_STAMP_REENUM_BUDGET,
        "transient .git/worktrees failure must cap enumerations (got {failed_enums})"
    );

    // Keep the fault enabled across a second retry scan (where `.git/worktrees`
    // is now unsettled, so `worktrees_same_stamp_audit` is false): the retry
    // must STILL stay a bounded partial scan without falling back to statting
    // all 5 historical cold worktrees.
    TEST_RUN_DIR_STATS.with(|c| c.set(0));
    TEST_RUN_DIR_ENUMERATIONS.with(|c| c.set(0));
    let second_failed_scan = test_runs_directories_cached_incremental(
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
    let second_failed_stats = TEST_RUN_DIR_STATS.with(|c| c.get());
    let second_failed_enums = TEST_RUN_DIR_ENUMERATIONS.with(|c| c.get());
    assert!(second_failed_scan.worktrees_read_failed);
    assert!(
        second_failed_scan.active_partial_scan,
        "second same-stamp .git/worktrees retry failure must remain a bounded partial scan"
    );
    assert!(
        second_failed_stats <= 4,
        "second retry failure must stat only .git/worktrees + main + <=2 cold dirs (got {second_failed_stats}, all 7 would indicate full walk)"
    );
    assert_eq!(
        second_failed_enums, 1,
        "second retry failure must only retry .git/worktrees without bypassing settled review-runs caches"
    );

    // Add a new linked worktree with a run while matching `.git/worktrees`
    // stamp to cache so only the unsettled retry discovers it once the failure clears.
    let recovered_review = worktrees_dir.join("wt-recovered").join("review-runs");
    let recovered_run = recovered_review.join("test-recovered-after-retry");
    fs::create_dir_all(&recovered_run).unwrap();
    let new_wt_stamp = test_run_dir_stamp(&worktrees_dir);
    cache.worktrees.get_mut(&worktrees_dir).unwrap().stamp = new_wt_stamp;

    TEST_RUN_READ_DIR_FAILURE_PATH.with(|slot| *slot.borrow_mut() = None);
    let retry_now = std::time::SystemTime::now() + Duration::from_secs(5);
    let recovered = test_runs_directories_cached_incremental(
        &common_dir,
        &mut cache,
        retry_now,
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
    assert!(
        recovered.runs.contains(&recovered_run),
        "clearing transient failure must retry .git/worktrees and discover wt-recovered run"
    );
}
