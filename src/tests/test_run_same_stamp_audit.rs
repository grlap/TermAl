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
        TEST_RUN_FILE_STATS.with(|c| c.set(0));
        TEST_RUN_SCANNED_EVALUATIONS.with(|c| c.set(0));
        TEST_RUN_REVALIDATION_VISITS.with(|c| c.set(0));
        TEST_RUN_TERMINAL_REVALIDATION_BATCH_OVERRIDE.with(|slot| slot.set(None));
        TEST_RUN_UNKNOWN_PROBE_BUDGET_OVERRIDE.with(|slot| slot.set(None));
    }
}

fn new_same_stamp_guard() -> SameStampAuditGuard {
    let guard = SameStampAuditGuard;
    TEST_RUN_DIR_SETTLE_WINDOW_OVERRIDE.with(|slot| slot.set(Some(Duration::ZERO)));
    TEST_RUN_HOT_REVIEW_DIR_WINDOW_OVERRIDE.with(|slot| slot.set(Some(Duration::ZERO)));
    TEST_RUN_READ_DIR_FAILURE_PATH.with(|slot| *slot.borrow_mut() = None);
    TEST_RUN_DIR_STATS.with(|c| c.set(0));
    TEST_RUN_DIR_ENUMERATIONS.with(|c| c.set(0));
    TEST_RUN_FILE_STATS.with(|c| c.set(0));
    TEST_RUN_SCANNED_EVALUATIONS.with(|c| c.set(0));
    TEST_RUN_REVALIDATION_VISITS.with(|c| c.set(0));
    TEST_RUN_TERMINAL_REVALIDATION_BATCH_OVERRIDE.with(|slot| slot.set(None));
    TEST_RUN_UNKNOWN_PROBE_BUDGET_OVERRIDE.with(|slot| slot.set(None));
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
            .iter()
            .map(|entry| entry.summary.run_id.clone())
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

#[derive(Debug, PartialEq, Eq)]
struct SiblingAdditionCounts {
    reg_hint_dir_stats: usize,
    reg_hint_dir_enums: usize,
    reg_hint_file_stats: usize,
    reg_hint_evaluations: usize,
    reg_hint_revalidations: usize,
    idle_hint_dir_stats: usize,
    idle_hint_dir_enums: usize,
    idle_hint_file_stats: usize,
    idle_hint_evaluations: usize,
    idle_hint_revalidations: usize,
    same_stamp_dir_stats: usize,
    same_stamp_dir_enums: usize,
    same_stamp_file_stats: usize,
    same_stamp_evaluations: usize,
    same_stamp_revalidations: usize,
}

fn measure_sibling_addition_counts(unchanged_sibling_count: usize) -> SiblingAdditionCounts {
    let _guard = new_same_stamp_guard();
    // Pin the rotating terminal revalidation budget to 1 so the due same-stamp
    // sweep proves fixed-budget rotation alongside 1-new-run discovery.
    TEST_RUN_TERMINAL_REVALIDATION_BATCH_OVERRIDE.with(|slot| slot.set(Some(1)));

    let fixture = RunFixture::new(&format!("sibling-add-{unchanged_sibling_count}"));
    let owner = running_owner(
        &fixture,
        &format!("sibling-add-owner-{unchanged_sibling_count}"),
    );
    let runs_dir = fixture.runs_dir();
    fs::create_dir_all(&runs_dir).unwrap();
    let canonical_runs_dir = normalize_user_facing_path(&fs::canonicalize(&runs_dir).unwrap());

    // Seed `unchanged_sibling_count` clean terminal uncompacted siblings PLUS
    // `unchanged_sibling_count` settled confirmed-Unknown siblings in `runs_dir`.
    // Settled Unknown siblings do not take `fast_terminal_reuse`, so routing a
    // discovery hint back into full parent reconciliation would increase
    // evaluations and file stats with `unchanged_sibling_count`.
    for idx in 0..unchanged_sibling_count {
        let run_id = format!("test-sibling-term-{idx}");
        let mut req = full_request(&fixture.root, &format!("2026-12-14T08:0{idx}:00.000Z"));
        req["runId"] = json!(run_id);
        let mut res = passed_results();
        res["runId"] = json!(run_id);
        res["ended"] = json!(format!("2026-12-14T08:0{idx}:30.000Z"));
        write_run(&runs_dir, &run_id, req, Some(res));

        let unk_id = format!("test-sibling-unk-{idx}");
        let mut unk_req = full_request(&fixture.root, &format!("2026-12-14T07:0{idx}:00.000Z"));
        unk_req["runId"] = json!(unk_id);
        let unk_res = json!({
            "runId": unk_id,
            "state": "running",
            "started": format!("2026-12-14T07:0{idx}:00.000Z"),
            "updatedAt": format!("2026-12-14T07:0{idx}:00.000Z"),
            "pid": 999_999_900u32 + idx as u32,
            "stages": [],
        });
        write_run(&runs_dir, &unk_id, unk_req, Some(unk_res));
    }

    let t0 = std::time::Instant::now();
    fixture
        .state
        .refresh_test_runs_from_with_clock("initial", &|| t0);
    let t_settled = t0;
    for idx in 0..unchanged_sibling_count {
        assert_eq!(
            fixture.summary(&format!("test-sibling-term-{idx}")).state,
            TestRunState::Passed
        );
        assert_eq!(
            fixture.summary(&format!("test-sibling-unk-{idx}")).state,
            TestRunState::Unknown
        );
    }
    // Pin unknown probe budget to 0 during the sibling-addition ticks so only
    // newly added runs (plus the pinned 1-run terminal revalidation on the due
    // sweep) can enter evaluation.
    TEST_RUN_UNKNOWN_PROBE_BUDGET_OVERRIDE.with(|slot| slot.set(Some(0)));

    // 1. Production launcher registration hint (`register_test_run` ->
    //    `note_registered_review_dir` -> `dirty_probe_dirs`) on an active 2 s tick.
    let reg_new_id = "test-sibling-new-registered";
    let mut reg_req = full_request(&fixture.root, "2026-12-14T08:59:00.000Z");
    reg_req["runId"] = json!(reg_new_id);
    reg_req["owner"] = json!(owner);
    let mut reg_res = passed_results();
    reg_res["runId"] = json!(reg_new_id);
    reg_res["ended"] = json!("2026-12-14T08:59:30.000Z");
    let reg_new_dir = write_run(&runs_dir, reg_new_id, reg_req, Some(reg_res));
    fixture
        .state
        .register_test_run(&owner, registration_request(reg_new_id, &reg_new_dir))
        .unwrap();

    TEST_RUN_DIR_STATS.with(|c| c.set(0));
    TEST_RUN_DIR_ENUMERATIONS.with(|c| c.set(0));
    TEST_RUN_FILE_STATS.with(|c| c.set(0));
    TEST_RUN_SCANNED_EVALUATIONS.with(|c| c.set(0));
    TEST_RUN_REVALIDATION_VISITS.with(|c| c.set(0));

    fixture
        .state
        .refresh_test_runs_from_with_clock("active", &|| t_settled + Duration::from_secs(2));

    let reg_hint_dir_stats = TEST_RUN_DIR_STATS.with(|c| c.get());
    let reg_hint_dir_enums = TEST_RUN_DIR_ENUMERATIONS.with(|c| c.get());
    let reg_hint_file_stats = TEST_RUN_FILE_STATS.with(|c| c.get());
    let reg_hint_evaluations = TEST_RUN_SCANNED_EVALUATIONS.with(|c| c.get());
    let reg_hint_revalidations = TEST_RUN_REVALIDATION_VISITS.with(|c| c.get());

    assert_eq!(
        fixture.summary(reg_new_id).state,
        TestRunState::Passed,
        "registered run must be discovered immediately via hinted active tick"
    );

    // 2. Idle directory-change probe hint (`test_run_tracked_dirs_changed()` ->
    //    `dirty_probe_dirs` -> `refresh_test_runs_from_with_clock("directory-change")`).
    let idle_new_id = "test-sibling-new-idle-hint";
    let mut idle_req = full_request(&fixture.root, "2026-12-14T09:00:00.000Z");
    idle_req["runId"] = json!(idle_new_id);
    let mut idle_res = passed_results();
    idle_res["runId"] = json!(idle_new_id);
    idle_res["ended"] = json!("2026-12-14T09:00:30.000Z");
    let mtime_new_dir = write_run(&runs_dir, idle_new_id, idle_req, Some(idle_res));
    {
        let stale_stamp = Some(std::time::UNIX_EPOCH + Duration::from_secs(1));
        let mut inner = fixture.state.inner.lock().unwrap();
        let cache = &mut inner.test_runs.dir_cache;
        let cached = cache
            .review_dirs
            .get_mut(&canonical_runs_dir)
            .expect("main review-runs cached after initial scan");
        cached.stamp = stale_stamp;
        inner
            .test_runs
            .tracked_dirs
            .set_stamp_for_test(|dir| dir == &canonical_runs_dir, stale_stamp);
    }
    assert!(
        fixture.state.test_run_tracked_dirs_changed(),
        "idle directory-change probe must detect changed review-runs stamp and enqueue hint"
    );

    TEST_RUN_DIR_STATS.with(|c| c.set(0));
    TEST_RUN_DIR_ENUMERATIONS.with(|c| c.set(0));
    TEST_RUN_FILE_STATS.with(|c| c.set(0));
    TEST_RUN_SCANNED_EVALUATIONS.with(|c| c.set(0));
    TEST_RUN_REVALIDATION_VISITS.with(|c| c.set(0));

    fixture
        .state
        .refresh_test_runs_from_with_clock("directory-change", &|| {
            t_settled + Duration::from_secs(4)
        });

    let idle_hint_dir_stats = TEST_RUN_DIR_STATS.with(|c| c.get());
    let idle_hint_dir_enums = TEST_RUN_DIR_ENUMERATIONS.with(|c| c.get());
    let idle_hint_file_stats = TEST_RUN_FILE_STATS.with(|c| c.get());
    let idle_hint_evaluations = TEST_RUN_SCANNED_EVALUATIONS.with(|c| c.get());
    let idle_hint_revalidations = TEST_RUN_REVALIDATION_VISITS.with(|c| c.get());

    assert_eq!(
        fixture.summary(idle_new_id).state,
        TestRunState::Passed,
        "new run must be discovered immediately on idle directory-change hinted tick"
    );

    // 3. Add ONE new run with matching cached parent stamp (same-second write),
    //    then advance to a due periodic audit sweep.
    let same_stamp_new_id = "test-sibling-new-same-stamp";
    let mut ss_req = full_request(&fixture.root, "2026-12-14T09:01:00.000Z");
    ss_req["runId"] = json!(same_stamp_new_id);
    let mut ss_res = passed_results();
    ss_res["runId"] = json!(same_stamp_new_id);
    ss_res["ended"] = json!("2026-12-14T09:01:30.000Z");
    write_run(&runs_dir, same_stamp_new_id, ss_req, Some(ss_res));
    {
        let current_stamp = test_run_dir_stamp(&canonical_runs_dir);
        let mut inner = fixture.state.inner.lock().unwrap();
        let cache = &mut inner.test_runs.dir_cache;
        let cached = cache
            .review_dirs
            .get_mut(&canonical_runs_dir)
            .expect("main review-runs cached");
        cached.stamp = current_stamp;
        cached.settled_when_enumerated = true;
        inner
            .test_runs
            .tracked_dirs
            .set_stamp_for_test(|dir| dir == &canonical_runs_dir, current_stamp);
    }

    TEST_RUN_DIR_STATS.with(|c| c.set(0));
    TEST_RUN_DIR_ENUMERATIONS.with(|c| c.set(0));
    TEST_RUN_FILE_STATS.with(|c| c.set(0));
    TEST_RUN_SCANNED_EVALUATIONS.with(|c| c.set(0));
    TEST_RUN_REVALIDATION_VISITS.with(|c| c.set(0));

    let same_stamp_at = t_settled + TEST_RUN_COMPACTED_AUDIT_INTERVAL + Duration::from_secs(4);
    fixture
        .state
        .refresh_test_runs_from_with_clock("active", &|| same_stamp_at);

    let same_stamp_dir_stats = TEST_RUN_DIR_STATS.with(|c| c.get());
    let same_stamp_dir_enums = TEST_RUN_DIR_ENUMERATIONS.with(|c| c.get());
    let same_stamp_file_stats = TEST_RUN_FILE_STATS.with(|c| c.get());
    let same_stamp_evaluations = TEST_RUN_SCANNED_EVALUATIONS.with(|c| c.get());
    let same_stamp_revalidations = TEST_RUN_REVALIDATION_VISITS.with(|c| c.get());

    assert_eq!(
        fixture.summary(same_stamp_new_id).state,
        TestRunState::Passed,
        "same-stamp new run must be discovered on the due audit sweep"
    );

    // 4. Removing a run directory from the cached `runs_dir` must still remove it
    //    immediately on the next tick without breaking removal detection.
    fs::remove_dir_all(&mtime_new_dir).unwrap();
    {
        let mut inner = fixture.state.inner.lock().unwrap();
        let cache = &mut inner.test_runs.dir_cache;
        if let Some(cached) = cache.review_dirs.get_mut(&canonical_runs_dir) {
            cached.stamp = Some(std::time::UNIX_EPOCH + Duration::from_secs(2));
        }
    }
    fixture
        .state
        .refresh_test_runs_from_with_clock("active", &|| same_stamp_at + Duration::from_secs(2));
    assert!(
        fixture.state.test_run_entry(idle_new_id).is_none(),
        "removed sibling run directory must be pruned immediately"
    );

    SiblingAdditionCounts {
        reg_hint_dir_stats,
        reg_hint_dir_enums,
        reg_hint_file_stats,
        reg_hint_evaluations,
        reg_hint_revalidations,
        idle_hint_dir_stats,
        idle_hint_dir_enums,
        idle_hint_file_stats,
        idle_hint_evaluations,
        idle_hint_revalidations,
        same_stamp_dir_stats,
        same_stamp_dir_enums,
        same_stamp_file_stats,
        same_stamp_evaluations,
        same_stamp_revalidations,
    }
}

#[test]
fn adding_one_new_run_does_not_reprobe_unchanged_terminal_siblings() {
    let one = measure_sibling_addition_counts(1);
    let two = measure_sibling_addition_counts(2);
    assert_eq!(
        one, two,
        "adding one new run (registered hint, idle directory-change hint, and same-stamp audit) must keep probes, evaluations, and revalidations invariant as unchanged terminal siblings grow (1 vs 2)"
    );
    assert_eq!(
        one.reg_hint_evaluations, 1,
        "registered-hint addition must evaluate only the single newly added run"
    );
    assert_eq!(
        one.reg_hint_revalidations, 0,
        "registered-hint active tick must not revalidate unchanged terminal siblings"
    );
    assert_eq!(
        one.idle_hint_evaluations, 1,
        "idle directory-change hinted addition must evaluate only the single newly added run"
    );
    assert_eq!(
        one.idle_hint_revalidations, 0,
        "idle directory-change hinted tick must not revalidate unchanged terminal siblings"
    );
    assert_eq!(
        one.same_stamp_revalidations, 1,
        "due audit sweep must revalidate only the pinned 1-run rotating budget"
    );
    assert_eq!(
        one.same_stamp_evaluations, 2,
        "due audit sweep must evaluate only the 1 new run plus the 1 rotated revalidation run"
    );
}

fn measure_compacted_sibling_addition_file_stats(compacted_sibling_count: usize) -> usize {
    let _guard = new_same_stamp_guard();
    let fixture = RunFixture::new(&format!("compacted-sibling-add-{compacted_sibling_count}"));
    let owner = running_owner(
        &fixture,
        &format!("compacted-sib-owner-{compacted_sibling_count}"),
    );
    let runs_dir = fixture.runs_dir();
    fs::create_dir_all(&runs_dir).unwrap();
    let canonical_runs_dir = normalize_user_facing_path(&fs::canonicalize(&runs_dir).unwrap());

    // Seed `compacted_sibling_count` (1 vs 2) durable compacted runs in `runs_dir`.
    for idx in 0..compacted_sibling_count {
        let run_id = format!("test-compacted-sib-{idx:02}");
        let mut req = full_request(&fixture.root, &format!("2026-12-14T07:{idx:02}:00.000Z"));
        req["runId"] = json!(run_id);
        let mut res = passed_results();
        res["runId"] = json!(run_id);
        res["ended"] = json!(format!("2026-12-14T07:{idx:02}:30.000Z"));
        let run_dir = write_run(&runs_dir, &run_id, req, Some(res));
        let disk = TestRunDisk::read(&run_dir, None).expect("compacted sibling fixture");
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
                reason: "Compacted sibling test fixture.".to_owned(),
                artifact_conflict: false,
                artifact_unavailable: false,
            },
        );
        inner.test_runs.compactions_durable.insert(run_id);
    }

    let t0 = std::time::Instant::now();
    fixture
        .state
        .refresh_test_runs_from_with_clock("initial", &|| t0);
    let compacted_count = fixture
        .state
        .inner
        .lock()
        .unwrap()
        .test_run_compacted
        .values()
        .filter(|row| row.compacted)
        .count();
    assert_eq!(compacted_count, compacted_sibling_count);

    // Add ONE new run to the same `runs_dir` and trigger an active 2 s rescan.
    let added_id = "test-compacted-sib-new";
    let mut new_req = full_request(&fixture.root, "2026-12-14T10:00:00.000Z");
    new_req["runId"] = json!(added_id);
    new_req["owner"] = json!(owner);
    let mut new_res = passed_results();
    new_res["runId"] = json!(added_id);
    new_res["ended"] = json!("2026-12-14T10:00:30.000Z");
    write_run(&runs_dir, added_id, new_req, Some(new_res));
    {
        let mut inner = fixture.state.inner.lock().unwrap();
        let cache = &mut inner.test_runs.dir_cache;
        if let Some(cached) = cache.review_dirs.get_mut(&canonical_runs_dir) {
            cached.stamp = Some(std::time::UNIX_EPOCH + Duration::from_secs(3));
        }
    }

    TEST_RUN_FILE_STATS.with(|c| c.set(0));
    fixture
        .state
        .refresh_test_runs_from_with_clock("active", &|| t0 + Duration::from_secs(2));
    let stats = TEST_RUN_FILE_STATS.with(|c| c.get());
    assert_eq!(fixture.summary(added_id).state, TestRunState::Passed);

    // Deleting one compacted sibling must still immediately mark it unavailable.
    let deleted_id = "test-compacted-sib-00";
    fs::remove_dir_all(runs_dir.join(deleted_id)).unwrap();
    {
        let mut inner = fixture.state.inner.lock().unwrap();
        let cache = &mut inner.test_runs.dir_cache;
        if let Some(cached) = cache.review_dirs.get_mut(&canonical_runs_dir) {
            cached.stamp = Some(std::time::UNIX_EPOCH + Duration::from_secs(4));
        }
    }
    fixture
        .state
        .refresh_test_runs_from_with_clock("active", &|| t0 + Duration::from_secs(4));
    assert!(
        fixture
            .state
            .inner
            .lock()
            .unwrap()
            .test_run_compacted
            .get(deleted_id)
            .expect("compacted row retained")
            .artifact_unavailable,
        "deleting a compacted sibling run directory must immediately mark it unavailable"
    );

    stats
}

#[test]
fn adding_one_new_run_does_not_reprobe_unchanged_compacted_siblings() {
    let one = measure_compacted_sibling_addition_file_stats(1);
    let two = measure_compacted_sibling_addition_file_stats(2);
    assert_eq!(
        one, two,
        "adding one new run must not stat unchanged compacted siblings in the same directory (1 vs 2)"
    );
    assert_eq!(
        one, 3,
        "only the newly added run's own files should be stat'd (0 unchanged compacted sibling probes)"
    );
}

#[derive(Debug, PartialEq, Eq)]
struct ReappearanceRecoveryCounts {
    file_stats: usize,
    evaluations: usize,
    revalidations: usize,
}

fn measure_rejected_reappearance_recovery(
    unchanged_sibling_count: usize,
) -> ReappearanceRecoveryCounts {
    let _guard = new_same_stamp_guard();
    let fixture = RunFixture::new(&format!("rejected-reappear-{unchanged_sibling_count}"));
    let runs_dir = fixture.runs_dir();
    fs::create_dir_all(&runs_dir).unwrap();
    let canonical_runs_dir = normalize_user_facing_path(&fs::canonicalize(&runs_dir).unwrap());

    // Seed target run first (lexically earliest so a 1-slot revalidation batch
    // selects it deterministically) plus `unchanged_sibling_count` (1 vs 2)
    // unchanged clean-terminal siblings in the same directory.
    let target_id = "test-00-reappear-target";
    let mut target_req = full_request(&fixture.root, "2026-12-14T08:00:00.000Z");
    target_req["runId"] = json!(target_id);
    let mut target_res = passed_results();
    target_res["runId"] = json!(target_id);
    target_res["ended"] = json!("2026-12-14T08:00:30.000Z");
    let target_dir = write_run(
        &runs_dir,
        target_id,
        target_req.clone(),
        Some(target_res.clone()),
    );

    for idx in 0..unchanged_sibling_count {
        let sib_id = format!("test-01-unchanged-sib-{idx}");
        let mut req = full_request(
            &fixture.root,
            &format!("2026-12-14T08:0{}:00.000Z", idx + 1),
        );
        req["runId"] = json!(sib_id);
        let mut res = passed_results();
        res["runId"] = json!(sib_id);
        res["ended"] = json!(format!("2026-12-14T08:0{}:30.000Z", idx + 1));
        write_run(&runs_dir, &sib_id, req, Some(res));
    }

    let t0 = std::time::Instant::now();
    fixture
        .state
        .refresh_test_runs_from_with_clock("initial", &|| t0);
    assert_eq!(fixture.summary(target_id).state, TestRunState::Passed);

    // Simulate the race where `target_dir` vanishes after the parent listing
    // stage (so `runs_dir`'s cached stamp still matches and the parent is NOT
    // re-enumerated), then its scheduled terminal revalidation rejects and
    // evicts it.
    TEST_RUN_TERMINAL_REVALIDATION_BATCH_OVERRIDE.with(|slot| slot.set(Some(1)));
    fs::remove_dir_all(&target_dir).unwrap();
    {
        let current_stamp = test_run_dir_stamp(&canonical_runs_dir);
        let mut inner = fixture.state.inner.lock().unwrap();
        let cache = &mut inner.test_runs.dir_cache;
        let cached = cache
            .review_dirs
            .get_mut(&canonical_runs_dir)
            .expect("main review-runs cached");
        cached.stamp = current_stamp;
        cached.settled_when_enumerated = true;
        inner
            .test_runs
            .tracked_dirs
            .set_stamp_for_test(|dir| dir == &canonical_runs_dir, current_stamp);
    }

    let t_evict = t0 + TEST_RUN_IDLE_RESCAN_INTERVAL + Duration::from_secs(2);
    fixture
        .state
        .refresh_test_runs_from_with_clock("active", &|| t_evict);
    assert!(
        fixture.state.test_run_entry(target_id).is_none(),
        "vanished run must be evicted during scheduled revalidation"
    );

    // Restore `target_dir` at the exact same path before the next active 2 s
    // tick. Because eviction removed `target_dir` from the parent's cached
    // listing and marked the parent unsettled, the next active tick must
    // rediscover ONLY `target_dir` without re-probing unchanged siblings.
    write_run(&runs_dir, target_id, target_req, Some(target_res));
    TEST_RUN_FILE_STATS.with(|c| c.set(0));
    TEST_RUN_SCANNED_EVALUATIONS.with(|c| c.set(0));
    TEST_RUN_REVALIDATION_VISITS.with(|c| c.set(0));

    fixture
        .state
        .refresh_test_runs_from_with_clock("active", &|| t_evict + Duration::from_secs(2));

    let counts = ReappearanceRecoveryCounts {
        file_stats: TEST_RUN_FILE_STATS.with(|c| c.get()),
        evaluations: TEST_RUN_SCANNED_EVALUATIONS.with(|c| c.get()),
        revalidations: TEST_RUN_REVALIDATION_VISITS.with(|c| c.get()),
    };
    assert_eq!(
        fixture.summary(target_id).state,
        TestRunState::Passed,
        "reappearing run directory must be rediscovered immediately on the next active tick"
    );
    counts
}

#[test]
fn rejected_cached_run_is_rediscovered_on_reappearance_without_reprobing_siblings() {
    let one = measure_rejected_reappearance_recovery(1);
    let two = measure_rejected_reappearance_recovery(2);
    assert_eq!(
        one, two,
        "rediscovering a reappearing run must stay invariant as unchanged siblings grow (1 vs 2)"
    );
    assert_eq!(
        one.evaluations, 1,
        "only the reappearing run should be evaluated"
    );
    assert_eq!(
        one.revalidations, 0,
        "ordinary active tick must not revalidate unchanged siblings"
    );
    assert_eq!(
        one.file_stats, 3,
        "only the reappearing run's own files should be stat'd"
    );
}

fn measure_repaired_unsupported_registered_hint(
    unchanged_sibling_count: usize,
) -> ReappearanceRecoveryCounts {
    let _guard = new_same_stamp_guard();
    let fixture = RunFixture::new(&format!("repaired-reg-hint-{unchanged_sibling_count}"));
    let owner = running_owner(
        &fixture,
        &format!("repaired-reg-owner-{unchanged_sibling_count}"),
    );
    let runs_dir = fixture.runs_dir();
    fs::create_dir_all(&runs_dir).unwrap();

    // Seed `unchanged_sibling_count` (1 vs 2) clean-terminal siblings plus one
    // run parked in `Unsupported` (over-limit `owner` field) whose directory
    // remains in the parent's cached listing.
    for idx in 0..unchanged_sibling_count {
        let sib_id = format!("test-rep-sib-{idx}");
        let mut req = full_request(&fixture.root, &format!("2026-12-14T08:0{idx}:00.000Z"));
        req["runId"] = json!(sib_id);
        let mut res = passed_results();
        res["runId"] = json!(sib_id);
        res["ended"] = json!(format!("2026-12-14T08:0{idx}:30.000Z"));
        write_run(&runs_dir, &sib_id, req, Some(res));
    }

    let unsup_id = "test-repaired-registered-in-place";
    let mut bad_req = full_request(&fixture.root, "2026-12-14T09:00:00.000Z");
    bad_req["runId"] = json!(unsup_id);
    bad_req["owner"] = json!("x".repeat(TEST_RUN_TEXT_MAX_BYTES + 16));
    let mut unsup_res = passed_results();
    unsup_res["runId"] = json!(unsup_id);
    unsup_res["ended"] = json!("2026-12-14T09:00:30.000Z");
    let unsup_dir = write_run(&runs_dir, unsup_id, bad_req, Some(unsup_res));

    let t0 = std::time::Instant::now();
    fixture
        .state
        .refresh_test_runs_from_with_clock("initial", &|| t0);
    assert!(
        fixture.state.test_run_entry(unsup_id).is_none(),
        "over-limit owner request must be parked as Unsupported initially"
    );

    // Repair `request.json` in place while keeping `unsup_dir` in the parent's
    // cached listing, then register the valid run via `register_test_run`.
    let mut fixed_req = full_request(&fixture.root, "2026-12-14T09:00:00.000Z");
    fixed_req["runId"] = json!(unsup_id);
    fixed_req["owner"] = json!(owner);
    fs::write(unsup_dir.join("request.json"), fixed_req.to_string()).unwrap();
    fixture
        .state
        .register_test_run(&owner, registration_request(unsup_id, &unsup_dir))
        .unwrap();

    TEST_RUN_FILE_STATS.with(|c| c.set(0));
    TEST_RUN_SCANNED_EVALUATIONS.with(|c| c.set(0));
    TEST_RUN_REVALIDATION_VISITS.with(|c| c.set(0));

    // Ordinary active 2 s tick (well before any 10 s / 60 s periodic sweep)
    // must immediately index the repaired registered run via its exact run-dir
    // hint without re-probing unchanged siblings.
    fixture
        .state
        .refresh_test_runs_from_with_clock("active", &|| t0 + Duration::from_secs(2));

    let counts = ReappearanceRecoveryCounts {
        file_stats: TEST_RUN_FILE_STATS.with(|c| c.get()),
        evaluations: TEST_RUN_SCANNED_EVALUATIONS.with(|c| c.get()),
        revalidations: TEST_RUN_REVALIDATION_VISITS.with(|c| c.get()),
    };
    assert_eq!(
        fixture.summary(unsup_id).state,
        TestRunState::Passed,
        "repaired Unsupported run registered in place must be indexed on the very next active tick"
    );
    counts
}

#[test]
fn repaired_unsupported_run_registered_in_place_is_indexed_on_next_hinted_tick() {
    let one = measure_repaired_unsupported_registered_hint(1);
    let two = measure_repaired_unsupported_registered_hint(2);
    assert_eq!(
        one, two,
        "indexing a repaired registered run must stay invariant as unchanged siblings grow (1 vs 2)"
    );
    assert_eq!(
        one.evaluations, 1,
        "only the repaired registered run should be evaluated"
    );
    assert_eq!(
        one.revalidations, 0,
        "ordinary active tick must not revalidate unchanged siblings"
    );
}

#[derive(Debug, PartialEq, Eq)]
struct SingleCompactionRescanCounts {
    dir_enumerations: usize,
    evaluations: usize,
}

fn measure_single_compaction_rescan_work(
    unchanged_sibling_count: usize,
) -> SingleCompactionRescanCounts {
    let _guard = new_same_stamp_guard();
    TEST_RUN_TERMINAL_REVALIDATION_BATCH_OVERRIDE.with(|slot| slot.set(Some(0)));
    let fixture = RunFixture::new(&format!(
        "single-compaction-no-sibling-eval-{unchanged_sibling_count}"
    ));
    let owner = running_owner(
        &fixture,
        &format!("single-compaction-owner-{unchanged_sibling_count}"),
    );
    let runs_dir = fixture.runs_dir();
    fs::create_dir_all(&runs_dir).unwrap();

    // Seed one target run to compact plus `unchanged_sibling_count` (2 vs 6)
    // unchanged settled terminal siblings in the exact same `review-runs`
    // parent directory.
    let target_id = format!("test-00-compact-target-{unchanged_sibling_count}");
    let mut target_req = full_request(&fixture.root, "2026-12-14T08:00:00.000Z");
    target_req["runId"] = json!(target_id);
    target_req["owner"] = json!(owner);
    let mut target_res = passed_results();
    target_res["runId"] = json!(target_id);
    target_res["ended"] = json!("2026-12-14T08:00:30.000Z");
    let target_dir = write_run(&runs_dir, &target_id, target_req, Some(target_res));
    let canonical_target_dir = normalize_user_facing_path(&fs::canonicalize(&target_dir).unwrap());
    fixture
        .state
        .register_test_run(&owner, registration_request(&target_id, &target_dir))
        .unwrap();

    let mut sibling_ids = Vec::new();
    for idx in 0..unchanged_sibling_count {
        let sib_id = format!("test-sib-{unchanged_sibling_count}-{idx:02}");
        let mut req = full_request(&fixture.root, &format!("2026-12-14T09:0{idx}:00.000Z"));
        req["runId"] = json!(sib_id);
        req["owner"] = json!(owner);
        let mut res = passed_results();
        res["runId"] = json!(sib_id);
        res["ended"] = json!(format!("2026-12-14T09:0{idx}:30.000Z"));
        write_run(&runs_dir, &sib_id, req, Some(res));
        sibling_ids.push(sib_id);
    }

    let t0 = std::time::Instant::now();
    fixture
        .state
        .refresh_test_runs_from_with_clock("initial", &|| t0);
    fixture
        .state
        .refresh_test_runs_from_with_clock("active", &|| t0 + Duration::from_secs(2));
    {
        let inner = fixture.state.inner.lock().unwrap();
        assert!(
            inner
                .test_runs
                .incremental_scan
                .entries_by_dir
                .contains_key(&canonical_target_dir),
            "target run must be in incremental state before compaction"
        );
    }

    // Install a durable compacted record for `target_id` and retire its live
    // registration and indexed entry (mirroring `finish_test_run_compaction_locked`).
    let saved_registration = {
        let mut inner = fixture.state.inner.lock().unwrap();
        let entry = inner
            .test_runs
            .entries
            .with_run_id(&target_id)
            .next()
            .expect("target entry indexed")
            .clone();
        let request_stamp = entry.disk.request_stamp;
        let results_stamp = entry.disk.results_stamp;
        let summary = entry.summary.clone();
        let registration = inner
            .test_run_registrations
            .remove(&target_id)
            .expect("target registration live before compaction");
        inner.test_run_compacted.insert(
            target_id.clone(),
            TestRunCompacted {
                compacted: true,
                request_identity: None,
                summary,
                registration: Some(registration.clone()),
                observations: Vec::new(),
                request_stamp,
                results_stamp,
                reason: "Single compaction sibling isolation fixture.".to_owned(),
                artifact_conflict: false,
                artifact_unavailable: false,
            },
        );
        inner
            .test_runs
            .compactions_durable
            .insert(target_id.clone());
        inner
            .test_runs
            .entries
            .retain(|row| row.summary.run_id != target_id);
        registration
    };

    TEST_RUN_DIR_ENUMERATIONS.with(|c| c.set(0));
    TEST_RUN_SCANNED_EVALUATIONS.with(|c| c.set(0));
    fixture
        .state
        .refresh_test_runs_from_with_clock("active", &|| t0 + Duration::from_secs(4));
    let counts = SingleCompactionRescanCounts {
        dir_enumerations: TEST_RUN_DIR_ENUMERATIONS.with(|c| c.get()),
        evaluations: TEST_RUN_SCANNED_EVALUATIONS.with(|c| c.get()),
    };

    // Newly compacted target must be pruned from incremental state and parse
    // cache while all unchanged siblings remain indexed.
    {
        let inner = fixture.state.inner.lock().unwrap();
        assert!(
            !inner
                .test_runs
                .incremental_scan
                .entries_by_dir
                .contains_key(&canonical_target_dir),
            "newly compacted target must be pruned from incremental_scan.entries_by_dir"
        );
        assert!(
            !inner.test_runs.parsed.contains_key(&canonical_target_dir),
            "newly compacted target must be pruned from parsed cache"
        );
        for sib_id in &sibling_ids {
            assert!(
                inner.test_runs.entries.with_run_id(sib_id).next().is_some(),
                "unchanged sibling {sib_id} must remain indexed"
            );
        }
    }

    // 1) Uninstalling the compacted run (by restoring a live registration
    //    for its run_id) must reconcile its parent and resurface it.
    {
        let mut inner = fixture.state.inner.lock().unwrap();
        inner
            .test_run_registrations
            .insert(target_id.clone(), saved_registration);
    }
    fixture
        .state
        .refresh_test_runs_from_with_clock("active", &|| t0 + Duration::from_secs(6));
    assert!(
        fixture
            .state
            .inner
            .lock()
            .unwrap()
            .test_runs
            .incremental_scan
            .entries_by_dir
            .contains_key(&canonical_target_dir),
        "uninstalling a compacted run must reconcile its parent and resurface the run"
    );

    // 2) Re-installing the compacted run (by retiring its registration and
    //    indexed entry again) must prune it again with zero sibling evaluations.
    {
        let mut inner = fixture.state.inner.lock().unwrap();
        inner.test_run_registrations.remove(&target_id);
        inner
            .test_runs
            .entries
            .retain(|row| row.summary.run_id != target_id);
    }
    TEST_RUN_DIR_ENUMERATIONS.with(|c| c.set(0));
    TEST_RUN_SCANNED_EVALUATIONS.with(|c| c.set(0));
    fixture
        .state
        .refresh_test_runs_from_with_clock("active", &|| t0 + Duration::from_secs(8));
    assert_eq!(
        TEST_RUN_DIR_ENUMERATIONS.with(|c| c.get()),
        0,
        "re-installing a compacted run must not re-enumerate its parent directory"
    );
    assert_eq!(
        TEST_RUN_SCANNED_EVALUATIONS.with(|c| c.get()),
        0,
        "re-installing a compacted run must not evaluate unchanged siblings"
    );
    assert!(
        !fixture
            .state
            .inner
            .lock()
            .unwrap()
            .test_runs
            .incremental_scan
            .entries_by_dir
            .contains_key(&canonical_target_dir),
        "re-installed compacted run must be pruned from incremental state"
    );

    // 3) Removing the compacted row from `test_run_compacted` must reconcile
    //    its parent and resurface the uncompacted artifact.
    {
        let mut inner = fixture.state.inner.lock().unwrap();
        inner.test_run_compacted.remove(&target_id);
    }
    fixture
        .state
        .refresh_test_runs_from_with_clock("active", &|| t0 + Duration::from_secs(10));
    assert!(
        fixture
            .state
            .inner
            .lock()
            .unwrap()
            .test_runs
            .incremental_scan
            .entries_by_dir
            .contains_key(&canonical_target_dir),
        "removing a compacted row must reconcile its parent and resurface the artifact"
    );

    counts
}

#[test]
fn single_compaction_prunes_without_reconciling_unchanged_siblings() {
    let two = measure_single_compaction_rescan_work(2);
    let six = measure_single_compaction_rescan_work(6);
    assert_eq!(
        two, six,
        "compacting one run must stay invariant across unchanged sibling counts (2 vs 6)"
    );
    assert_eq!(
        two.dir_enumerations, 0,
        "compacting one run must not re-enumerate its settled parent review-runs directory"
    );
    assert_eq!(
        two.evaluations, 0,
        "compacting one run must not evaluate unchanged uncompacted siblings"
    );
}

#[test]
fn compacting_run_prunes_directory_even_when_cached_artifact_has_different_run_id() {
    let _guard = new_same_stamp_guard();
    TEST_RUN_TERMINAL_REVALIDATION_BATCH_OVERRIDE.with(|slot| slot.set(Some(0)));
    let fixture = RunFixture::new("compact-prune-different-run-id-same-dir");
    let owner = running_owner(&fixture, "compact-prune-diff-id-owner");
    let runs_dir = fixture.runs_dir();
    fs::create_dir_all(&runs_dir).unwrap();

    // Index a directory under `replacement_id` alongside an unchanged sibling.
    let original_id = "test-original-compacted-dir-owner";
    let replacement_id = "test-replacement-dir-owner";
    let mut rep_req = full_request(&fixture.root, "2026-12-14T08:00:00.000Z");
    rep_req["runId"] = json!(replacement_id);
    rep_req["owner"] = json!(owner);
    let mut rep_res = passed_results();
    rep_res["runId"] = json!(replacement_id);
    rep_res["ended"] = json!("2026-12-14T08:00:30.000Z");
    let target_dir = runs_dir.join(original_id);
    fs::create_dir_all(&target_dir).unwrap();
    fs::write(target_dir.join("request.json"), rep_req.to_string()).unwrap();
    fs::write(target_dir.join("results.json"), rep_res.to_string()).unwrap();
    let canonical_target_dir = normalize_user_facing_path(&fs::canonicalize(&target_dir).unwrap());

    let sibling_id = "test-diff-id-unchanged-sib";
    let mut sib_req = full_request(&fixture.root, "2026-12-14T09:00:00.000Z");
    sib_req["runId"] = json!(sibling_id);
    sib_req["owner"] = json!(owner);
    let mut sib_res = passed_results();
    sib_res["runId"] = json!(sibling_id);
    sib_res["ended"] = json!("2026-12-14T09:00:30.000Z");
    write_run(&runs_dir, sibling_id, sib_req, Some(sib_res));

    let t0 = std::time::Instant::now();
    fixture
        .state
        .refresh_test_runs_from_with_clock("initial", &|| t0);
    fixture
        .state
        .refresh_test_runs_from_with_clock("active", &|| t0 + Duration::from_secs(2));
    assert!(
        fixture
            .state
            .inner
            .lock()
            .unwrap()
            .test_runs
            .incremental_scan
            .entries_by_dir
            .contains_key(&canonical_target_dir)
    );

    // Compact an earlier run (`original_id`) whose durable fallback points to
    // the same `target_dir` while `incremental_scan` currently indexes that
    // directory under `replacement_id`.
    {
        let mut inner = fixture.state.inner.lock().unwrap();
        let entry = inner
            .test_runs
            .entries
            .with_run_id(replacement_id)
            .next()
            .expect("replacement entry indexed")
            .clone();
        let mut summary = entry.summary.clone();
        summary.run_id = original_id.to_owned();
        inner.test_run_compacted.insert(
            original_id.to_owned(),
            TestRunCompacted {
                compacted: true,
                request_identity: None,
                summary,
                registration: None,
                observations: Vec::new(),
                request_stamp: entry.disk.request_stamp,
                results_stamp: entry.disk.results_stamp,
                reason: "Compacted fallback with replacement runId in same dir.".to_owned(),
                artifact_conflict: false,
                artifact_unavailable: false,
            },
        );
        inner
            .test_runs
            .compactions_durable
            .insert(original_id.to_owned());
    }

    TEST_RUN_DIR_ENUMERATIONS.with(|c| c.set(0));
    TEST_RUN_SCANNED_EVALUATIONS.with(|c| c.set(0));
    fixture
        .state
        .refresh_test_runs_from_with_clock("active", &|| t0 + Duration::from_secs(4));
    assert_eq!(
        TEST_RUN_DIR_ENUMERATIONS.with(|c| c.get()),
        0,
        "pruning by target dir_key must not re-enumerate the parent directory"
    );
    assert_eq!(
        TEST_RUN_SCANNED_EVALUATIONS.with(|c| c.get()),
        0,
        "pruning by target dir_key must not evaluate unchanged siblings"
    );
    let inner = fixture.state.inner.lock().unwrap();
    assert!(
        !inner
            .test_runs
            .incremental_scan
            .entries_by_dir
            .contains_key(&canonical_target_dir),
        "installed compacted target dir must be pruned even when indexed under a different runId"
    );
    assert!(
        !inner.test_runs.parsed.contains_key(&canonical_target_dir),
        "installed compacted target dir must be removed from parsed cache"
    );
    assert!(
        inner
            .test_runs
            .entries
            .with_run_id(replacement_id)
            .next()
            .is_none(),
        "replacement runId occupying the compacted directory must be removed from live entries"
    );
    assert!(
        inner
            .test_runs
            .entries
            .with_run_id(sibling_id)
            .next()
            .is_some(),
        "unchanged sibling must remain indexed"
    );
}
