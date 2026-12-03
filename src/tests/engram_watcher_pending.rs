// Production ingress, coalescing and fence routing, including paths which
// have disappeared before delivery. No native filesystem watcher is started.
use super::*;
use notify::event::{CreateKind, ModifyKind, RemoveKind, RenameMode};

fn deliver(turn: &EOCheckedTurn, event: NotifyEvent) -> Vec<WorkspaceFileChangeEvent> {
    let mut pending = WorkspacePendingChanges::default();
    pending.ingest(
        Ok(event),
        EngramHost::watcher_arrival_now(),
        std::time::Instant::now(),
    );
    turn.state.process_workspace_dirty_batch(pending.take())
}

#[test]
fn watcher_pending_windows_delete_and_rename_in_own_scratch_do_not_fence() {
    let (turn, worktree) = ordinary_carried_turn("pending-own-scratch");
    ordinary_launch_gate(&turn, &worktree, false);
    let scratch = worktree.join(".tmp");
    fs::create_dir_all(&scratch).unwrap();
    let gone = scratch.join("gone.txt");
    fs::write(&gone, "fixture").unwrap();
    fs::remove_file(&gone).unwrap();
    assert!(
        deliver(
            &turn,
            NotifyEvent::new(NotifyEventKind::Remove(RemoveKind::Any)).add_path(gone)
        )
        .is_empty(),
        "own worktree .tmp scratch delete should not notify"
    );
    assert!(
        deliver(
            &turn,
            NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Name(RenameMode::Both)))
                .add_path(scratch.join("old"))
                .add_path(scratch.join("new")),
        )
        .is_empty(),
        "own worktree .tmp scratch rename should not notify"
    );
    assert!(turn.record(|r| r.engram.carried_checks[0].fence.is_none()));
    // The same production path must still fence a real source deletion.
    deliver(
        &turn,
        NotifyEvent::new(NotifyEventKind::Remove(RemoveKind::Any))
            .add_path(worktree.join("README.md")),
    );
    assert!(turn.record(|r| r.engram.carried_checks[0].fence.is_some()));
}

#[test]
fn watcher_pending_cargo_folder_create_and_rename_remain_candidates() {
    let (turn, worktree) = ordinary_carried_turn("pending-cargo-sibling");
    fs::write(worktree.join(".gitignore"), "target/\n").unwrap();
    ordinary_launch_gate(&turn, &worktree, false);
    let sibling = worktree.join("targetVsXPcL");
    fs::create_dir(&sibling).unwrap();
    deliver(
        &turn,
        NotifyEvent::new(NotifyEventKind::Create(CreateKind::Folder)).add_path(sibling.clone()),
    );
    assert!(turn.record(|r| r.engram.carried_checks[0].fence.is_none()));
    assert!(turn.record(|r| {
        !r.engram.carried_checks[0]
            .check
            .watcher_cargo_candidates
            .is_empty()
    }));
    fs::write(sibling.join("CACHEDIR.TAG"), "cargo cache\n").unwrap();
    fs::rename(&sibling, worktree.join("target")).unwrap();
    deliver(
        &turn,
        NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Name(RenameMode::Both)))
            .add_path(sibling)
            .add_path(worktree.join("target")),
    );
    assert!(turn.record(|r| r.engram.carried_checks[0].fence.is_none()));
    let run = finish_run(&worktree, "passed", &"f".repeat(64));
    turn.state.poll_engram_carried_runs();
    assert_carried_artifact_custody(&turn, &run, true);
}

#[test]
fn watcher_pending_nested_repository_marker_routes_to_nested_check_only() {
    let (turn, worktree) = ordinary_carried_turn("pending-nested-route");
    ordinary_launch_gate(&turn, &worktree, false);
    let nested = worktree.join(".tmp/nested");
    fs::create_dir_all(&nested).unwrap();
    run_git_test_command_output(&nested, &["init"]);
    // Two root targets share the observation owner; only routing is judged,
    // not terminal artifact custody for this synthetic second check.
    turn.record_mut(|r| {
        let mut nested_check = r.engram.carried_checks[0].clone();
        nested_check.check.target.root = fs::canonicalize(&nested).unwrap();
        r.engram.carried_checks.push(nested_check);
    });
    deliver(
        &turn,
        NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Name(RenameMode::Both)))
            .add_path(nested.join("old"))
            .add_path(nested.join("new")),
    );
    turn.record(|r| {
        assert!(r.engram.carried_checks[0].fence.is_none());
        assert!(r.engram.carried_checks[1].fence.is_some());
    });
}

#[test]
fn watcher_pending_local_budget_collapse_does_not_fence_another_worktree() {
    let (turn, worktree) = ordinary_carried_turn("pending-other-root");
    ordinary_launch_gate(&turn, &worktree, false);
    let other = turn.root.join("other-repository");
    fs::create_dir_all(&other).unwrap();
    run_git_test_command_output(&other, &["init"]);
    let mut pending = WorkspacePendingChanges::default();
    for n in 0..6000 {
        let path = other.join(format!("src/d{}/f{}", n / 50, n % 50));
        pending.ingest(
            Ok(NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Any)).add_path(path)),
            EngramHost::watcher_arrival_now(),
            std::time::Instant::now(),
        );
    }
    let batch = pending.take();
    assert!(!batch.is_empty());
    assert!(
        batch
            .iter()
            .any(|(_, fact)| fact.kind == WorkspaceFileChangeKind::Subtree)
    );
    assert!(batch.iter().all(|(path, _)| path.starts_with(&other)));
    turn.state.process_workspace_dirty_batch(batch);
    assert!(turn.record(|r| r.engram.carried_checks[0].fence.is_none()));
}

#[test]
fn watcher_pending_scratch_alias_into_source_fences_open_check_without_ui_publication() {
    let (turn, worktree) = ordinary_carried_turn("pending-scratch-alias");
    let source_dir = worktree.join("src");
    fs::create_dir_all(&source_dir).unwrap();
    let source_file = source_dir.join("lib.rs");
    fs::write(&source_file, "pub fn before() {}\n").unwrap();
    run_git_test_command_output(&worktree, &["add", "--", "src/lib.rs"]);
    let scratch = worktree.join(".tmp");
    fs::create_dir_all(scratch.join("plain")).unwrap();
    let alias = scratch.join("alias");
    #[cfg(windows)]
    {
        let output = Command::new("cmd")
            .args(["/d", "/c", "mklink", "/J"])
            .arg(&alias)
            .arg(&source_dir)
            .output()
            .expect("create fixture junction");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    #[cfg(unix)]
    std::os::unix::fs::symlink(&source_dir, &alias).unwrap();

    ordinary_launch_gate(&turn, &worktree, false);
    let scopes = collect_workspace_file_watch_scopes(&turn.state);

    // Plain `.tmp/` file churn must neither publish to UI nor fence the open check.
    let plain_file = scratch.join("plain").join("churn.txt");
    fs::write(&plain_file, "scratch\n").unwrap();
    let plain_event = NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Data(
        notify::event::DataChange::Any,
    )))
    .add_path(plain_file);
    let plain_pub = turn.state.process_workspace_watch_event(
        &plain_event,
        &WorkspaceWatchObservation::capture(&plain_event),
        EngramHost::watcher_arrival_now(),
        &scopes,
    );
    assert!(
        plain_pub.is_empty(),
        "plain .tmp/ churn must not publish to UI"
    );
    assert!(
        turn.record(|r| r.engram.carried_checks[0].fence.is_none()),
        "plain .tmp/ churn must not fence open check"
    );

    // An event delivered through `.tmp/alias` pointing into tracked `src/`
    // must still reach Engram's canonical routing and fence the open check,
    // without publishing `.tmp/` noise to UI SSE.
    let aliased_event = NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Data(
        notify::event::DataChange::Any,
    )))
    .add_path(alias.join("lib.rs"));
    let aliased_pub = turn.state.process_workspace_watch_event(
        &aliased_event,
        &WorkspaceWatchObservation::capture(&aliased_event),
        EngramHost::watcher_arrival_now(),
        &scopes,
    );
    assert!(
        aliased_pub.is_empty(),
        "scratch alias forwarding stays off UI SSE publication"
    );
    assert!(
        turn.record(|r| r.engram.carried_checks[0].fence.is_some()),
        "source change delivered through a .tmp/ symlink or junction must fence the open check"
    );

    // Remove only the link itself, never recursing into `src/`.
    #[cfg(windows)]
    fs::remove_dir(&alias).unwrap();
    #[cfg(unix)]
    fs::remove_file(&alias).unwrap();
}

#[test]
fn watcher_pending_scratch_burst_preserves_aliased_write_and_never_fences_plain_overflow() {
    let (turn, worktree) = ordinary_carried_turn("pending-scratch-burst-alias");
    let source_dir = worktree.join("src");
    fs::create_dir_all(&source_dir).unwrap();
    let source_file = source_dir.join("lib.rs");
    fs::write(&source_file, "pub fn before() {}\n").unwrap();
    run_git_test_command_output(&worktree, &["add", "--", "src/lib.rs"]);
    let scratch = worktree.join(".tmp");
    fs::create_dir_all(&scratch).unwrap();
    let alias = scratch.join("alias");
    #[cfg(windows)]
    {
        let output = Command::new("cmd")
            .args(["/d", "/c", "mklink", "/J"])
            .arg(&alias)
            .arg(&source_dir)
            .output()
            .expect("create fixture junction");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    #[cfg(unix)]
    std::os::unix::fs::symlink(&source_dir, &alias).unwrap();

    // Also create a plain nested fixture directory and remove a sibling file
    // before drain to model concurrent cargo test fixture churn.
    let fixture_dir = scratch.join("fixture-churn");
    fs::create_dir_all(&fixture_dir).unwrap();
    let vanished_file = fixture_dir.join("gone.txt");
    fs::write(&vanished_file, "tmp\n").unwrap();
    fs::remove_file(&vanished_file).unwrap();

    ordinary_launch_gate(&turn, &worktree, false);
    let scopes = collect_workspace_file_watch_scopes(&turn.state);
    let (live_roots, has_active_checks) = {
        let inner = turn.state.inner.lock().unwrap();
        (
            Arc::clone(&inner.workspace_watch_live_roots),
            Arc::clone(&inner.workspace_watch_has_active_checks),
        )
    };
    let make_pending = || {
        let mut pending = WorkspacePendingChanges::default();
        pending.watch_roots = scopes.iter().map(|scope| scope.root_path.clone()).collect();
        pending.live_watch_roots = Some(Arc::clone(&live_roots));
        pending.has_active_engram_checks = Some(Arc::clone(&has_active_checks));
        pending
    };

    // 1. Negative regression: an untouched existing `.tmp/alias -> src` plus
    // enough plain sibling notifications (>512) to overflow the scratch trie
    // onto `<worktree>/.tmp` (routed through production `ingest_workspace_notify_event`)
    // must neither publish to UI nor fence the check, and must record an
    // explicit scratch-overflow diagnostic.
    let _ = take_workspace_watch_diagnostics();
    let overflow_pending = Mutex::new(make_pending());
    let now = std::time::Instant::now();
    let _ = ingest_workspace_notify_event(
        &overflow_pending,
        Ok(NotifyEvent::new(NotifyEventKind::Remove(RemoveKind::File)).add_path(vanished_file)),
        EngramHost::watcher_arrival_now(),
        now,
    );
    for ordinal in 0..600 {
        let sibling = scratch
            .join(format!("plain-{ordinal:03}"))
            .join("churn.txt");
        let _ = ingest_workspace_notify_event(
            &overflow_pending,
            Ok(NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Data(
                notify::event::DataChange::Any,
            )))
            .add_path(sibling)),
            EngramHost::watcher_arrival_now(),
            now,
        );
    }
    assert!(
        overflow_pending.lock().unwrap().due(now),
        "heavy scratch burst should trigger early drain before the debounce timer expires"
    );
    let overflow_batch = overflow_pending.lock().unwrap().take();
    assert!(
        overflow_batch
            .iter()
            .any(|(path, fact)| fact.scratch_alias_only
                && fact.kind == WorkspaceFileChangeKind::Subtree
                && *path == normalize_user_facing_path(&scratch)),
        "exceeding the per-root scratch child budget should collapse onto <worktree>/.tmp"
    );
    let overflow_pub = turn.state.process_workspace_dirty_batch(overflow_batch);
    assert!(
        overflow_pub.is_empty(),
        "collapsed scratch events must never publish to UI SSE"
    );
    assert!(
        turn.record(|r| r.engram.carried_checks[0].fence.is_none()),
        "plain scratch overflow must not fence the open check even when an untouched .tmp/alias exists"
    );
    let diagnostics = take_workspace_watch_diagnostics();
    assert!(
        diagnostics
            .iter()
            .any(|line| line.contains("scratch_overflow")
                && line.contains("scope_idx=")
                && line.contains("root_key=")
                && line.contains("detail_lost=true")),
        "genuine scratch detail loss should emit a scoped watcher diagnostic, got: {diagnostics:?}"
    );

    // 2. Positive regression: an actual aliased write under `.tmp/alias` mixed
    // with 80 sibling scratch directories stays exact through coalescing and
    // fences the open check without UI publication.
    let mut burst_pending = make_pending();
    burst_pending.ingest(
        Ok(NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Data(
            notify::event::DataChange::Any,
        )))
        .add_path(alias.join("lib.rs"))),
        EngramHost::watcher_arrival_now(),
        now,
    );
    for ordinal in 0..80 {
        let sibling = scratch.join(format!("sib-{ordinal:03}")).join("churn.txt");
        burst_pending.ingest(
            Ok(NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Data(
                notify::event::DataChange::Any,
            )))
            .add_path(sibling)),
            EngramHost::watcher_arrival_now(),
            now,
        );
    }
    let burst_batch = burst_pending.take();
    assert!(
        burst_batch
            .iter()
            .any(|(path, fact)| fact.scratch_alias_only
                && *path == normalize_user_facing_path(&alias.join("lib.rs"))),
        "aliased scratch write should stay exact alongside 80 plain sibling scratch dirs"
    );
    let burst_pub = turn.state.process_workspace_dirty_batch(burst_batch);
    assert!(
        burst_pub.is_empty(),
        "scratch alias forwarding must stay off UI SSE publication"
    );
    assert!(
        turn.record(|r| r.engram.carried_checks[0].fence.is_some()),
        "delivered aliased write mixed with plain sibling scratch churn must fence the open check"
    );

    #[cfg(windows)]
    fs::remove_dir(&alias).unwrap();
    #[cfg(unix)]
    fs::remove_file(&alias).unwrap();
}

#[test]
fn watcher_pending_nested_worktree_scratch_is_isolated_from_outer_scratch_overflow() {
    let (turn, outer) = ordinary_carried_turn("pending-nested-scratch-isolation");
    let nested = outer.join(".tmp").join("wt");
    let nested_src = nested.join("src");
    fs::create_dir_all(&nested_src).unwrap();
    run_git_test_command_output(&nested, &["init"]);
    fs::write(nested_src.join("lib.rs"), "pub fn nested() {}\n").unwrap();
    run_git_test_command_output(&nested, &["add", "--", "src/lib.rs"]);

    let nested_scratch = nested.join(".tmp");
    fs::create_dir_all(&nested_scratch).unwrap();
    let nested_alias = nested_scratch.join("alias");
    #[cfg(windows)]
    {
        let output = Command::new("cmd")
            .args(["/d", "/c", "mklink", "/J"])
            .arg(&nested_alias)
            .arg(&nested_src)
            .output()
            .expect("create nested fixture junction");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    #[cfg(unix)]
    std::os::unix::fs::symlink(&nested_src, &nested_alias).unwrap();

    ordinary_launch_gate(&turn, &outer, false);
    // Register the nested worktree as a separately watched local root and give
    // it its own carried check alongside the outer repository's check.
    turn.state
        .create_project(CreateProjectRequest {
            name: Some("Nested Worktree".to_owned()),
            root_path: nested.to_string_lossy().into_owned(),
            remote_id: default_local_remote_id(),
        })
        .unwrap();
    turn.record_mut(|r| {
        let mut nested_check = r.engram.carried_checks[0].clone();
        nested_check.check.target.root = fs::canonicalize(&nested).unwrap();
        r.engram.carried_checks.push(nested_check);
    });

    let scopes = collect_workspace_file_watch_scopes(&turn.state);
    let (live_roots, has_active_checks) = {
        let inner = turn.state.inner.lock().unwrap();
        (
            Arc::clone(&inner.workspace_watch_live_roots),
            Arc::clone(&inner.workspace_watch_has_active_checks),
        )
    };
    let mut pending = WorkspacePendingChanges::default();
    pending.watch_roots = scopes.iter().map(|scope| scope.root_path.clone()).collect();
    pending.live_watch_roots = Some(live_roots);
    pending.has_active_engram_checks = Some(has_active_checks);

    // Enqueue a write through `outer/.tmp/wt/.tmp/alias/lib.rs`, then overflow
    // `outer/.tmp` with 600 sibling scratch directories.
    let now = std::time::Instant::now();
    pending.ingest(
        Ok(NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Data(
            notify::event::DataChange::Any,
        )))
        .add_path(nested_alias.join("lib.rs"))),
        EngramHost::watcher_arrival_now(),
        now,
    );
    let outer_scratch = outer.join(".tmp");
    for ordinal in 0..600 {
        let sibling = outer_scratch
            .join(format!("outer-sib-{ordinal:03}"))
            .join("churn.txt");
        pending.ingest(
            Ok(NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Data(
                notify::event::DataChange::Any,
            )))
            .add_path(sibling)),
            EngramHost::watcher_arrival_now(),
            now,
        );
    }

    let batch = pending.take();
    let publication = turn.state.process_workspace_dirty_batch(batch);
    assert!(
        publication.is_empty(),
        "isolated scratch events must not publish to UI SSE"
    );
    turn.record(|r| {
        assert!(
            r.engram.carried_checks[0].fence.is_none(),
            "outer plain scratch overflow must not fence the outer repository check"
        );
        assert!(
            r.engram.carried_checks[1].fence.is_some(),
            "outer scratch overflow must not hide an aliased write in a watched nested worktree"
        );
    });

    #[cfg(windows)]
    fs::remove_dir(&nested_alias).unwrap();
    #[cfg(unix)]
    fs::remove_file(&nested_alias).unwrap();
}

#[test]
fn watcher_pending_scratch_grouped_descendant_burst_preserves_alias_and_reports_descendant_collapse()
 {
    let (turn, worktree) = ordinary_carried_turn("pending-scratch-grouped-descendant");
    let source_dir = worktree.join("src");
    fs::create_dir_all(&source_dir).unwrap();
    fs::write(source_dir.join("lib.rs"), "pub fn grouped() {}\n").unwrap();
    run_git_test_command_output(&worktree, &["add", "--", "src/lib.rs"]);
    let group_dir = worktree.join(".tmp").join("group");
    fs::create_dir_all(&group_dir).unwrap();
    let alias = group_dir.join("alias");
    #[cfg(windows)]
    {
        let output = Command::new("cmd")
            .args(["/d", "/c", "mklink", "/J"])
            .arg(&alias)
            .arg(&source_dir)
            .output()
            .expect("create grouped fixture junction");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    #[cfg(unix)]
    std::os::unix::fs::symlink(&source_dir, &alias).unwrap();

    ordinary_launch_gate(&turn, &worktree, false);
    let scopes = collect_workspace_file_watch_scopes(&turn.state);
    let (live_roots, has_active_checks) = {
        let inner = turn.state.inner.lock().unwrap();
        (
            Arc::clone(&inner.workspace_watch_live_roots),
            Arc::clone(&inner.workspace_watch_has_active_checks),
        )
    };
    let make_pending = || {
        let mut pending = WorkspacePendingChanges::default();
        pending.watch_roots = scopes.iter().map(|scope| scope.root_path.clone()).collect();
        pending.live_watch_roots = Some(Arc::clone(&live_roots));
        pending.has_active_engram_checks = Some(Arc::clone(&has_active_checks));
        pending
    };

    // 1. Plain descendant overflow under `.tmp/plain-group` (>512 siblings)
    // must trigger early drain, leave the open check unfenced, and still emit
    // a scoped `scratch_overflow` diagnostic even though the collapsed node is
    // below `<root>/.tmp`.
    let _ = take_workspace_watch_diagnostics();
    let plain_group = worktree.join(".tmp").join("plain-group");
    fs::create_dir_all(&plain_group).unwrap();
    let mut overflow_pending = make_pending();
    let now = std::time::Instant::now();
    for ordinal in 0..600 {
        let sibling = plain_group
            .join(format!("leaf-{ordinal:03}"))
            .join("churn.txt");
        overflow_pending.ingest(
            Ok(NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Data(
                notify::event::DataChange::Any,
            )))
            .add_path(sibling)),
            EngramHost::watcher_arrival_now(),
            now,
        );
    }
    assert!(
        overflow_pending.due(now),
        "descendant scratch collapse should trigger early drain"
    );
    let overflow_pub = turn
        .state
        .process_workspace_dirty_batch(overflow_pending.take());
    assert!(overflow_pub.is_empty());
    assert!(
        turn.record(|r| r.engram.carried_checks[0].fence.is_none()),
        "plain descendant scratch overflow must not fence the open check"
    );
    let diagnostics = take_workspace_watch_diagnostics();
    assert!(
        diagnostics
            .iter()
            .any(|line| line.contains("scratch_overflow")
                && line.contains("scope_idx=")
                && line.contains("root_key=")
                && line.contains("detail_lost=true")),
        "descendant scratch collapse should emit a scoped diagnostic, got: {diagnostics:?}"
    );

    // 2. Delivered `.tmp/group/alias/lib.rs` mixed with 80 plain sibling paths
    // under `.tmp/group` must NOT collapse at 64 children and must fence the
    // open check without UI publication.
    let mut grouped_pending = make_pending();
    grouped_pending.ingest(
        Ok(NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Data(
            notify::event::DataChange::Any,
        )))
        .add_path(alias.join("lib.rs"))),
        EngramHost::watcher_arrival_now(),
        now,
    );
    for ordinal in 0..80 {
        let sibling = group_dir
            .join(format!("sib-{ordinal:03}"))
            .join("churn.txt");
        grouped_pending.ingest(
            Ok(NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Data(
                notify::event::DataChange::Any,
            )))
            .add_path(sibling)),
            EngramHost::watcher_arrival_now(),
            now,
        );
    }
    let grouped_batch = grouped_pending.take();
    assert!(
        grouped_batch
            .iter()
            .any(|(path, fact)| fact.scratch_alias_only
                && *path == normalize_user_facing_path(&alias.join("lib.rs"))),
        "grouped descendant alias write must remain exact alongside 80 plain siblings"
    );
    let grouped_pub = turn.state.process_workspace_dirty_batch(grouped_batch);
    assert!(grouped_pub.is_empty());
    assert!(
        turn.record(|r| r.engram.carried_checks[0].fence.is_some()),
        "grouped descendant alias write must fence the open check"
    );

    #[cfg(windows)]
    fs::remove_dir(&alias).unwrap();
    #[cfg(unix)]
    fs::remove_file(&alias).unwrap();
}

#[test]
fn watcher_pending_many_watched_roots_preserve_aliased_scratch_write_past_32_roots() {
    let (turn, target_root) = ordinary_carried_turn("pending-scratch-33rd-root");
    let source_dir = target_root.join("src");
    fs::create_dir_all(&source_dir).unwrap();
    fs::write(source_dir.join("lib.rs"), "pub fn thirty_third() {}\n").unwrap();
    run_git_test_command_output(&target_root, &["add", "--", "src/lib.rs"]);
    let target_scratch = target_root.join(".tmp");
    fs::create_dir_all(&target_scratch).unwrap();
    let alias = target_scratch.join("alias");
    #[cfg(windows)]
    {
        let output = Command::new("cmd")
            .args(["/d", "/c", "mklink", "/J"])
            .arg(&alias)
            .arg(&source_dir)
            .output()
            .expect("create 33rd-root fixture junction");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    #[cfg(unix)]
    std::os::unix::fs::symlink(&source_dir, &alias).unwrap();

    ordinary_launch_gate(&turn, &target_root, false);
    let mut watch_roots: Vec<PathBuf> = collect_workspace_file_watch_scopes(&turn.state)
        .into_iter()
        .map(|scope| scope.root_path)
        .collect();
    let filler_roots: Vec<PathBuf> = (0..32)
        .map(|idx| normalize_user_facing_path(&turn.root.join(format!("filler-root-{idx:02}"))))
        .collect();
    watch_roots.extend(filler_roots.iter().cloned());

    let (live_roots, has_active_checks) = {
        let inner = turn.state.inner.lock().unwrap();
        (
            Arc::clone(&inner.workspace_watch_live_roots),
            Arc::clone(&inner.workspace_watch_has_active_checks),
        )
    };
    let mut pending = WorkspacePendingChanges::default();
    pending.watch_roots = watch_roots;
    pending.live_watch_roots = Some(live_roots);
    pending.has_active_engram_checks = Some(has_active_checks);

    // Enqueue one plain scratch file in each of 32 distinct watched roots
    // (staying well below the 256-node threshold), then enqueue an aliased
    // source write in the 33rd watched root.
    let now = std::time::Instant::now();
    for root in &filler_roots {
        pending.ingest(
            Ok(NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Data(
                notify::event::DataChange::Any,
            )))
            .add_path(root.join(".tmp").join("plain.txt"))),
            EngramHost::watcher_arrival_now(),
            now,
        );
    }
    assert!(
        pending.due(now),
        "reaching 32 distinct scratch roots should trigger early drain"
    );
    pending.ingest(
        Ok(NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Data(
            notify::event::DataChange::Any,
        )))
        .add_path(alias.join("lib.rs"))),
        EngramHost::watcher_arrival_now(),
        now,
    );

    let batch = pending.take();
    assert!(
        batch.iter().any(|(path, fact)| fact.scratch_alias_only
            && *path == normalize_user_facing_path(&alias.join("lib.rs"))),
        "33rd watched root alias write must not be dropped by a 32-root cap"
    );
    let publication = turn.state.process_workspace_dirty_batch(batch);
    assert!(publication.is_empty());
    assert!(
        turn.record(|r| r.engram.carried_checks[0].fence.is_some()),
        "33rd watched root alias write must still fence its open check"
    );

    #[cfg(windows)]
    fs::remove_dir(&alias).unwrap();
    #[cfg(unix)]
    fs::remove_file(&alias).unwrap();
}

#[test]
fn watcher_pending_scratch_collapse_at_alias_itself_fences_and_reports_overflow() {
    let (turn, worktree) = ordinary_carried_turn("pending-scratch-collapse-at-alias");
    let source_dir = worktree.join("src");
    fs::create_dir_all(&source_dir).unwrap();
    fs::write(source_dir.join("lib.rs"), "pub fn aliased() {}\n").unwrap();
    run_git_test_command_output(&worktree, &["add", "--", "src/lib.rs"]);
    let scratch = worktree.join(".tmp");
    fs::create_dir_all(&scratch).unwrap();
    let alias = scratch.join("alias");
    #[cfg(windows)]
    {
        let output = Command::new("cmd")
            .args(["/d", "/c", "mklink", "/J"])
            .arg(&alias)
            .arg(&source_dir)
            .output()
            .expect("create collapse-at-alias fixture junction");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    #[cfg(unix)]
    std::os::unix::fs::symlink(&source_dir, &alias).unwrap();

    ordinary_launch_gate(&turn, &worktree, false);
    let scopes = collect_workspace_file_watch_scopes(&turn.state);
    let (live_roots, has_active_checks) = {
        let inner = turn.state.inner.lock().unwrap();
        (
            Arc::clone(&inner.workspace_watch_live_roots),
            Arc::clone(&inner.workspace_watch_has_active_checks),
        )
    };
    let mut pending = WorkspacePendingChanges::default();
    pending.watch_roots = scopes.iter().map(|scope| scope.root_path.clone()).collect();
    pending.live_watch_roots = Some(live_roots);
    pending.has_active_engram_checks = Some(has_active_checks);

    // Enqueue >512 distinct child writes directly under `.tmp/alias` so the
    // scratch trie collapses at the `.tmp/alias` node itself.
    let _ = take_workspace_watch_diagnostics();
    let now = std::time::Instant::now();
    for ordinal in 0..600 {
        pending.ingest(
            Ok(NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Data(
                notify::event::DataChange::Any,
            )))
            .add_path(alias.join(format!("file-{ordinal:03}.rs")))),
            EngramHost::watcher_arrival_now(),
            now,
        );
    }
    // A metadata-only notification on the stable alias itself (without
    // replacing or renaming the link) must not suppress alias target routing.
    pending.ingest(
        Ok(
            NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Metadata(
                notify::event::MetadataKind::Permissions,
            )))
            .add_path(alias.clone()),
        ),
        EngramHost::watcher_arrival_now(),
        now,
    );
    assert!(
        pending.due(now),
        "collapse at alias node should trigger early drain"
    );
    let batch = pending.take();
    assert!(
        batch.iter().any(|(path, fact)| fact.scratch_alias_only
            && fact.scratch_collapsed
            && !fact.namespace_event
            && fact.kind == WorkspaceFileChangeKind::Subtree
            && *path == normalize_user_facing_path(&alias)),
        "child overflow under .tmp/alias plus metadata-only event must collapse onto .tmp/alias with scratch_collapsed=true and scratch_namespace_event=false"
    );
    let publication = turn.state.process_workspace_dirty_batch(batch);
    assert!(
        publication.is_empty(),
        "collapsed scratch alias events must never publish to UI SSE"
    );
    assert!(
        turn.record(|r| r.engram.carried_checks[0].fence.is_some()),
        "collapse at .tmp/alias itself must still fence the open check via its aliased target"
    );
    let diagnostics = take_workspace_watch_diagnostics();
    assert!(
        diagnostics
            .iter()
            .any(|line| line.contains("scratch_overflow")
                && line.contains("scope_idx=")
                && line.contains("root_key=")
                && line.contains("detail_lost=true")),
        "collapse at .tmp/alias should also emit the scoped scratch_overflow diagnostic, got: {diagnostics:?}"
    );

    #[cfg(windows)]
    fs::remove_dir(&alias).unwrap();
    #[cfg(unix)]
    fs::remove_file(&alias).unwrap();
}

#[test]
fn watcher_pending_scratch_total_budget_bounds_memory_evicts_noisy_root_first_and_reports_global_overflow()
 {
    let (turn, quiet_root) = ordinary_carried_turn("pending-scratch-total-budget");
    let source_dir = quiet_root.join("src");
    fs::create_dir_all(&source_dir).unwrap();
    fs::write(source_dir.join("lib.rs"), "pub fn quiet() {}\n").unwrap();
    run_git_test_command_output(&quiet_root, &["add", "--", "src/lib.rs"]);
    let quiet_scratch = quiet_root.join(".tmp");
    fs::create_dir_all(&quiet_scratch).unwrap();
    let quiet_alias = quiet_scratch.join("alias");
    #[cfg(windows)]
    {
        let output = Command::new("cmd")
            .args(["/d", "/c", "mklink", "/J"])
            .arg(&quiet_alias)
            .arg(&source_dir)
            .output()
            .expect("create quiet-root fixture junction");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    #[cfg(unix)]
    std::os::unix::fs::symlink(&source_dir, &quiet_alias).unwrap();

    ordinary_launch_gate(&turn, &quiet_root, false);
    let mut watch_roots: Vec<PathBuf> = collect_workspace_file_watch_scopes(&turn.state)
        .into_iter()
        .map(|scope| scope.root_path)
        .collect();
    let extra_roots: Vec<PathBuf> = (0..180)
        .map(|idx| normalize_user_facing_path(&turn.root.join(format!("extra-root-{idx:03}"))))
        .collect();
    watch_roots.extend(extra_roots.iter().cloned());

    let (live_roots, has_active_checks) = {
        let inner = turn.state.inner.lock().unwrap();
        (
            Arc::clone(&inner.workspace_watch_live_roots),
            Arc::clone(&inner.workspace_watch_has_active_checks),
        )
    };
    let mut pending = WorkspacePendingChanges::default();
    pending.watch_roots = watch_roots;
    pending.live_watch_roots = Some(live_roots);
    pending.has_active_engram_checks = Some(has_active_checks);

    // Fill several noisy roots near the cross-root node/byte budget, then
    // enqueue a single aliased write in `quiet_root` and overflow past the
    // 128-root map cap with 180 distinct watched roots in one batch.
    let _ = take_workspace_watch_diagnostics();
    let now = std::time::Instant::now();
    for noisy_idx in 0..4 {
        for file_idx in 0..450 {
            pending.ingest(
                Ok(NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Data(
                    notify::event::DataChange::Any,
                )))
                .add_path(
                    extra_roots[noisy_idx]
                        .join(".tmp")
                        .join(format!("dir-{file_idx:03}"))
                        .join("churn.txt"),
                )),
                EngramHost::watcher_arrival_now(),
                now,
            );
        }
    }
    pending.ingest(
        Ok(NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Data(
            notify::event::DataChange::Any,
        )))
        .add_path(quiet_alias.join("lib.rs"))),
        EngramHost::watcher_arrival_now(),
        now,
    );
    for extra in &extra_roots[4..] {
        pending.ingest(
            Ok(NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Data(
                notify::event::DataChange::Any,
            )))
            .add_path(extra.join(".tmp").join("plain.txt"))),
            EngramHost::watcher_arrival_now(),
            now,
        );
    }

    assert!(
        pending.scratch_roots.len() <= 128,
        "scratch_roots map must stay bounded at <= 128 roots, got {}",
        pending.scratch_roots.len()
    );
    assert!(
        pending.scratch_total_nodes <= 4096,
        "scratch_total_nodes must stay bounded at <= 4096, got {}",
        pending.scratch_total_nodes
    );
    assert!(
        pending.scratch_total_bytes <= 512 * 1024,
        "scratch_total_bytes must stay bounded at <= 512 KiB, got {}",
        pending.scratch_total_bytes
    );

    let batch = pending.take();
    assert_eq!(pending.scratch_total_nodes, 0);
    assert_eq!(pending.scratch_total_bytes, 0);
    let publication = turn.state.process_workspace_dirty_batch(batch);
    assert!(publication.is_empty());
    assert!(
        turn.record(|r| r.engram.carried_checks[0].fence.is_some()),
        "collapsing noisy roots first should preserve the quiet root's aliased write and fence its check"
    );
    let diagnostics = take_workspace_watch_diagnostics();
    assert!(
        diagnostics
            .iter()
            .any(|line| line.contains("scratch_overflow")
                && line.contains("scope_idx=global")
                && line.contains("root_key=budget_exhausted")
                && line.contains("detail_lost=true")),
        "exceeding the cross-root scratch budget should emit a bounded global overflow diagnostic, got: {diagnostics:?}"
    );

    #[cfg(windows)]
    fs::remove_dir(&quiet_alias).unwrap();
    #[cfg(unix)]
    fs::remove_file(&quiet_alias).unwrap();
}

#[test]
fn watcher_pending_scratch_retargeted_alias_rename_does_not_falsely_fence_new_target() {
    // Queue a descendant write through `.tmp/alias` while it points at target A
    // (an unrelated plain directory), then retarget `.tmp/alias` to point at
    // tracked `src/` (target B) and deliver the rename event on `.tmp/alias`
    // before draining. Because a namespace event landed directly on `.tmp/alias`
    // in the same batch, drain must NOT misattribute the earlier descendant
    // write to target B, and must emit the scoped `scratch_overflow` loss
    // diagnostic instead.
    let (turn, worktree) = ordinary_carried_turn("pending-scratch-retarget-alias");
    let target_a = worktree.join(".tmp").join("target-a");
    let target_b = worktree.join("src");
    fs::create_dir_all(&target_a).unwrap();
    fs::create_dir_all(&target_b).unwrap();
    fs::write(target_b.join("lib.rs"), "pub fn target_b() {}\n").unwrap();
    run_git_test_command_output(&worktree, &["add", "--", "src/lib.rs"]);

    let scratch = worktree.join(".tmp");
    let alias = scratch.join("alias");
    let create_link = |link: &FsPath, target: &FsPath| {
        #[cfg(windows)]
        {
            let output = Command::new("cmd")
                .args(["/d", "/c", "mklink", "/J"])
                .arg(link)
                .arg(target)
                .output()
                .expect("create fixture junction");
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        #[cfg(unix)]
        std::os::unix::fs::symlink(target, link).unwrap();
    };
    let remove_link = |link: &FsPath| {
        #[cfg(windows)]
        fs::remove_dir(link).unwrap();
        #[cfg(unix)]
        fs::remove_file(link).unwrap();
    };

    create_link(&alias, &target_a);
    ordinary_launch_gate(&turn, &worktree, false);
    let scopes = collect_workspace_file_watch_scopes(&turn.state);
    let (live_roots, has_active_checks) = {
        let inner = turn.state.inner.lock().unwrap();
        (
            Arc::clone(&inner.workspace_watch_live_roots),
            Arc::clone(&inner.workspace_watch_has_active_checks),
        )
    };
    let mut pending = WorkspacePendingChanges::default();
    pending.watch_roots = scopes.iter().map(|scope| scope.root_path.clone()).collect();
    pending.live_watch_roots = Some(live_roots);
    pending.has_active_engram_checks = Some(has_active_checks);

    let _ = take_workspace_watch_diagnostics();
    let now = std::time::Instant::now();
    // 1. Descendant write arrives while `.tmp/alias` points at target A.
    pending.ingest(
        Ok(NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Data(
            notify::event::DataChange::Any,
        )))
        .add_path(alias.join("scratch.txt"))),
        EngramHost::watcher_arrival_now(),
        now,
    );
    // 2. Retarget `.tmp/alias` to tracked `src/` (target B) and deliver the
    // rename notification on `.tmp/alias` itself before draining.
    remove_link(&alias);
    create_link(&alias, &target_b);
    pending.ingest(
        Ok(
            NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Name(RenameMode::To)))
                .add_path(alias.clone()),
        ),
        EngramHost::watcher_arrival_now(),
        now,
    );

    let batch = pending.take();
    assert!(
        batch.iter().any(|(path, fact)| fact.scratch_alias_only
            && fact.scratch_collapsed
            && fact.namespace_event
            && *path == normalize_user_facing_path(&alias)),
        "rename collapsing queued descendants on .tmp/alias should mark both scratch_collapsed and scratch_namespace_event"
    );
    let publication = turn.state.process_workspace_dirty_batch(batch);
    assert!(publication.is_empty());
    assert!(
        turn.record(|r| r.engram.carried_checks[0].fence.is_none()),
        "retargeting .tmp/alias from target A to tracked src/ before drain must not falsely fence target B"
    );
    let diagnostics = take_workspace_watch_diagnostics();
    assert!(
        diagnostics
            .iter()
            .any(|line| line.contains("scratch_overflow")
                && line.contains("scope_idx=")
                && line.contains("root_key=")
                && line.contains("collapsed_facts=1")
                && line.contains("detail_lost=true")),
        "retargeted alias collapse should emit an aggregated scoped scratch_overflow diagnostic, got: {diagnostics:?}"
    );

    // 3. Post-budget-collapse retarget: force budget collapse (>512 child
    // writes) on `.tmp/alias` while it points at target A, THEN retarget
    // `.tmp/alias` to tracked `src/` (target B) and deliver `RenameMode::To`
    // (and separately delete/recreate via `Create(File)`) on the
    // already-collapsed `.tmp/alias` node before draining. Neither path may
    // falsely fence target B.
    for retarget_event in [
        NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Name(RenameMode::To)))
            .add_path(alias.clone()),
        NotifyEvent::new(NotifyEventKind::Create(CreateKind::File)).add_path(alias.clone()),
    ] {
        remove_link(&alias);
        create_link(&alias, &target_a);
        let _ = take_workspace_watch_diagnostics();
        let mut post_collapse_pending = WorkspacePendingChanges::default();
        post_collapse_pending.watch_roots =
            scopes.iter().map(|scope| scope.root_path.clone()).collect();
        let (live_roots, has_active_checks) = {
            let inner = turn.state.inner.lock().unwrap();
            (
                Arc::clone(&inner.workspace_watch_live_roots),
                Arc::clone(&inner.workspace_watch_has_active_checks),
            )
        };
        post_collapse_pending.live_watch_roots = Some(live_roots);
        post_collapse_pending.has_active_engram_checks = Some(has_active_checks);

        for ordinal in 0..600 {
            post_collapse_pending.ingest(
                Ok(NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Data(
                    notify::event::DataChange::Any,
                )))
                .add_path(alias.join(format!("pre-retarget-{ordinal:03}.txt")))),
                EngramHost::watcher_arrival_now(),
                now,
            );
        }
        remove_link(&alias);
        create_link(&alias, &target_b);
        post_collapse_pending.ingest(Ok(retarget_event), EngramHost::watcher_arrival_now(), now);

        let post_batch = post_collapse_pending.take();
        assert!(
            post_batch.iter().any(|(path, fact)| fact.scratch_alias_only
                && fact.scratch_collapsed
                && fact.namespace_event
                && *path == normalize_user_facing_path(&alias)),
            "direct event on already-collapsed .tmp/alias must still set scratch_namespace_event"
        );
        let post_pub = turn.state.process_workspace_dirty_batch(post_batch);
        assert!(post_pub.is_empty());
        assert!(
            turn.record(|r| r.engram.carried_checks[0].fence.is_none()),
            "retargeting an already-collapsed .tmp/alias to tracked src/ before drain must not falsely fence target B"
        );
        let post_diags = take_workspace_watch_diagnostics();
        assert!(
            post_diags
                .iter()
                .any(|line| line.contains("scratch_overflow")
                    && line.contains("scope_idx=")
                    && line.contains("root_key=")
                    && line.contains("detail_lost=true")),
            "post-collapse retarget should still emit the scoped scratch_overflow diagnostic, got: {post_diags:?}"
        );
    }

    remove_link(&alias);
}

#[test]
fn watcher_pending_scratch_budget_accounts_for_full_delivered_long_root_paths() {
    // Two watched roots with ~1,200-byte paths and 250 short leaf files each
    // would exceed 512 KiB of delivered path bytes in `take()` if prefix bytes
    // were omitted from delivery accounting. Verify the budget accounts for the
    // full `<root>/.tmp/...` delivered paths and bounds actual drained bytes.
    let base = PathBuf::from(if cfg!(windows) {
        "C:/long-root-budget"
    } else {
        "/long-root-budget"
    });
    let long_segment = "a".repeat(120);
    let make_long_root = |label: &str| {
        let mut path = base.join(label);
        for depth in 0..10 {
            path.push(format!("{long_segment}-{depth:02}"));
        }
        normalize_user_facing_path(&path)
    };
    let root_a = make_long_root("repo-a");
    let root_b = make_long_root("repo-b");
    assert!(root_a.as_os_str().len() > 1200);
    assert!(root_b.as_os_str().len() > 1200);

    let active_checks = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let mut pending = WorkspacePendingChanges::default();
    pending.watch_roots = vec![root_a.clone(), root_b.clone()];
    pending.has_active_engram_checks = Some(active_checks);

    let now = std::time::Instant::now();
    for idx in 0..250 {
        for root in [&root_a, &root_b] {
            pending.ingest(
                Ok(NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Data(
                    notify::event::DataChange::Any,
                )))
                .add_path(root.join(".tmp").join(format!("f{idx:03}")))),
                EngramHost::watcher_arrival_now(),
                now,
            );
            assert!(
                pending.scratch_total_bytes <= 512 * 1024,
                "cached scratch_total_bytes exceeded 512 KiB: {}",
                pending.scratch_total_bytes
            );
        }
    }

    let batch = pending.take();
    let drained_bytes: usize = batch
        .iter()
        .map(|(path, _)| path.as_os_str().len() * 2 + std::mem::size_of::<WorkspaceDirtyFact>())
        .sum();
    assert!(
        drained_bytes <= 512 * 1024,
        "actual drained scratch delivery bytes must stay within 512 KiB, got {drained_bytes}"
    );
    assert!(
        batch.iter().any(|(_, fact)| fact.scratch_collapsed),
        "long-root delivery bytes should trigger scratch collapse within budget"
    );
}

#[test]
fn watcher_pending_scratch_target_named_alias_and_same_root_overflow_fence_open_check() {
    // 1. A symlink/junction under `.tmp/` named after a hard-ignored build dir
    // (`.tmp/target -> src`) must NOT be dropped by hard-ignore before active
    // scratch alias inspection: writing `.tmp/target/lib.rs` must fence the
    // open Engram check without publishing to UI SSE.
    let (turn_target, worktree_target) = ordinary_carried_turn("scratch-target-alias");
    let src_dir = worktree_target.join("src");
    fs::create_dir_all(&src_dir).unwrap();
    fs::write(src_dir.join("lib.rs"), "pub fn before() {}\n").unwrap();
    run_git_test_command_output(&worktree_target, &["add", "--", "src/lib.rs"]);
    let scratch_target = worktree_target.join(".tmp");
    fs::create_dir_all(&scratch_target).unwrap();
    let target_alias = scratch_target.join("target");
    #[cfg(windows)]
    {
        let output = Command::new("cmd")
            .args(["/d", "/c", "mklink", "/J"])
            .arg(&target_alias)
            .arg(&src_dir)
            .output()
            .expect("create .tmp/target junction");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    #[cfg(unix)]
    std::os::unix::fs::symlink(&src_dir, &target_alias).unwrap();

    ordinary_launch_gate(&turn_target, &worktree_target, false);
    let scopes = collect_workspace_file_watch_scopes(&turn_target.state);
    let event = NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Data(
        notify::event::DataChange::Any,
    )))
    .add_path(target_alias.join("lib.rs"));
    let observation = WorkspaceWatchObservation::capture(&event);
    let published = turn_target.state.process_workspace_watch_event(
        &event,
        &observation,
        EngramHost::watcher_arrival_now(),
        &scopes,
    );
    assert!(
        published.is_empty(),
        "aliased .tmp/target/lib.rs must never publish to UI SSE"
    );
    assert!(
        turn_target.record(|r| r.engram.carried_checks[0].fence.is_some()),
        ".tmp/target/lib.rs through a junction to tracked src must fence the open Engram check"
    );

    // 2. Same-root `.tmp/` overflow (>512 siblings) when `.tmp/alias -> src`
    // is written in the same burst must fail closed and fence the open check
    // while still suppressing UI publication and emitting `scratch_overflow`.
    let (turn_overflow, worktree_overflow) = ordinary_carried_turn("scratch-overflow-alias");
    let src_overflow = worktree_overflow.join("src");
    fs::create_dir_all(&src_overflow).unwrap();
    fs::write(src_overflow.join("lib.rs"), "pub fn before() {}\n").unwrap();
    run_git_test_command_output(&worktree_overflow, &["add", "--", "src/lib.rs"]);
    let scratch_overflow = worktree_overflow.join(".tmp");
    fs::create_dir_all(&scratch_overflow).unwrap();
    let alias_overflow = scratch_overflow.join("alias");
    #[cfg(windows)]
    {
        let output = Command::new("cmd")
            .args(["/d", "/c", "mklink", "/J"])
            .arg(&alias_overflow)
            .arg(&src_overflow)
            .output()
            .expect("create .tmp/alias junction");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    #[cfg(unix)]
    std::os::unix::fs::symlink(&src_overflow, &alias_overflow).unwrap();

    ordinary_launch_gate(&turn_overflow, &worktree_overflow, false);
    let scopes_overflow = collect_workspace_file_watch_scopes(&turn_overflow.state);
    let (live_roots, has_active_checks) = {
        let inner = turn_overflow.state.inner.lock().unwrap();
        (
            Arc::clone(&inner.workspace_watch_live_roots),
            Arc::clone(&inner.workspace_watch_has_active_checks),
        )
    };
    let _ = take_workspace_watch_diagnostics();
    let mut pending = WorkspacePendingChanges::default();
    pending.watch_roots = scopes_overflow
        .iter()
        .map(|scope| scope.root_path.clone())
        .collect();
    pending.live_watch_roots = Some(live_roots);
    pending.has_active_engram_checks = Some(has_active_checks);
    let pending = Mutex::new(pending);
    let now = std::time::Instant::now();
    // (a) aliased write arrives BEFORE 600 plain siblings collapse `.tmp`
    let _ = ingest_workspace_notify_event(
        &pending,
        Ok(NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Data(
            notify::event::DataChange::Any,
        )))
        .add_path(alias_overflow.join("lib.rs"))),
        EngramHost::watcher_arrival_now(),
        now,
    );
    for ordinal in 0..600 {
        let _ = ingest_workspace_notify_event(
            &pending,
            Ok(NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Data(
                notify::event::DataChange::Any,
            )))
            .add_path(
                scratch_overflow
                    .join(format!("plain-{ordinal:03}"))
                    .join("churn.txt"),
            )),
            EngramHost::watcher_arrival_now(),
            now,
        );
    }
    let batch = pending.lock().unwrap().take_at(now);
    assert!(
        batch.iter().any(|(path, fact)| fact.scratch_collapsed
            && *path == normalize_user_facing_path(&scratch_overflow)),
        "600 siblings must collapse onto plain <worktree>/.tmp"
    );
    let published_overflow = turn_overflow.state.process_workspace_dirty_batch(batch);
    assert!(published_overflow.is_empty());
    assert!(
        turn_overflow.record(|r| r.engram.carried_checks[0].fence.is_some()),
        "same-root .tmp overflow containing an aliased write before collapse must fence the open check"
    );
    let diagnostics = take_workspace_watch_diagnostics();
    assert!(
        diagnostics
            .iter()
            .any(|line| line.contains("scratch_overflow") && line.contains("detail_lost=true")),
        "expected scratch_overflow diagnostic, got {diagnostics:?}"
    );

    // (b) nested aliased write arrives AFTER `.tmp` has already collapsed onto
    // itself (spillover inspects the exact delivered path — no BFS cap can truncate it).
    let (turn_after, worktree_after) = ordinary_carried_turn("scratch-overflow-after");
    let src_after = worktree_after.join("src");
    fs::create_dir_all(&src_after).unwrap();
    fs::write(src_after.join("lib.rs"), "pub fn before() {}\n").unwrap();
    run_git_test_command_output(&worktree_after, &["add", "--", "src/lib.rs"]);
    let scratch_after = worktree_after.join(".tmp");
    let nested_holder = scratch_after.join("nested-holder");
    fs::create_dir_all(&nested_holder).unwrap();
    let nested_alias = nested_holder.join("deep-link");
    #[cfg(windows)]
    {
        let output = Command::new("cmd")
            .args(["/d", "/c", "mklink", "/J"])
            .arg(&nested_alias)
            .arg(&src_after)
            .output()
            .expect("create nested .tmp/nested-holder/deep-link junction");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    #[cfg(unix)]
    std::os::unix::fs::symlink(&src_after, &nested_alias).unwrap();

    ordinary_launch_gate(&turn_after, &worktree_after, false);
    let scopes_after = collect_workspace_file_watch_scopes(&turn_after.state);
    let (live_after, active_after) = {
        let inner = turn_after.state.inner.lock().unwrap();
        (
            Arc::clone(&inner.workspace_watch_live_roots),
            Arc::clone(&inner.workspace_watch_has_active_checks),
        )
    };
    let mut pending_after = WorkspacePendingChanges::default();
    pending_after.watch_roots = scopes_after
        .iter()
        .map(|scope| scope.root_path.clone())
        .collect();
    pending_after.live_watch_roots = Some(live_after);
    pending_after.has_active_engram_checks = Some(active_after);
    let pending_after = Mutex::new(pending_after);
    for ordinal in 0..600 {
        let _ = ingest_workspace_notify_event(
            &pending_after,
            Ok(NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Data(
                notify::event::DataChange::Any,
            )))
            .add_path(
                scratch_after
                    .join(format!("plain-{ordinal:03}"))
                    .join("churn.txt"),
            )),
            EngramHost::watcher_arrival_now(),
            now,
        );
    }
    let _ = ingest_workspace_notify_event(
        &pending_after,
        Ok(NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Data(
            notify::event::DataChange::Any,
        )))
        .add_path(nested_alias.join("lib.rs"))),
        EngramHost::watcher_arrival_now(),
        now,
    );
    let batch_after = pending_after.lock().unwrap().take_at(now);
    let pub_after = turn_after.state.process_workspace_dirty_batch(batch_after);
    assert!(pub_after.is_empty());
    assert!(
        turn_after.record(|r| r.engram.carried_checks[0].fence.is_some()),
        "aliased write arriving after .tmp collapsed must still be rescued via spillover and fence"
    );
}

#[test]
fn watcher_batch_metadata_cache_bounds_shared_ancestor_walks_and_rate_limits_early_drains() {
    let (turn, worktree) = ordinary_carried_turn("watcher-batch-meta-cache");
    let deep_dir = worktree.join("a").join("b").join("c").join("d");
    fs::create_dir_all(&deep_dir).unwrap();
    let mut sibling_dirs = Vec::new();
    for idx in 0..100 {
        let dir = deep_dir.join(format!("dir-{idx:03}"));
        fs::create_dir_all(&dir).unwrap();
        sibling_dirs.push(dir);
    }
    let scratch_deep = worktree
        .join(".tmp")
        .join("wt-churn")
        .join("target")
        .join("debug")
        .join("deps");
    fs::create_dir_all(&scratch_deep).unwrap();
    let mut scratch_files = Vec::new();
    for idx in 0..100 {
        let file = scratch_deep.join(format!("obj-{idx:03}.tmp"));
        fs::write(&file, "x").unwrap();
        scratch_files.push(file);
    }

    let scopes = collect_workspace_file_watch_scopes(&turn.state);
    let (live_roots, has_active_checks) = {
        let inner = turn.state.inner.lock().unwrap();
        (
            Arc::clone(&inner.workspace_watch_live_roots),
            Arc::clone(&inner.workspace_watch_has_active_checks),
        )
    };
    let make_pending = || {
        let mut pending = WorkspacePendingChanges::default();
        pending.watch_roots = scopes.iter().map(|scope| scope.root_path.clone()).collect();
        pending.live_watch_roots = Some(Arc::clone(&live_roots));
        pending.has_active_engram_checks = Some(Arc::clone(&has_active_checks));
        pending
    };

    // 1. Idle `.tmp/` churn (no active Engram checks): dropped at ingress with
    // zero `symlink_metadata` calls.
    has_active_checks.store(false, std::sync::atomic::Ordering::Release);
    let mut idle_pending = make_pending();
    let t0 = std::time::Instant::now();
    for file in &scratch_files {
        idle_pending.ingest(
            Ok(NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Data(
                notify::event::DataChange::Any,
            )))
            .add_path(file.clone())),
            EngramHost::watcher_arrival_now(),
            t0,
        );
    }
    assert!(
        idle_pending.oldest.is_none(),
        "idle .tmp churn must be dropped at ingress before queueing"
    );
    TEST_WORKSPACE_WATCH_SYMLINK_METADATA_CALLS.with(|c| c.set(0));
    let idle_batch = idle_pending.take_at(t0);
    assert!(idle_batch.is_empty());
    let _ = turn.state.process_workspace_dirty_batch(idle_batch);
    assert_eq!(
        TEST_WORKSPACE_WATCH_SYMLINK_METADATA_CALLS.with(|c| c.get()),
        0,
        "idle .tmp churn must incur zero symlink_metadata syscalls"
    );

    // 2. High-frequency directory `Modify(Any)` burst on 100 deep sibling dirs:
    // shared ancestors are walked once per batch instead of 100 * depth times.
    let mut mod_batch = Vec::new();
    let arrival = EngramHost::watcher_arrival_now();
    for dir in &sibling_dirs {
        mod_batch.push((
            dir.clone(),
            WorkspaceDirtyFact {
                kind: WorkspaceFileChangeKind::Modified,
                covers_watched_root: false,
                scratch_alias_only: false,
                scratch_resolved_target: false,
                scratch_plain_verified: false,
                scratch_collapsed: false,
                namespace_event: false,
                scratch_preserve_leaf_last: None,
                scratch_modify_any_last: None,
                scratch_data_write_last: None,
                scratch_from_access_error: false,
                scratch_ancestor_retargeted: false,
                scratch_leaf_modify_any_retargeted: false,
                scratch_unresolved_retarget_seq: 0,
                scratch_ingress_root_components: 0,
                scratch_failed_component_depth: 0,
                scratch_missing_overflow_ancestor: false,
                first: arrival,
                last: arrival,
                raw_kind: Some(NotifyEventKind::Modify(ModifyKind::Any)),
                observation: None,
            },
        ));
    }
    TEST_WORKSPACE_WATCH_SYMLINK_METADATA_CALLS.with(|c| c.set(0));
    let mod_pub = turn.state.process_workspace_dirty_batch(mod_batch);
    let mod_calls = TEST_WORKSPACE_WATCH_SYMLINK_METADATA_CALLS.with(|c| c.get());
    assert!(
        mod_pub.is_empty(),
        "plain directory Modify(Any) hints must be filtered out"
    );
    let depth = sibling_dirs[0].ancestors().count();
    assert!(
        mod_calls <= 100 + depth,
        "per-batch ancestor memo must bound Modify(Any) symlink_metadata calls to <= unique dirs + shared ancestors once (<= {}), got {mod_calls}",
        100 + depth
    );

    // 3. Active-check `.tmp/` burst across 100 deep files: shared scratch
    // ancestors are inspected once per batch instead of 100 * 5 times.
    ordinary_launch_gate(&turn, &worktree, false);
    has_active_checks.store(true, std::sync::atomic::Ordering::Release);
    let mut active_pending = make_pending();
    for file in &scratch_files {
        active_pending.ingest(
            Ok(NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Data(
                notify::event::DataChange::Any,
            )))
            .add_path(file.clone())),
            EngramHost::watcher_arrival_now(),
            t0,
        );
    }
    TEST_WORKSPACE_WATCH_SYMLINK_METADATA_CALLS.with(|c| c.set(0));
    let active_batch = active_pending.take_at(t0);
    let active_pub = turn.state.process_workspace_dirty_batch(active_batch);
    let scratch_calls = TEST_WORKSPACE_WATCH_SYMLINK_METADATA_CALLS.with(|c| c.get());
    assert!(active_pub.is_empty());
    assert!(
        scratch_calls <= 115,
        "per-batch scratch ancestor memo must bound symlink_metadata calls to <= 115 for 100 deep files, got {scratch_calls}"
    );

    // 4. Consecutive early scratch drains are rate-limited by the 250ms cooldown.
    let mut rate_pending = make_pending();
    for idx in 0..300 {
        rate_pending.ingest(
            Ok(NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Data(
                notify::event::DataChange::Any,
            )))
            .add_path(scratch_deep.join(format!("burst1-{idx:03}.tmp")))),
            EngramHost::watcher_arrival_now(),
            t0,
        );
    }
    assert!(
        rate_pending.due(t0),
        "first heavy scratch burst must trigger early drain immediately"
    );
    let _ = rate_pending.take_at(t0);

    let t_soon = t0 + Duration::from_millis(50);
    for idx in 0..300 {
        rate_pending.ingest(
            Ok(NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Data(
                notify::event::DataChange::Any,
            )))
            .add_path(scratch_deep.join(format!("burst2-{idx:03}.tmp")))),
            EngramHost::watcher_arrival_now(),
            t_soon,
        );
    }
    assert!(
        !rate_pending.due(t_soon),
        "consecutive early scratch drain within 250ms cooldown must be rate-limited"
    );
    let t_after_cooldown = t0 + Duration::from_millis(250);
    assert!(
        rate_pending.due(t_after_cooldown),
        "early scratch drain must resume once the 250ms cooldown expires"
    );

    // 5. Ordinary directory receiving `Any` + `Modify(Any)` merges `raw_kind`
    // to `None` while retaining `namespace_event = true`, so per-batch
    // metadata caching never caches that ancestor as a plain directory.
    let mut ns_pending = make_pending();
    let shared_ancestor = worktree.join("a").join("b");
    ns_pending.ingest(
        Ok(NotifyEvent::new(NotifyEventKind::Any).add_path(shared_ancestor.clone())),
        EngramHost::watcher_arrival_now(),
        t0,
    );
    ns_pending.ingest(
        Ok(NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Any))
            .add_path(shared_ancestor.clone())),
        EngramHost::watcher_arrival_now(),
        t0,
    );
    let ns_batch = ns_pending.take_at(t0);
    let ancestor_fact = ns_batch
        .iter()
        .find(|(path, _)| *path == normalize_user_facing_path(&shared_ancestor))
        .map(|(_, fact)| *fact)
        .expect("ancestor fact present");
    assert!(
        ancestor_fact.raw_kind.is_none(),
        "mixed Any + Modify(Any) clears raw_kind"
    );
    assert!(
        ancestor_fact.namespace_event,
        "ordinary directory must retain namespace_event across merge when raw_kind clears"
    );
    // Repeated `Modify(Any)` checks on two descendants of `shared_ancestor`
    // must re-stat `shared_ancestor` each time (bypassing plain_dir_cache).
    let mut ns_check_batch = ns_batch;
    for dir in &sibling_dirs[..2] {
        ns_check_batch.push((
            dir.clone(),
            WorkspaceDirtyFact {
                kind: WorkspaceFileChangeKind::Modified,
                covers_watched_root: false,
                scratch_alias_only: false,
                scratch_resolved_target: false,
                scratch_plain_verified: false,
                scratch_collapsed: false,
                namespace_event: false,
                scratch_preserve_leaf_last: None,
                scratch_modify_any_last: None,
                scratch_data_write_last: None,
                scratch_from_access_error: false,
                scratch_ancestor_retargeted: false,
                scratch_leaf_modify_any_retargeted: false,
                scratch_unresolved_retarget_seq: 0,
                scratch_ingress_root_components: 0,
                scratch_failed_component_depth: 0,
                scratch_missing_overflow_ancestor: false,
                first: arrival,
                last: arrival,
                raw_kind: Some(NotifyEventKind::Modify(ModifyKind::Any)),
                observation: None,
            },
        ));
    }
    let mut cache = WorkspaceBatchMetadataCache::from_batch(&ns_check_batch);
    TEST_WORKSPACE_WATCH_SYMLINK_METADATA_CALLS.with(|c| c.set(0));
    assert!(workspace_directory_metadata_hint_cached(
        &NotifyEventKind::Modify(ModifyKind::Any),
        &sibling_dirs[0],
        &mut cache,
    ));
    let after_first = TEST_WORKSPACE_WATCH_SYMLINK_METADATA_CALLS.with(|c| c.get());
    assert!(workspace_directory_metadata_hint_cached(
        &NotifyEventKind::Modify(ModifyKind::Any),
        &sibling_dirs[1],
        &mut cache,
    ));
    let second_delta = TEST_WORKSPACE_WATCH_SYMLINK_METADATA_CALLS.with(|c| c.get()) - after_first;
    assert_eq!(
        second_delta, 2,
        "second descendant must stat its own dir AND the namespace-touched ancestor (2 calls, not 1), got {second_delta}"
    );
}

#[test]
fn spillover_rescue_canonicalizes_before_retarget_attributes_cross_root_overflow_and_ignores_external_links()
 {
    fn create_dir_alias(link: &FsPath, target: &FsPath) {
        #[cfg(windows)]
        {
            let output = Command::new("cmd")
                .args(["/d", "/c", "mklink", "/J"])
                .arg(link)
                .arg(target)
                .output()
                .expect("create directory junction");
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        #[cfg(unix)]
        std::os::unix::fs::symlink(target, link).unwrap();
    }

    fn remove_dir_alias(link: &FsPath) {
        #[cfg(windows)]
        {
            fs::remove_dir(link).unwrap();
        }
        #[cfg(unix)]
        {
            fs::remove_file(link).unwrap();
        }
    }

    // (a) Pre-drain link retarget: post-collapse write through `.tmp/alias/lib.rs`
    // while `alias -> wt_a/src`, followed by retargeting `alias -> wt_b/src` before
    // drain, must fence `wt_a` and must NOT falsely fence `wt_b`.
    let (turn_a, wt_a) = ordinary_carried_turn("spillover-retarget-a");
    let (turn_b, wt_b) = ordinary_carried_turn("spillover-retarget-b");
    let src_a = wt_a.join("src");
    let src_b = wt_b.join("src");
    fs::create_dir_all(&src_a).unwrap();
    fs::create_dir_all(&src_b).unwrap();
    fs::write(src_a.join("lib.rs"), "pub fn a() {}\n").unwrap();
    fs::write(src_b.join("lib.rs"), "pub fn b() {}\n").unwrap();

    ordinary_launch_gate(&turn_a, &wt_a, false);
    ordinary_launch_gate(&turn_b, &wt_b, false);

    let scratch_a = wt_a.join(".tmp");
    fs::create_dir_all(&scratch_a).unwrap();
    let alias_a = scratch_a.join("retarget-alias");
    create_dir_alias(&alias_a, &src_a);

    let mut watch_roots: Vec<PathBuf> = collect_workspace_file_watch_scopes(&turn_a.state)
        .into_iter()
        .chain(collect_workspace_file_watch_scopes(&turn_b.state))
        .map(|scope| scope.root_path)
        .collect();
    watch_roots.sort();
    watch_roots.dedup();
    let (live_roots, has_active_checks) = {
        let inner = turn_a.state.inner.lock().unwrap();
        (
            Arc::clone(&inner.workspace_watch_live_roots),
            Arc::clone(&inner.workspace_watch_has_active_checks),
        )
    };
    let make_pending = || {
        let mut pending = WorkspacePendingChanges::default();
        pending.watch_roots = watch_roots.clone();
        pending.live_watch_roots = Some(Arc::clone(&live_roots));
        pending.has_active_engram_checks = Some(Arc::clone(&has_active_checks));
        Mutex::new(pending)
    };

    let pending = make_pending();
    let now = std::time::Instant::now();
    for ordinal in 0..600 {
        let _ = ingest_workspace_notify_event(
            &pending,
            Ok(NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Data(
                notify::event::DataChange::Any,
            )))
            .add_path(scratch_a.join(format!("plain-{ordinal:03}.tmp")))),
            EngramHost::watcher_arrival_now(),
            now,
        );
    }
    // Deliver post-collapse write while `retarget-alias` points to `wt_a/src`.
    let _ = ingest_workspace_notify_event(
        &pending,
        Ok(NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Data(
            notify::event::DataChange::Any,
        )))
        .add_path(alias_a.join("lib.rs"))),
        EngramHost::watcher_arrival_now(),
        now,
    );
    // Retarget `retarget-alias` from `wt_a/src` -> `wt_b/src` BEFORE drain.
    remove_dir_alias(&alias_a);
    create_dir_alias(&alias_a, &src_b);

    let batch = pending.lock().unwrap().take_at(now);
    let pub_a = turn_a.state.process_workspace_dirty_batch(batch.clone());
    let pub_b = turn_b.state.process_workspace_dirty_batch(batch);
    assert!(
        pub_a.is_empty() && pub_b.is_empty(),
        "scratch rescue must suppress UI SSE"
    );
    assert!(
        turn_a.record(|r| r.engram.carried_checks[0].fence.is_some()),
        "original target wt_a must be fenced even after link retarget before drain"
    );
    assert!(
        turn_b.record(|r| r.engram.carried_checks[0].fence.is_none()),
        "new retarget destination wt_b must NOT be falsely fenced for earlier write to wt_a"
    );

    // (b) Cross-root confirmed-alias overflow (`wt_a/.tmp/retarget-alias -> wt_b/src`):
    // exceeding 64 distinct aliased paths must overflow onto target root `wt_b`,
    // NOT only lexical root `wt_a`.
    for idx in 0..70 {
        fs::write(src_b.join(format!("cross-{idx:02}.rs")), "pub fn x() {}\n").unwrap();
    }
    // Clear wt_a's fence so we can verify wt_a is NOT falsely fenced by wt_b overflow.
    {
        let mut inner = turn_a.state.inner.lock().unwrap();
        let idx = inner.find_session_index(&turn_a.session_id).unwrap();
        inner.sessions[idx].engram.carried_checks[0].fence = None;
    }
    let pending_cross = make_pending();
    for ordinal in 0..600 {
        let _ = ingest_workspace_notify_event(
            &pending_cross,
            Ok(NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Data(
                notify::event::DataChange::Any,
            )))
            .add_path(scratch_a.join(format!("cross-plain-{ordinal:03}.tmp")))),
            EngramHost::watcher_arrival_now(),
            now,
        );
    }
    for idx in 0..70 {
        let _ = ingest_workspace_notify_event(
            &pending_cross,
            Ok(NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Data(
                notify::event::DataChange::Any,
            )))
            .add_path(alias_a.join(format!("cross-{idx:02}.rs")))),
            EngramHost::watcher_arrival_now(),
            now,
        );
    }
    let cross_batch = pending_cross.lock().unwrap().take_at(now);
    assert!(
        cross_batch.iter().any(|(path, fact)| *path == wt_b
            && fact.covers_watched_root
            && fact.scratch_alias_only),
        "cross-root confirmed-alias overflow must emit root-covering fact on resolved target root wt_b"
    );
    assert!(
        !cross_batch
            .iter()
            .any(|(path, fact)| *path == wt_a && fact.covers_watched_root),
        "cross-root confirmed-alias overflow must not attribute overflow to lexical source root wt_a"
    );
    let cross_pub_a = turn_a
        .state
        .process_workspace_dirty_batch(cross_batch.clone());
    let cross_pub_b = turn_b.state.process_workspace_dirty_batch(cross_batch);
    assert!(cross_pub_a.is_empty() && cross_pub_b.is_empty());
    assert!(
        turn_b.record(|r| r.engram.carried_checks[0].fence.is_some()),
        "wt_b must be fenced by cross-root overflow"
    );
    assert!(
        turn_a.record(|r| r.engram.carried_checks[0].fence.is_none()),
        "wt_a must remain unfenced when cross-root alias only touches wt_b"
    );

    // (c) External-target junction (`.tmp/ext -> /outside` outside all watched roots):
    // >64 spilled writes must never overflow or fence `wt_a`.
    let outside_root = TestTempRoot::create("spillover-outside-target");
    let ext_alias = scratch_a.join("ext-outside");
    create_dir_alias(&ext_alias, outside_root.path());
    for idx in 0..80 {
        fs::write(outside_root.path().join(format!("ext-{idx:02}.txt")), "x").unwrap();
    }
    let pending_ext = make_pending();
    for ordinal in 0..600 {
        let _ = ingest_workspace_notify_event(
            &pending_ext,
            Ok(NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Data(
                notify::event::DataChange::Any,
            )))
            .add_path(scratch_a.join(format!("ext-plain-{ordinal:03}.tmp")))),
            EngramHost::watcher_arrival_now(),
            now,
        );
    }
    for idx in 0..80 {
        let _ = ingest_workspace_notify_event(
            &pending_ext,
            Ok(NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Data(
                notify::event::DataChange::Any,
            )))
            .add_path(ext_alias.join(format!("ext-{idx:02}.txt")))),
            EngramHost::watcher_arrival_now(),
            now,
        );
    }
    let ext_batch = pending_ext.lock().unwrap().take_at(now);
    assert!(
        !ext_batch
            .iter()
            .any(|(_, fact)| fact.covers_watched_root || fact.scratch_resolved_target),
        "external-target junction outside all watched roots must never retain aliases or overflow"
    );
    let ext_pub = turn_a.state.process_workspace_dirty_batch(ext_batch);
    assert!(ext_pub.is_empty());
    assert!(
        turn_a.record(|r| r.engram.carried_checks[0].fence.is_none()),
        "external-target junction churn must never falsely fence wt_a"
    );

    // (d) Pre-collapse write while `alias -> wt_a/src`, followed by retarget
    // `alias -> wt_b/src` (setting `namespace_event` on `alias`), followed by
    // parent `.tmp` overflow evicting `alias`: rescue must NOT canonicalize the
    // evicted namespace-guarded branch onto `wt_b`, and must emit
    // `scratch_overflow ... detail_lost=true`.
    let (turn_ev_a, wt_ev_a) = ordinary_carried_turn("spillover-evict-retarget-a");
    let (turn_ev_b, wt_ev_b) = ordinary_carried_turn("spillover-evict-retarget-b");
    let ev_src_a = wt_ev_a.join("src");
    let ev_src_b = wt_ev_b.join("src");
    fs::create_dir_all(&ev_src_a).unwrap();
    fs::create_dir_all(&ev_src_b).unwrap();
    fs::write(ev_src_a.join("lib.rs"), "pub fn eva() {}\n").unwrap();
    fs::write(ev_src_b.join("lib.rs"), "pub fn evb() {}\n").unwrap();
    ordinary_launch_gate(&turn_ev_a, &wt_ev_a, false);
    ordinary_launch_gate(&turn_ev_b, &wt_ev_b, false);

    let ev_scratch = wt_ev_a.join(".tmp");
    fs::create_dir_all(&ev_scratch).unwrap();
    let ev_alias = ev_scratch.join("pre-collapse-alias");
    create_dir_alias(&ev_alias, &ev_src_a);

    let mut ev_roots: Vec<PathBuf> = collect_workspace_file_watch_scopes(&turn_ev_a.state)
        .into_iter()
        .chain(collect_workspace_file_watch_scopes(&turn_ev_b.state))
        .map(|scope| scope.root_path)
        .collect();
    ev_roots.sort();
    ev_roots.dedup();
    let (ev_live, ev_active) = {
        let inner = turn_ev_a.state.inner.lock().unwrap();
        (
            Arc::clone(&inner.workspace_watch_live_roots),
            Arc::clone(&inner.workspace_watch_has_active_checks),
        )
    };
    let mut ev_pending = WorkspacePendingChanges::default();
    ev_pending.watch_roots = ev_roots;
    ev_pending.live_watch_roots = Some(ev_live);
    ev_pending.has_active_engram_checks = Some(ev_active);
    let ev_pending = Mutex::new(ev_pending);

    // 1. Pre-collapse write under `ev_alias` while it points to `wt_ev_a/src`.
    let _ = ingest_workspace_notify_event(
        &ev_pending,
        Ok(NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Data(
            notify::event::DataChange::Any,
        )))
        .add_path(ev_alias.join("lib.rs"))),
        EngramHost::watcher_arrival_now(),
        now,
    );
    // 2. Retarget `ev_alias` from `wt_ev_a/src` -> `wt_ev_b/src` and deliver
    //    the rename event BEFORE `.tmp` collapses.
    remove_dir_alias(&ev_alias);
    create_dir_alias(&ev_alias, &ev_src_b);
    let _ = ingest_workspace_notify_event(
        &ev_pending,
        Ok(NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Name(
            notify::event::RenameMode::Both,
        )))
        .add_path(ev_alias.clone())),
        EngramHost::watcher_arrival_now(),
        now,
    );
    // 3. Overflow parent `.tmp`, evicting the namespace-guarded `ev_alias` branch.
    for ordinal in 0..600 {
        let _ = ingest_workspace_notify_event(
            &ev_pending,
            Ok(NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Data(
                notify::event::DataChange::Any,
            )))
            .add_path(ev_scratch.join(format!("evict-{ordinal:03}.tmp")))),
            EngramHost::watcher_arrival_now(),
            now,
        );
    }
    // 4. Also deliver a post-collapse link-node Create/Rename on a brand-new
    //    junction pointing to `wt_ev_b/src` (with no descendant write): must
    //    keep link-node namespace activity lexical and never fence `wt_ev_b`.
    let post_link = ev_scratch.join("post-collapse-new-link");
    create_dir_alias(&post_link, &ev_src_b);
    let _ = ingest_workspace_notify_event(
        &ev_pending,
        Ok(
            NotifyEvent::new(NotifyEventKind::Create(notify::event::CreateKind::Folder))
                .add_path(post_link.clone()),
        ),
        EngramHost::watcher_arrival_now(),
        now,
    );
    let _ = ingest_workspace_notify_event(
        &ev_pending,
        Ok(NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Name(
            notify::event::RenameMode::Both,
        )))
        .add_path(post_link)),
        EngramHost::watcher_arrival_now(),
        now,
    );

    let _ = take_workspace_watch_diagnostics();
    let ev_batch = ev_pending.lock().unwrap().take_at(now);
    let ev_pub_a = turn_ev_a
        .state
        .process_workspace_dirty_batch(ev_batch.clone());
    let ev_diags = take_workspace_watch_diagnostics();
    let ev_pub_b = turn_ev_b.state.process_workspace_dirty_batch(ev_batch);
    assert!(ev_pub_a.is_empty() && ev_pub_b.is_empty());
    assert!(
        turn_ev_a.record(|r| r.engram.carried_checks[0].fence.is_some()),
        "pre-collapse write through A must be captured at delivery time and fence wt_ev_a even after retarget to B and parent collapse"
    );
    assert!(
        turn_ev_b.record(|r| r.engram.carried_checks[0].fence.is_none()),
        "retargeted alias and post-collapse link-node Create/Rename must NOT falsely fence new target wt_ev_b"
    );
    assert!(
        ev_diags
            .iter()
            .any(|line| line.contains("scratch_overflow") && line.contains("detail_lost=true")),
        "parent collapse with 600 plain siblings must emit scratch_overflow detail_lost=true diagnostic, got {ev_diags:?}"
    );

    // (e) Two-stage collapse: >512 data writes under `.tmp/alias -> src` followed
    // by 600 plain siblings overflowing `.tmp` must preserve source fencing.
    let (turn_2s, wt_2s) = ordinary_carried_turn("spillover-two-stage-collapse");
    let src_2s = wt_2s.join("src");
    fs::create_dir_all(&src_2s).unwrap();
    fs::write(src_2s.join("lib.rs"), "pub fn two_stage() {}\n").unwrap();
    let scratch_2s = wt_2s.join(".tmp");
    fs::create_dir_all(&scratch_2s).unwrap();
    let alias_2s = scratch_2s.join("alias");
    create_dir_alias(&alias_2s, &src_2s);
    ordinary_launch_gate(&turn_2s, &wt_2s, false);
    let scopes_2s = collect_workspace_file_watch_scopes(&turn_2s.state);
    let (live_2s, active_2s) = {
        let inner = turn_2s.state.inner.lock().unwrap();
        (
            Arc::clone(&inner.workspace_watch_live_roots),
            Arc::clone(&inner.workspace_watch_has_active_checks),
        )
    };
    let mut pending_2s = WorkspacePendingChanges::default();
    pending_2s.watch_roots = scopes_2s.iter().map(|s| s.root_path.clone()).collect();
    pending_2s.live_watch_roots = Some(live_2s);
    pending_2s.has_active_engram_checks = Some(active_2s);
    let pending_2s = Mutex::new(pending_2s);
    for idx in 0..520 {
        let _ = ingest_workspace_notify_event(
            &pending_2s,
            Ok(NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Data(
                notify::event::DataChange::Any,
            )))
            .add_path(alias_2s.join(format!("f-{idx:03}.rs")))),
            EngramHost::watcher_arrival_now(),
            now,
        );
    }
    for ordinal in 0..600 {
        let _ = ingest_workspace_notify_event(
            &pending_2s,
            Ok(NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Data(
                notify::event::DataChange::Any,
            )))
            .add_path(scratch_2s.join(format!("plain-{ordinal:03}.tmp")))),
            EngramHost::watcher_arrival_now(),
            now,
        );
    }
    let batch_2s = pending_2s.lock().unwrap().take_at(now);
    let pub_2s = turn_2s.state.process_workspace_dirty_batch(batch_2s);
    assert!(pub_2s.is_empty());
    assert!(
        turn_2s.record(|r| r.engram.carried_checks[0].fence.is_some()),
        "two-stage collapse (>512 writes under alias + >512 plain siblings) must still fence source"
    );

    // (f) Windows in-place reparse retarget (`Modify(Any)` on junction) after a
    // pre-collapse write through A, with and without parent collapse: A must be
    // fenced and B must NOT be falsely fenced.
    let (turn_ip_a, wt_ip_a) = ordinary_carried_turn("spillover-inplace-retarget-a");
    let (turn_ip_b, wt_ip_b) = ordinary_carried_turn("spillover-inplace-retarget-b");
    let ip_src_a = wt_ip_a.join("src");
    let ip_src_b = wt_ip_b.join("src");
    fs::create_dir_all(&ip_src_a).unwrap();
    fs::create_dir_all(&ip_src_b).unwrap();
    fs::write(ip_src_a.join("lib.rs"), "pub fn ipa() {}\n").unwrap();
    fs::write(ip_src_b.join("lib.rs"), "pub fn ipb() {}\n").unwrap();
    ordinary_launch_gate(&turn_ip_a, &wt_ip_a, false);
    ordinary_launch_gate(&turn_ip_b, &wt_ip_b, false);
    let ip_scratch = wt_ip_a.join(".tmp");
    fs::create_dir_all(&ip_scratch).unwrap();
    let ip_alias = ip_scratch.join("inplace-alias");
    create_dir_alias(&ip_alias, &ip_src_a);
    let mut ip_roots: Vec<PathBuf> = collect_workspace_file_watch_scopes(&turn_ip_a.state)
        .into_iter()
        .chain(collect_workspace_file_watch_scopes(&turn_ip_b.state))
        .map(|s| s.root_path)
        .collect();
    ip_roots.sort();
    ip_roots.dedup();
    let (ip_live, ip_active) = {
        let inner = turn_ip_a.state.inner.lock().unwrap();
        (
            Arc::clone(&inner.workspace_watch_live_roots),
            Arc::clone(&inner.workspace_watch_has_active_checks),
        )
    };
    let mut ip_pending = WorkspacePendingChanges::default();
    ip_pending.watch_roots = ip_roots;
    ip_pending.live_watch_roots = Some(ip_live);
    ip_pending.has_active_engram_checks = Some(ip_active);
    let ip_pending = Mutex::new(ip_pending);
    let _ = ingest_workspace_notify_event(
        &ip_pending,
        Ok(NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Data(
            notify::event::DataChange::Any,
        )))
        .add_path(ip_alias.join("lib.rs"))),
        EngramHost::watcher_arrival_now(),
        now,
    );
    remove_dir_alias(&ip_alias);
    create_dir_alias(&ip_alias, &ip_src_b);
    let _ = ingest_workspace_notify_event(
        &ip_pending,
        Ok(NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Any)).add_path(ip_alias)),
        EngramHost::watcher_arrival_now(),
        now,
    );
    for ordinal in 0..600 {
        let _ = ingest_workspace_notify_event(
            &ip_pending,
            Ok(NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Data(
                notify::event::DataChange::Any,
            )))
            .add_path(ip_scratch.join(format!("ip-plain-{ordinal:03}.tmp")))),
            EngramHost::watcher_arrival_now(),
            now,
        );
    }
    let ip_batch = ip_pending.lock().unwrap().take_at(now);
    let ip_pub_a = turn_ip_a
        .state
        .process_workspace_dirty_batch(ip_batch.clone());
    let ip_pub_b = turn_ip_b.state.process_workspace_dirty_batch(ip_batch);
    assert!(ip_pub_a.is_empty() && ip_pub_b.is_empty());
    assert!(
        turn_ip_a.record(|r| r.engram.carried_checks[0].fence.is_some()),
        "in-place Modify(Any) retarget after write through A must still fence A"
    );
    assert!(
        turn_ip_b.record(|r| r.engram.carried_checks[0].fence.is_none()),
        "in-place Modify(Any) retarget after write through A must NOT falsely fence B"
    );

    // (g) Ordinary create-dir -> create-link -> write-through-link -> parent
    // overflow must preserve the aliased write and fence the open check.
    let (turn_cr, wt_cr) = ordinary_carried_turn("spillover-create-then-write");
    let src_cr = wt_cr.join("src");
    fs::create_dir_all(&src_cr).unwrap();
    fs::write(src_cr.join("lib.rs"), "pub fn cr() {}\n").unwrap();
    let scratch_cr = wt_cr.join(".tmp");
    let fixture_cr = scratch_cr.join("fixture-1");
    fs::create_dir_all(&fixture_cr).unwrap();
    let link_cr = fixture_cr.join("link");
    create_dir_alias(&link_cr, &src_cr);
    ordinary_launch_gate(&turn_cr, &wt_cr, false);
    let scopes_cr = collect_workspace_file_watch_scopes(&turn_cr.state);
    let (live_cr, active_cr) = {
        let inner = turn_cr.state.inner.lock().unwrap();
        (
            Arc::clone(&inner.workspace_watch_live_roots),
            Arc::clone(&inner.workspace_watch_has_active_checks),
        )
    };
    let mut pending_cr = WorkspacePendingChanges::default();
    pending_cr.watch_roots = scopes_cr.iter().map(|s| s.root_path.clone()).collect();
    pending_cr.live_watch_roots = Some(live_cr);
    pending_cr.has_active_engram_checks = Some(active_cr);
    let pending_cr = Mutex::new(pending_cr);
    let _ = ingest_workspace_notify_event(
        &pending_cr,
        Ok(
            NotifyEvent::new(NotifyEventKind::Create(notify::event::CreateKind::Folder))
                .add_path(fixture_cr),
        ),
        EngramHost::watcher_arrival_now(),
        now,
    );
    let _ = ingest_workspace_notify_event(
        &pending_cr,
        Ok(
            NotifyEvent::new(NotifyEventKind::Create(notify::event::CreateKind::Folder))
                .add_path(link_cr.clone()),
        ),
        EngramHost::watcher_arrival_now(),
        now,
    );
    let _ = ingest_workspace_notify_event(
        &pending_cr,
        Ok(NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Data(
            notify::event::DataChange::Any,
        )))
        .add_path(link_cr.join("lib.rs"))),
        EngramHost::watcher_arrival_now(),
        now,
    );
    for ordinal in 0..600 {
        let _ = ingest_workspace_notify_event(
            &pending_cr,
            Ok(NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Data(
                notify::event::DataChange::Any,
            )))
            .add_path(scratch_cr.join(format!("cr-plain-{ordinal:03}.tmp")))),
            EngramHost::watcher_arrival_now(),
            now,
        );
    }
    let batch_cr = pending_cr.lock().unwrap().take_at(now);
    let pub_cr = turn_cr.state.process_workspace_dirty_batch(batch_cr);
    assert!(pub_cr.is_empty());
    assert!(
        turn_cr.record(|r| r.engram.carried_checks[0].fence.is_some()),
        "create-dir -> create-link -> write-through-link -> parent overflow must fence open check"
    );

    // (h) Direct file symlink receiving mixed Modify(Data) + Modify(Metadata)
    // followed by parent overflow must retain the data-write fence.
    let (turn_fl, wt_fl) = ordinary_carried_turn("spillover-file-symlink-mixed");
    let src_fl = wt_fl.join("src");
    fs::create_dir_all(&src_fl).unwrap();
    let target_file_fl = src_fl.join("lib.rs");
    fs::write(&target_file_fl, "pub fn fl() {}\n").unwrap();
    let scratch_fl = wt_fl.join(".tmp");
    fs::create_dir_all(&scratch_fl).unwrap();
    let file_link_fl = scratch_fl.join("lib-link.rs");
    #[cfg(unix)]
    let file_link_created = std::os::unix::fs::symlink(&target_file_fl, &file_link_fl).is_ok();
    #[cfg(windows)]
    let file_link_created =
        std::os::windows::fs::symlink_file(&target_file_fl, &file_link_fl).is_ok();
    if file_link_created {
        ordinary_launch_gate(&turn_fl, &wt_fl, false);
        let scopes_fl = collect_workspace_file_watch_scopes(&turn_fl.state);
        let (live_fl, active_fl) = {
            let inner = turn_fl.state.inner.lock().unwrap();
            (
                Arc::clone(&inner.workspace_watch_live_roots),
                Arc::clone(&inner.workspace_watch_has_active_checks),
            )
        };
        let mut pending_fl = WorkspacePendingChanges::default();
        pending_fl.watch_roots = scopes_fl.iter().map(|s| s.root_path.clone()).collect();
        pending_fl.live_watch_roots = Some(live_fl);
        pending_fl.has_active_engram_checks = Some(active_fl);
        let pending_fl = Mutex::new(pending_fl);
        let _ = ingest_workspace_notify_event(
            &pending_fl,
            Ok(NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Data(
                notify::event::DataChange::Any,
            )))
            .add_path(file_link_fl.clone())),
            EngramHost::watcher_arrival_now(),
            now,
        );
        let _ = ingest_workspace_notify_event(
            &pending_fl,
            Ok(
                NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Metadata(
                    notify::event::MetadataKind::Permissions,
                )))
                .add_path(file_link_fl),
            ),
            EngramHost::watcher_arrival_now(),
            now,
        );
        for ordinal in 0..600 {
            let _ = ingest_workspace_notify_event(
                &pending_fl,
                Ok(NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Data(
                    notify::event::DataChange::Any,
                )))
                .add_path(scratch_fl.join(format!("fl-plain-{ordinal:03}.tmp")))),
                EngramHost::watcher_arrival_now(),
                now,
            );
        }
        let batch_fl = pending_fl.lock().unwrap().take_at(now);
        let pub_fl = turn_fl.state.process_workspace_dirty_batch(batch_fl);
        assert!(pub_fl.is_empty());
        assert!(
            turn_fl.record(|r| r.engram.carried_checks[0].fence.is_some()),
            "direct file symlink receiving Modify(Data) + Modify(Metadata) + parent collapse must fence"
        );
    }

    // (i) Cross-root nested symlink namespace event: `.tmp/outer -> wt_a/src`,
    // creating `wt_a/src/child -> wt_b/src` and `wt_a/src/ext_child -> /outside`
    // via `Create` at `.tmp/outer/child` / `.tmp/outer/ext_child` must resolve
    // the parent (`wt_a/src`) and preserve the leaf name so `wt_a` is fenced
    // (NOT routed to `wt_b` and NOT dropped when the leaf points outside).
    let (turn_ns_a, wt_ns_a) = ordinary_carried_turn("spillover-nested-ns-a");
    let (turn_ns_b, wt_ns_b) = ordinary_carried_turn("spillover-nested-ns-b");
    let ns_src_a = wt_ns_a.join("src");
    let ns_src_b = wt_ns_b.join("src");
    fs::create_dir_all(&ns_src_a).unwrap();
    fs::create_dir_all(&ns_src_b).unwrap();
    fs::write(ns_src_a.join("lib.rs"), "pub fn nsa() {}\n").unwrap();
    fs::write(ns_src_b.join("lib.rs"), "pub fn nsb() {}\n").unwrap();
    let ns_outside = TestTempRoot::create("spillover-nested-ns-outside");
    let ns_scratch = wt_ns_a.join(".tmp");
    fs::create_dir_all(&ns_scratch).unwrap();
    let ns_outer = ns_scratch.join("outer");
    create_dir_alias(&ns_outer, &ns_src_a);
    let ns_child_to_b = ns_src_a.join("child_to_b");
    create_dir_alias(&ns_child_to_b, &ns_src_b);
    let ns_child_outside = ns_src_a.join("child_outside");
    create_dir_alias(&ns_child_outside, ns_outside.path());
    ordinary_launch_gate(&turn_ns_a, &wt_ns_a, false);
    ordinary_launch_gate(&turn_ns_b, &wt_ns_b, false);
    let mut ns_roots: Vec<PathBuf> = collect_workspace_file_watch_scopes(&turn_ns_a.state)
        .into_iter()
        .chain(collect_workspace_file_watch_scopes(&turn_ns_b.state))
        .map(|s| s.root_path)
        .collect();
    ns_roots.sort();
    ns_roots.dedup();
    let (ns_live, ns_active) = {
        let inner = turn_ns_a.state.inner.lock().unwrap();
        (
            Arc::clone(&inner.workspace_watch_live_roots),
            Arc::clone(&inner.workspace_watch_has_active_checks),
        )
    };
    let make_ns_pending = || {
        let mut p = WorkspacePendingChanges::default();
        p.watch_roots = ns_roots.clone();
        p.live_watch_roots = Some(Arc::clone(&ns_live));
        p.has_active_engram_checks = Some(Arc::clone(&ns_active));
        Mutex::new(p)
    };
    // Case 1: leaf points to wt_b/src -> Create at `.tmp/outer/child_to_b` must
    // fence wt_a (directory entry mutated) and NOT falsely fence wt_b.
    let pending_ns_1 = make_ns_pending();
    let _ = ingest_workspace_notify_event(
        &pending_ns_1,
        Ok(
            NotifyEvent::new(NotifyEventKind::Create(notify::event::CreateKind::Folder))
                .add_path(ns_outer.join("child_to_b")),
        ),
        EngramHost::watcher_arrival_now(),
        now,
    );
    let batch_ns_1 = pending_ns_1.lock().unwrap().take_at(now);
    let pub_ns_1a = turn_ns_a
        .state
        .process_workspace_dirty_batch(batch_ns_1.clone());
    let pub_ns_1b = turn_ns_b.state.process_workspace_dirty_batch(batch_ns_1);
    assert!(pub_ns_1a.is_empty() && pub_ns_1b.is_empty());
    assert!(
        turn_ns_a.record(|r| r.engram.carried_checks[0].fence.is_some()),
        "Create at .tmp/outer/child_to_b must fence wt_a (parent directory entry mutated)"
    );
    assert!(
        turn_ns_b.record(|r| r.engram.carried_checks[0].fence.is_none()),
        "Create at .tmp/outer/child_to_b must NOT follow the leaf link to falsely fence wt_b"
    );
    // Case 2: leaf points outside all watched roots -> Create at
    // `.tmp/outer/child_outside` must still fence wt_a (not be dropped!).
    {
        let mut inner = turn_ns_a.state.inner.lock().unwrap();
        let idx = inner.find_session_index(&turn_ns_a.session_id).unwrap();
        inner.sessions[idx].engram.carried_checks[0].fence = None;
    }
    let pending_ns_2 = make_ns_pending();
    let _ = ingest_workspace_notify_event(
        &pending_ns_2,
        Ok(
            NotifyEvent::new(NotifyEventKind::Create(notify::event::CreateKind::Folder))
                .add_path(ns_outer.join("child_outside")),
        ),
        EngramHost::watcher_arrival_now(),
        now,
    );
    let batch_ns_2 = pending_ns_2.lock().unwrap().take_at(now);
    let pub_ns_2 = turn_ns_a.state.process_workspace_dirty_batch(batch_ns_2);
    assert!(pub_ns_2.is_empty());
    assert!(
        turn_ns_a.record(|r| r.engram.carried_checks[0].fence.is_some()),
        "Create at .tmp/outer/child_outside must preserve leaf under wt_a/src instead of dropping on outside target"
    );
    // Case 3: Windows in-place reparse `Modify(Any)` and `Modify(Metadata)` on
    // nested directory junction `.tmp/outer/child_to_b` must preserve `wt_a/src/child_to_b`
    // (fencing wt_a, NOT following the junction to falsely fence wt_b).
    for kind in [
        NotifyEventKind::Modify(ModifyKind::Any),
        NotifyEventKind::Modify(ModifyKind::Metadata(
            notify::event::MetadataKind::Permissions,
        )),
    ] {
        {
            let mut inner = turn_ns_a.state.inner.lock().unwrap();
            let idx = inner.find_session_index(&turn_ns_a.session_id).unwrap();
            inner.sessions[idx].engram.carried_checks[0].fence = None;
        }
        let pending_ns_3 = make_ns_pending();
        let _ = ingest_workspace_notify_event(
            &pending_ns_3,
            Ok(NotifyEvent::new(kind).add_path(ns_outer.join("child_to_b"))),
            EngramHost::watcher_arrival_now(),
            now,
        );
        let batch_ns_3 = pending_ns_3.lock().unwrap().take_at(now);
        let pub_ns_3a = turn_ns_a
            .state
            .process_workspace_dirty_batch(batch_ns_3.clone());
        let pub_ns_3b = turn_ns_b.state.process_workspace_dirty_batch(batch_ns_3);
        assert!(pub_ns_3a.is_empty() && pub_ns_3b.is_empty());
        assert!(
            turn_ns_a.record(|r| r.engram.carried_checks[0].fence.is_some()),
            "{kind:?} on nested directory junction .tmp/outer/child_to_b must fence wt_a"
        );
        assert!(
            turn_ns_b.record(|r| r.engram.carried_checks[0].fence.is_none()),
            "{kind:?} on nested directory junction .tmp/outer/child_to_b must NOT falsely fence wt_b"
        );
    }

    // (j) Indeterminate intermediate & leaf probes recovering before drain:
    // 1. Missing intermediate dir stays unverified for drain inspection.
    // 2. Non-NotFound `PermissionDenied` on an intermediate alias survives
    //    600-sibling `.tmp` collapse in `scratch_unresolved_paths` and fences
    //    when access recovers before drain.
    // 3. Non-NotFound `PermissionDenied` on a data-written leaf is preserved
    //    outside `scratch_roots` (never marked `scratch_plain_verified = true`).
    let (turn_rec, wt_rec) = ordinary_carried_turn("spillover-indeterminate-recover");
    let src_rec = wt_rec.join("src");
    fs::create_dir_all(&src_rec).unwrap();
    fs::write(src_rec.join("lib.rs"), "pub fn rec() {}\n").unwrap();
    let scratch_rec = wt_rec.join(".tmp");
    fs::create_dir_all(&scratch_rec).unwrap();
    let rec_alias = scratch_rec.join("transient-alias");
    ordinary_launch_gate(&turn_rec, &wt_rec, false);
    let scopes_rec = collect_workspace_file_watch_scopes(&turn_rec.state);
    let (live_rec, active_rec) = {
        let inner = turn_rec.state.inner.lock().unwrap();
        (
            Arc::clone(&inner.workspace_watch_live_roots),
            Arc::clone(&inner.workspace_watch_has_active_checks),
        )
    };
    let make_rec_pending = || {
        let mut p = WorkspacePendingChanges::default();
        p.watch_roots = scopes_rec.iter().map(|s| s.root_path.clone()).collect();
        p.live_watch_roots = Some(Arc::clone(&live_rec));
        p.has_active_engram_checks = Some(Arc::clone(&active_rec));
        Mutex::new(p)
    };
    let pending_rec = make_rec_pending();
    // 1. Deliver write while `transient-alias` is missing (`NotFound` on intermediate dir),
    //    then collapse `.tmp` with 600 plain siblings BEFORE restoring the alias:
    //    `scratch_unresolved_paths` must preserve the missing-intermediate path through
    //    collapse so drain resolves the restored alias and fences the check.
    let _ = ingest_workspace_notify_event(
        &pending_rec,
        Ok(NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Data(
            notify::event::DataChange::Any,
        )))
        .add_path(rec_alias.join("lib.rs"))),
        EngramHost::watcher_arrival_now(),
        now,
    );
    for ordinal in 0..600 {
        let _ = ingest_workspace_notify_event(
            &pending_rec,
            Ok(NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Any))
                .add_path(scratch_rec.join(format!("missing-plain-{ordinal:03}.tmp")))),
            EngramHost::watcher_arrival_now(),
            now,
        );
    }
    // Restore the alias before drain.
    create_dir_alias(&rec_alias, &src_rec);
    let batch_rec = pending_rec.lock().unwrap().take_at(now);
    assert!(
        batch_rec.iter().any(|(path, fact)| *path
            == normalize_user_facing_path(&rec_alias.join("lib.rs"))
            && !fact.scratch_plain_verified),
        "missing intermediate probe must survive .tmp collapse unverified for drain inspection"
    );
    let pub_rec = turn_rec.state.process_workspace_dirty_batch(batch_rec);
    assert!(pub_rec.is_empty());
    assert!(
        turn_rec.record(|r| r.engram.carried_checks[0].fence.is_some()),
        "missing scratch alias surviving .tmp collapse and recovering before drain must still fence the open check"
    );

    // 2. Inject `PermissionDenied` on `rec_alias` during delivery, then
    //    collapse `.tmp` with 600 plain siblings, then clear the access error
    //    before drain: `scratch_unresolved_paths` must survive collapse and fence!
    struct ResetMetadataError;
    impl Drop for ResetMetadataError {
        fn drop(&mut self) {
            TEST_WORKSPACE_WATCH_METADATA_ERROR_PATH.with(|slot| *slot.borrow_mut() = None);
            TEST_WORKSPACE_WATCH_METADATA_ERROR_PREFIX.with(|slot| *slot.borrow_mut() = None);
        }
    }
    let _reset_meta_err = ResetMetadataError;
    {
        let mut inner = turn_rec.state.inner.lock().unwrap();
        let idx = inner.find_session_index(&turn_rec.session_id).unwrap();
        inner.sessions[idx].engram.carried_checks[0].fence = None;
    }
    let pending_perm = make_rec_pending();
    TEST_WORKSPACE_WATCH_METADATA_ERROR_PATH.with(|slot| {
        *slot.borrow_mut() = Some((
            normalize_user_facing_path(&rec_alias),
            std::io::ErrorKind::PermissionDenied,
        ));
    });
    let _ = ingest_workspace_notify_event(
        &pending_perm,
        Ok(NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Any))
            .add_path(rec_alias.join("lib.rs"))),
        EngramHost::watcher_arrival_now(),
        now,
    );
    TEST_WORKSPACE_WATCH_METADATA_ERROR_PATH.with(|slot| *slot.borrow_mut() = None);
    for ordinal in 0..600 {
        let _ = ingest_workspace_notify_event(
            &pending_perm,
            Ok(NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Any))
                .add_path(scratch_rec.join(format!("perm-plain-{ordinal:03}.tmp")))),
            EngramHost::watcher_arrival_now(),
            now,
        );
    }
    let batch_perm = pending_perm.lock().unwrap().take_at(now);
    assert!(
        batch_perm.iter().any(|(path, fact)| *path
            == normalize_user_facing_path(&rec_alias.join("lib.rs"))
            && !fact.scratch_plain_verified),
        "PermissionDenied intermediate alias must survive .tmp collapse in scratch_unresolved_paths"
    );
    let pub_perm = turn_rec.state.process_workspace_dirty_batch(batch_perm);
    assert!(pub_perm.is_empty());
    assert!(
        turn_rec.record(|r| r.engram.carried_checks[0].fence.is_some()),
        "transiently inaccessible intermediate alias surviving .tmp collapse must fence once access recovers"
    );

    // 3. Inject `PermissionDenied` on a data-written leaf:
    //    (3a) Persistent `PermissionDenied` at drain must fail closed via
    //         global observation loss and fence the open check.
    //    (3b) On a real direct file symlink (`scratch/locked-file-link.rs -> src/lib.rs`),
    //         recovering access before drain after 600-sibling `.tmp` collapse
    //         must resolve the leaf symlink target and fence the check (instead
    //         of forwarding the lexical `.tmp/` path and being exempted).
    {
        let mut inner = turn_rec.state.inner.lock().unwrap();
        let idx = inner.find_session_index(&turn_rec.session_id).unwrap();
        inner.sessions[idx].engram.carried_checks[0].fence = None;
    }
    let perm_leaf = scratch_rec.join("locked-leaf.rs");
    fs::write(&perm_leaf, "locked").unwrap();
    let pending_leaf_perm = make_rec_pending();
    TEST_WORKSPACE_WATCH_METADATA_ERROR_PATH.with(|slot| {
        *slot.borrow_mut() = Some((
            normalize_user_facing_path(&perm_leaf),
            std::io::ErrorKind::PermissionDenied,
        ));
    });
    let _ = ingest_workspace_notify_event(
        &pending_leaf_perm,
        Ok(NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Any)).add_path(perm_leaf.clone())),
        EngramHost::watcher_arrival_now(),
        now,
    );
    for ordinal in 0..600 {
        let _ = ingest_workspace_notify_event(
            &pending_leaf_perm,
            Ok(NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Any))
                .add_path(scratch_rec.join(format!("leaf-plain-{ordinal:03}.tmp")))),
            EngramHost::watcher_arrival_now(),
            now,
        );
    }
    let batch_leaf_perm = pending_leaf_perm.lock().unwrap().take_at(now);
    assert!(
        batch_leaf_perm.iter().any(
            |(path, fact)| *path == normalize_user_facing_path(&perm_leaf)
                && !fact.scratch_plain_verified
        ),
        "PermissionDenied on a data-written leaf must survive collapse unverified for drain inspection"
    );
    let pub_leaf_perm = turn_rec
        .state
        .process_workspace_dirty_batch(batch_leaf_perm);
    TEST_WORKSPACE_WATCH_METADATA_ERROR_PATH.with(|slot| *slot.borrow_mut() = None);
    assert!(pub_leaf_perm.is_empty());
    assert!(
        turn_rec.record(|r| r.engram.carried_checks[0].fence.is_some()),
        "persistent PermissionDenied on a data-written leaf at drain must fail closed and fence"
    );

    let file_link_rec = scratch_rec.join("locked-file-link.rs");
    #[cfg(unix)]
    let rec_file_link_created =
        std::os::unix::fs::symlink(src_rec.join("lib.rs"), &file_link_rec).is_ok();
    #[cfg(windows)]
    let rec_file_link_created =
        std::os::windows::fs::symlink_file(src_rec.join("lib.rs"), &file_link_rec).is_ok();
    if rec_file_link_created {
        {
            let mut inner = turn_rec.state.inner.lock().unwrap();
            let idx = inner.find_session_index(&turn_rec.session_id).unwrap();
            inner.sessions[idx].engram.carried_checks[0].fence = None;
        }
        let pending_fl_rec = make_rec_pending();
        TEST_WORKSPACE_WATCH_METADATA_ERROR_PATH.with(|slot| {
            *slot.borrow_mut() = Some((
                normalize_user_facing_path(&file_link_rec),
                std::io::ErrorKind::PermissionDenied,
            ));
        });
        let _ = ingest_workspace_notify_event(
            &pending_fl_rec,
            Ok(NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Any))
                .add_path(file_link_rec.clone())),
            EngramHost::watcher_arrival_now(),
            now,
        );
        TEST_WORKSPACE_WATCH_METADATA_ERROR_PATH.with(|slot| *slot.borrow_mut() = None);
        for ordinal in 0..600 {
            let _ = ingest_workspace_notify_event(
                &pending_fl_rec,
                Ok(NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Any))
                    .add_path(scratch_rec.join(format!("fl-rec-plain-{ordinal:03}.tmp")))),
                EngramHost::watcher_arrival_now(),
                now,
            );
        }
        let batch_fl_rec = pending_fl_rec.lock().unwrap().take_at(now);
        let pub_fl_rec = turn_rec.state.process_workspace_dirty_batch(batch_fl_rec);
        assert!(pub_fl_rec.is_empty());
        assert!(
            turn_rec.record(|r| r.engram.carried_checks[0].fence.is_some()),
            "recovered direct file symlink leaf after PermissionDenied + .tmp collapse must resolve target and fence"
        );
    }

    // 4. Transient Windows delete-pending burst (>64 distinct `PermissionDenied`
    //    leaf errors that clear to plain/NotFound before drain) must NOT falsely
    //    fence the open check.
    {
        let mut inner = turn_rec.state.inner.lock().unwrap();
        let idx = inner.find_session_index(&turn_rec.session_id).unwrap();
        inner.sessions[idx].engram.carried_checks[0].fence = None;
    }
    let transient_dir = scratch_rec.join("transient-delete-pending");
    fs::create_dir_all(&transient_dir).unwrap();
    let pending_transient_80 = make_rec_pending();
    TEST_WORKSPACE_WATCH_METADATA_ERROR_PREFIX.with(|slot| {
        *slot.borrow_mut() = Some((
            normalize_user_facing_path(&transient_dir),
            std::io::ErrorKind::PermissionDenied,
        ));
    });
    for idx in 0..80 {
        let leaf = transient_dir.join(format!("delete-pending-{idx:03}.tmp"));
        let _ = ingest_workspace_notify_event(
            &pending_transient_80,
            Ok(NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Any)).add_path(leaf)),
            EngramHost::watcher_arrival_now(),
            now,
        );
    }
    TEST_WORKSPACE_WATCH_METADATA_ERROR_PREFIX.with(|slot| *slot.borrow_mut() = None);
    let batch_transient_80 = pending_transient_80.lock().unwrap().take_at(now);
    let pub_transient_80 = turn_rec
        .state
        .process_workspace_dirty_batch(batch_transient_80);
    assert!(pub_transient_80.is_empty());
    assert!(
        turn_rec.record(|r| r.engram.carried_checks[0].fence.is_none()),
        "80 (>64) transient PermissionDenied leaf errors that clear to NotFound before drain must NOT falsely fence"
    );

    // 5. True unresolved-map overflow (>256 distinct `PermissionDenied` leaves
    //    under worktree A plus a failed probe for `A/.tmp/alias_b/lib.rs` whose
    //    target is separately watched worktree B) must emit global observation
    //    loss and fence BOTH A and B rather than pinning only lexical root A.
    let (turn_ovf_a, wt_ovf_a) = ordinary_carried_turn("unresolved-ovf-cross-a");
    let (turn_ovf_b, wt_ovf_b) = ordinary_carried_turn("unresolved-ovf-cross-b");
    let ovf_src_b = wt_ovf_b.join("src");
    fs::create_dir_all(&ovf_src_b).unwrap();
    fs::write(ovf_src_b.join("lib.rs"), "pub fn ovf_b() {}\n").unwrap();
    let ovf_scratch_a = wt_ovf_a.join(".tmp");
    let ovf_storm_dir = ovf_scratch_a.join("unresolved-storm");
    fs::create_dir_all(&ovf_storm_dir).unwrap();
    let ovf_alias_b = ovf_scratch_a.join("alias-to-b");
    create_dir_alias(&ovf_alias_b, &ovf_src_b);
    ordinary_launch_gate(&turn_ovf_a, &wt_ovf_a, false);
    ordinary_launch_gate(&turn_ovf_b, &wt_ovf_b, false);
    let mut ovf_roots: Vec<PathBuf> = collect_workspace_file_watch_scopes(&turn_ovf_a.state)
        .into_iter()
        .chain(collect_workspace_file_watch_scopes(&turn_ovf_b.state))
        .map(|s| s.root_path)
        .collect();
    ovf_roots.sort();
    ovf_roots.dedup();
    let (ovf_live, ovf_active) = {
        let inner = turn_ovf_a.state.inner.lock().unwrap();
        (
            Arc::clone(&inner.workspace_watch_live_roots),
            Arc::clone(&inner.workspace_watch_has_active_checks),
        )
    };
    let mut ovf_pending = WorkspacePendingChanges::default();
    ovf_pending.watch_roots = ovf_roots;
    ovf_pending.live_watch_roots = Some(ovf_live);
    ovf_pending.has_active_engram_checks = Some(ovf_active);
    let ovf_pending = Mutex::new(ovf_pending);
    TEST_WORKSPACE_WATCH_METADATA_ERROR_PREFIX.with(|slot| {
        *slot.borrow_mut() = Some((
            normalize_user_facing_path(&ovf_storm_dir),
            std::io::ErrorKind::PermissionDenied,
        ));
    });
    for idx in 0..260 {
        let _ = ingest_workspace_notify_event(
            &ovf_pending,
            Ok(NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Any))
                .add_path(ovf_storm_dir.join(format!("storm-{idx:03}.tmp")))),
            EngramHost::watcher_arrival_now(),
            now,
        );
    }
    TEST_WORKSPACE_WATCH_METADATA_ERROR_PREFIX.with(|slot| *slot.borrow_mut() = None);
    TEST_WORKSPACE_WATCH_METADATA_ERROR_PATH.with(|slot| {
        *slot.borrow_mut() = Some((
            normalize_user_facing_path(&ovf_alias_b),
            std::io::ErrorKind::PermissionDenied,
        ));
    });
    let _ = ingest_workspace_notify_event(
        &ovf_pending,
        Ok(NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Any))
            .add_path(ovf_alias_b.join("lib.rs"))),
        EngramHost::watcher_arrival_now(),
        now,
    );
    TEST_WORKSPACE_WATCH_METADATA_ERROR_PATH.with(|slot| *slot.borrow_mut() = None);
    let ovf_batch = ovf_pending.lock().unwrap().take_at(now);
    let _ = turn_ovf_a
        .state
        .process_workspace_dirty_batch(ovf_batch.clone());
    let _ = turn_ovf_b.state.process_workspace_dirty_batch(ovf_batch);
    assert!(
        turn_ovf_a.record(|r| r.engram.carried_checks[0].fence.is_some()),
        "unresolved overflow must fence A"
    );
    assert!(
        turn_ovf_b.record(|r| r.engram.carried_checks[0].fence.is_some()),
        "unresolved overflow with unknown cross-root alias must preserve global scope and fence B as well"
    );

    // 6. Missing-intermediate rescue past 64 distinct missing ancestors (70
    //    unrelated missing `.tmp` ancestors + 1 temporarily absent alias + 600
    //    collapsing siblings -> alias returns before drain -> fences) AND true
    //    missing-intermediate overflow past 1,024 entries + collapse -> global
    //    observation loss fences BOTH A and B without silent drop.
    {
        let mut inner = turn_rec.state.inner.lock().unwrap();
        let idx = inner.find_session_index(&turn_rec.session_id).unwrap();
        inner.sessions[idx].engram.carried_checks[0].fence = None;
    }
    remove_dir_alias(&rec_alias);
    let pending_missing_70 = make_rec_pending();
    for idx in 0..70 {
        let _ = ingest_workspace_notify_event(
            &pending_missing_70,
            Ok(NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Data(
                notify::event::DataChange::Any,
            )))
            .add_path(
                scratch_rec
                    .join(format!("missing-unrelated-{idx:03}"))
                    .join("x.tmp"),
            )),
            EngramHost::watcher_arrival_now(),
            now,
        );
    }
    let _ = ingest_workspace_notify_event(
        &pending_missing_70,
        Ok(NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Data(
            notify::event::DataChange::Any,
        )))
        .add_path(rec_alias.join("lib.rs"))),
        EngramHost::watcher_arrival_now(),
        now,
    );
    for ordinal in 0..600 {
        let _ = ingest_workspace_notify_event(
            &pending_missing_70,
            Ok(NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Data(
                notify::event::DataChange::Any,
            )))
            .add_path(scratch_rec.join(format!("m70-plain-{ordinal:03}.tmp")))),
            EngramHost::watcher_arrival_now(),
            now,
        );
    }
    create_dir_alias(&rec_alias, &src_rec);
    let batch_missing_70 = pending_missing_70.lock().unwrap().take_at(now);
    let _ = turn_rec
        .state
        .process_workspace_dirty_batch(batch_missing_70);
    assert!(
        turn_rec.record(|r| r.engram.carried_checks[0].fence.is_some()),
        "temporarily absent alias arriving after 70 unrelated missing ancestors and .tmp collapse must still fence once restored"
    );
    // And >1,024 vanished plain fixture writes + `.tmp` collapse:
    // (6a) When all 1,200 vanished fixture dirs remain `NotFound` at drain
    //      (ordinary `cargo test` fixture teardown burst), neither A nor B is
    //      falsely fenced.
    // (6b) When an overflowed missing ancestor (>1,024) REAPPEARS before drain
    //      (e.g. a temporarily absent alias or recreated holder dir), drain
    //      detects it and emits global observation loss fencing both A and B.
    let (turn_mo_a, wt_mo_a) = ordinary_carried_turn("missing-ovf-cross-a");
    let (turn_mo_b, wt_mo_b) = ordinary_carried_turn("missing-ovf-cross-b");
    let mo_scratch_a = wt_mo_a.join(".tmp");
    fs::create_dir_all(&mo_scratch_a).unwrap();
    ordinary_launch_gate(&turn_mo_a, &wt_mo_a, false);
    ordinary_launch_gate(&turn_mo_b, &wt_mo_b, false);
    let mut mo_roots: Vec<PathBuf> = collect_workspace_file_watch_scopes(&turn_mo_a.state)
        .into_iter()
        .chain(collect_workspace_file_watch_scopes(&turn_mo_b.state))
        .map(|s| s.root_path)
        .collect();
    mo_roots.sort();
    mo_roots.dedup();
    let (mo_live, mo_active) = {
        let inner = turn_mo_a.state.inner.lock().unwrap();
        (
            Arc::clone(&inner.workspace_watch_live_roots),
            Arc::clone(&inner.workspace_watch_has_active_checks),
        )
    };
    let make_mo_pending = || {
        let mut p = WorkspacePendingChanges::default();
        p.watch_roots = mo_roots.clone();
        p.live_watch_roots = Some(Arc::clone(&mo_live));
        p.has_active_engram_checks = Some(Arc::clone(&mo_active));
        Mutex::new(p)
    };
    // 6a: 1,200 vanished plain fixture writes (50 vanished fixtures x 24 files + collapse)
    // staying `NotFound` at drain -> MUST stay unfenced!
    let mo_pending_plain = make_mo_pending();
    for fixture_idx in 0..50 {
        for file_idx in 0..24 {
            let _ = ingest_workspace_notify_event(
                &mo_pending_plain,
                Ok(NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Data(
                    notify::event::DataChange::Any,
                )))
                .add_path(
                    mo_scratch_a
                        .join(format!("vanished-fixture-{fixture_idx:03}"))
                        .join(format!("f-{file_idx:02}.tmp")),
                )),
                EngramHost::watcher_arrival_now(),
                now,
            );
        }
    }
    let mo_batch_plain = mo_pending_plain.lock().unwrap().take_at(now);
    let _ = turn_mo_a
        .state
        .process_workspace_dirty_batch(mo_batch_plain.clone());
    let _ = turn_mo_b
        .state
        .process_workspace_dirty_batch(mo_batch_plain);
    assert!(
        turn_mo_a.record(|r| r.engram.carried_checks[0].fence.is_none())
            && turn_mo_b.record(|r| r.engram.carried_checks[0].fence.is_none()),
        "1,200 vanished plain fixture writes + .tmp collapse remaining NotFound at drain must NOT falsely fence"
    );
    // 6b: 1,030 distinct missing paths + collapse where #1,029 reappears before drain -> GlobalLoss fences A and B!
    let mo_pending = make_mo_pending();
    for idx in 0..1030 {
        let _ = ingest_workspace_notify_event(
            &mo_pending,
            Ok(NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Data(
                notify::event::DataChange::Any,
            )))
            .add_path(
                mo_scratch_a
                    .join(format!("missing-ovf-{idx:04}"))
                    .join("x.tmp"),
            )),
            EngramHost::watcher_arrival_now(),
            now,
        );
    }
    let reappeared_overflow_dir = mo_scratch_a.join("missing-ovf-1029");
    fs::create_dir_all(&reappeared_overflow_dir).unwrap();
    let mo_batch = mo_pending.lock().unwrap().take_at(now);
    let _ = turn_mo_a
        .state
        .process_workspace_dirty_batch(mo_batch.clone());
    let _ = turn_mo_b.state.process_workspace_dirty_batch(mo_batch);
    assert!(
        turn_mo_a.record(|r| r.engram.carried_checks[0].fence.is_some())
            && turn_mo_b.record(|r| r.engram.carried_checks[0].fence.is_some()),
        "overflowed missing ancestor (>1024) reappearing before drain must emit global observation loss fencing both A and B"
    );

    // 7. Recovered plain intermediate directory `.tmp/holder` with 20 failed
    //    descendant probes beneath `.tmp/holder/link -> src`: without broken
    //    per-ancestor compaction, all 20 exact descendant paths survive `.tmp`
    //    collapse and drain resolves `.tmp/holder/link/f-XX.rs` -> `src/f-XX.rs`.
    {
        let mut inner = turn_rec.state.inner.lock().unwrap();
        let idx = inner.find_session_index(&turn_rec.session_id).unwrap();
        inner.sessions[idx].engram.carried_checks[0].fence = None;
    }
    let holder_dir = scratch_rec.join("plain-holder");
    fs::create_dir_all(&holder_dir).unwrap();
    let holder_link = holder_dir.join("link");
    create_dir_alias(&holder_link, &src_rec);
    let pending_holder = make_rec_pending();
    TEST_WORKSPACE_WATCH_METADATA_ERROR_PATH.with(|slot| {
        *slot.borrow_mut() = Some((
            normalize_user_facing_path(&holder_dir),
            std::io::ErrorKind::PermissionDenied,
        ));
    });
    for idx in 0..20 {
        let _ = ingest_workspace_notify_event(
            &pending_holder,
            Ok(NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Data(
                notify::event::DataChange::Any,
            )))
            .add_path(holder_link.join(format!("nested-{idx:02}.rs")))),
            EngramHost::watcher_arrival_now(),
            now,
        );
    }
    TEST_WORKSPACE_WATCH_METADATA_ERROR_PATH.with(|slot| *slot.borrow_mut() = None);
    for ordinal in 0..600 {
        let _ = ingest_workspace_notify_event(
            &pending_holder,
            Ok(NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Data(
                notify::event::DataChange::Any,
            )))
            .add_path(scratch_rec.join(format!("holder-plain-{ordinal:03}.tmp")))),
            EngramHost::watcher_arrival_now(),
            now,
        );
    }
    let batch_holder = pending_holder.lock().unwrap().take_at(now);
    let _ = turn_rec.state.process_workspace_dirty_batch(batch_holder);
    assert!(
        turn_rec.record(|r| r.engram.carried_checks[0].fence.is_some()),
        "20 unresolved paths under plain holder/link -> src must not collapse onto plain holder and miss the nested link at drain"
    );

    // 8. Coalesced unresolved mixed namespace + metadata events (`Create(Folder)`
    //    + `Modify(Metadata)`) on `.tmp/outer/child` while probe of `outer` fails:
    //    even though `merge()` clears `raw_kind`, `scratch_preserve_leaf` is
    //    preserved so drain resolves `A/src/child` (fencing A, NOT following `child -> B/src`).
    let (turn_mix_a, wt_mix_a) = ordinary_carried_turn("unresolved-mix-ns-a");
    let (turn_mix_b, wt_mix_b) = ordinary_carried_turn("unresolved-mix-ns-b");
    let mix_src_a = wt_mix_a.join("src");
    let mix_src_b = wt_mix_b.join("src");
    fs::create_dir_all(&mix_src_a).unwrap();
    fs::create_dir_all(&mix_src_b).unwrap();
    let mix_child_in_a = mix_src_a.join("child");
    create_dir_alias(&mix_child_in_a, &mix_src_b);
    let mix_scratch_a = wt_mix_a.join(".tmp");
    fs::create_dir_all(&mix_scratch_a).unwrap();
    let mix_outer = mix_scratch_a.join("outer");
    create_dir_alias(&mix_outer, &mix_src_a);
    ordinary_launch_gate(&turn_mix_a, &wt_mix_a, false);
    ordinary_launch_gate(&turn_mix_b, &wt_mix_b, false);
    let mut mix_roots: Vec<PathBuf> = collect_workspace_file_watch_scopes(&turn_mix_a.state)
        .into_iter()
        .chain(collect_workspace_file_watch_scopes(&turn_mix_b.state))
        .map(|s| s.root_path)
        .collect();
    mix_roots.sort();
    mix_roots.dedup();
    let (mix_live, mix_active) = {
        let inner = turn_mix_a.state.inner.lock().unwrap();
        (
            Arc::clone(&inner.workspace_watch_live_roots),
            Arc::clone(&inner.workspace_watch_has_active_checks),
        )
    };
    let mut mix_pending = WorkspacePendingChanges::default();
    mix_pending.watch_roots = mix_roots;
    mix_pending.live_watch_roots = Some(mix_live);
    mix_pending.has_active_engram_checks = Some(mix_active);
    let mix_pending = Mutex::new(mix_pending);
    TEST_WORKSPACE_WATCH_METADATA_ERROR_PATH.with(|slot| {
        *slot.borrow_mut() = Some((
            normalize_user_facing_path(&mix_outer),
            std::io::ErrorKind::PermissionDenied,
        ));
    });
    let _ = ingest_workspace_notify_event(
        &mix_pending,
        Ok(
            NotifyEvent::new(NotifyEventKind::Create(notify::event::CreateKind::Folder))
                .add_path(mix_outer.join("child")),
        ),
        EngramHost::watcher_arrival_now(),
        now,
    );
    let _ = ingest_workspace_notify_event(
        &mix_pending,
        Ok(
            NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Metadata(
                notify::event::MetadataKind::Any,
            )))
            .add_path(mix_outer.join("child")),
        ),
        EngramHost::watcher_arrival_now(),
        now,
    );
    TEST_WORKSPACE_WATCH_METADATA_ERROR_PATH.with(|slot| *slot.borrow_mut() = None);
    let mix_batch = mix_pending.lock().unwrap().take_at(now);
    let _ = turn_mix_a
        .state
        .process_workspace_dirty_batch(mix_batch.clone());
    let _ = turn_mix_b.state.process_workspace_dirty_batch(mix_batch);
    assert!(
        turn_mix_a.record(|r| r.engram.carried_checks[0].fence.is_some()),
        "merged Create(Folder) + Modify(Metadata) on recovered outer alias must fence A"
    );
    assert!(
        turn_mix_b.record(|r| r.engram.carried_checks[0].fence.is_none()),
        "merged Create(Folder) + Modify(Metadata) on recovered outer alias must NOT follow child into B"
    );

    // 9. Plain regular file replacing an old directory `.tmp/old-dir` with a
    //    stale descendant event `.tmp/old-dir/file` must stop at the confirmed
    //    plain non-directory component instead of probing beneath it (which
    //    returns `NotADirectory` on Unix) and falsely fencing checks.
    {
        let mut inner = turn_rec.state.inner.lock().unwrap();
        let idx = inner.find_session_index(&turn_rec.session_id).unwrap();
        inner.sessions[idx].engram.carried_checks[0].fence = None;
    }
    let regular_file_dir = scratch_rec.join("old-dir-now-file");
    fs::write(&regular_file_dir, "plain file").unwrap();
    let pending_nondir = make_rec_pending();
    let _ = ingest_workspace_notify_event(
        &pending_nondir,
        Ok(NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Data(
            notify::event::DataChange::Any,
        )))
        .add_path(regular_file_dir.join("stale-child.txt"))),
        EngramHost::watcher_arrival_now(),
        now,
    );
    let batch_nondir = pending_nondir.lock().unwrap().take_at(now);
    let _ = turn_rec.state.process_workspace_dirty_batch(batch_nondir);
    assert!(
        turn_rec.record(|r| r.engram.carried_checks[0].fence.is_none()),
        "stale descendant event beneath a confirmed plain regular file must not falsely fence"
    );

    // 10. Merged unresolved `Modify(Any)` + `Modify(Metadata)` on `.tmp/outer/child`
    //     where `outer -> A/src` and `child -> B/src` (directory junction):
    //     because `scratch_modify_any_last` is tracked separately from explicit
    //     `scratch_data_write_last`, drain preserves A's junction entry for BOTH
    //     events and fences A without following `child` into B.
    {
        let mut inner_a = turn_mix_a.state.inner.lock().unwrap();
        let idx_a = inner_a.find_session_index(&turn_mix_a.session_id).unwrap();
        inner_a.sessions[idx_a].engram.carried_checks[0].fence = None;
        let mut inner_b = turn_mix_b.state.inner.lock().unwrap();
        let idx_b = inner_b.find_session_index(&turn_mix_b.session_id).unwrap();
        inner_b.sessions[idx_b].engram.carried_checks[0].fence = None;
    }
    TEST_WORKSPACE_WATCH_METADATA_ERROR_PATH.with(|slot| {
        *slot.borrow_mut() = Some((
            normalize_user_facing_path(&mix_outer),
            std::io::ErrorKind::PermissionDenied,
        ));
    });
    let _ = ingest_workspace_notify_event(
        &mix_pending,
        Ok(NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Any))
            .add_path(mix_outer.join("child"))),
        EngramHost::watcher_arrival_now(),
        now,
    );
    let _ = ingest_workspace_notify_event(
        &mix_pending,
        Ok(
            NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Metadata(
                notify::event::MetadataKind::Any,
            )))
            .add_path(mix_outer.join("child")),
        ),
        EngramHost::watcher_arrival_now(),
        now,
    );
    TEST_WORKSPACE_WATCH_METADATA_ERROR_PATH.with(|slot| *slot.borrow_mut() = None);
    let mix_any_meta_batch = mix_pending.lock().unwrap().take_at(now);
    let _ = turn_mix_a
        .state
        .process_workspace_dirty_batch(mix_any_meta_batch.clone());
    let _ = turn_mix_b
        .state
        .process_workspace_dirty_batch(mix_any_meta_batch);
    assert!(
        turn_mix_a.record(|r| r.engram.carried_checks[0].fence.is_some()),
        "merged Modify(Any) + Modify(Metadata) on recovered outer alias must fence A"
    );
    assert!(
        turn_mix_b.record(|r| r.engram.carried_checks[0].fence.is_none()),
        "merged Modify(Any) + Modify(Metadata) on nested directory junction must NOT follow child into B"
    );

    // 11. Unresolved write through `A/.tmp/alias/file.rs` while `alias` (`-> A/src`)
    //     fails with `PermissionDenied`, followed by namespace retarget of `alias`
    //     to `B/src` before drain: `mark_unresolved_scratch_retargeted` flags the
    //     unresolved descendant so drain settles via global observation loss
    //     (fencing A instead of missing A by resolving through B).
    let (turn_rt_a, wt_rt_a) = ordinary_carried_turn("unresolved-retarget-a");
    let (turn_rt_b, wt_rt_b) = ordinary_carried_turn("unresolved-retarget-b");
    let rt_src_a = wt_rt_a.join("src");
    let rt_src_b = wt_rt_b.join("src");
    fs::create_dir_all(&rt_src_a).unwrap();
    fs::create_dir_all(&rt_src_b).unwrap();
    fs::write(rt_src_a.join("lib.rs"), "pub fn rta() {}\n").unwrap();
    fs::write(rt_src_b.join("lib.rs"), "pub fn rtb() {}\n").unwrap();
    let rt_scratch_a = wt_rt_a.join(".tmp");
    fs::create_dir_all(&rt_scratch_a).unwrap();
    let rt_alias = rt_scratch_a.join("retarget-alias");
    create_dir_alias(&rt_alias, &rt_src_a);
    ordinary_launch_gate(&turn_rt_a, &wt_rt_a, false);
    ordinary_launch_gate(&turn_rt_b, &wt_rt_b, false);
    let mut rt_roots: Vec<PathBuf> = collect_workspace_file_watch_scopes(&turn_rt_a.state)
        .into_iter()
        .chain(collect_workspace_file_watch_scopes(&turn_rt_b.state))
        .map(|s| s.root_path)
        .collect();
    rt_roots.sort();
    rt_roots.dedup();
    let (rt_live, rt_active) = {
        let inner = turn_rt_a.state.inner.lock().unwrap();
        (
            Arc::clone(&inner.workspace_watch_live_roots),
            Arc::clone(&inner.workspace_watch_has_active_checks),
        )
    };
    let mut rt_pending = WorkspacePendingChanges::default();
    rt_pending.watch_roots = rt_roots;
    rt_pending.live_watch_roots = Some(rt_live);
    rt_pending.has_active_engram_checks = Some(rt_active);
    let rt_pending = Mutex::new(rt_pending);
    TEST_WORKSPACE_WATCH_METADATA_ERROR_PATH.with(|slot| {
        *slot.borrow_mut() = Some((
            normalize_user_facing_path(&rt_alias),
            std::io::ErrorKind::PermissionDenied,
        ));
    });
    let _ = ingest_workspace_notify_event(
        &rt_pending,
        Ok(NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Data(
            notify::event::DataChange::Any,
        )))
        .add_path(rt_alias.join("lib.rs"))),
        EngramHost::watcher_arrival_now(),
        now,
    );
    TEST_WORKSPACE_WATCH_METADATA_ERROR_PATH.with(|slot| *slot.borrow_mut() = None);
    remove_dir_alias(&rt_alias);
    create_dir_alias(&rt_alias, &rt_src_b);
    let _ = ingest_workspace_notify_event(
        &rt_pending,
        Ok(
            NotifyEvent::new(NotifyEventKind::Create(notify::event::CreateKind::Folder))
                .add_path(rt_alias.clone()),
        ),
        EngramHost::watcher_arrival_now(),
        now,
    );
    let _ = take_workspace_watch_diagnostics();
    let rt_batch = rt_pending.lock().unwrap().take_at(now);
    let _ = turn_rt_a
        .state
        .process_workspace_dirty_batch(rt_batch.clone());
    let _ = turn_rt_b.state.process_workspace_dirty_batch(rt_batch);
    assert!(
        turn_rt_a.record(|r| r.engram.carried_checks[0].fence.is_some()),
        "unresolved write whose ancestor alias was retargeted before drain must settle via observation loss and fence A"
    );
    let rt_diags = take_workspace_watch_diagnostics();
    assert!(
        rt_diags
            .iter()
            .any(|line| line.contains("scratch_overflow") && line.contains("detail_lost=true")),
        "retargeted unresolved alias must emit scratch_overflow observation-loss diagnostic, got {rt_diags:?}"
    );

    // 12. Mixed unresolved fact preserving independent arrival intervals:
    //     `Modify(Data)` on `.tmp/outer/file_link` (`outer -> A/src`, `file_link -> B/src/lib.rs`)
    //     arrives BEFORE B's check launch, then `Modify(Metadata)` arrives AFTER both
    //     launches while `outer` is failing with `PermissionDenied`. At drain, A receives
    //     the post-launch metadata arrival (fencing A) while B receives only the pre-launch
    //     data arrival (keeping B unfenced).
    let (turn_arr_a, wt_arr_a) = ordinary_carried_turn("unresolved-arr-a");
    let (turn_arr_b, wt_arr_b) = ordinary_carried_turn("unresolved-arr-b");
    let arr_src_a = wt_arr_a.join("src");
    let arr_src_b = wt_arr_b.join("src");
    fs::create_dir_all(&arr_src_a).unwrap();
    fs::create_dir_all(&arr_src_b).unwrap();
    let arr_target_b = arr_src_b.join("lib.rs");
    fs::write(&arr_target_b, "pub fn arr_b() {}\n").unwrap();
    let arr_nested_file_link = arr_src_a.join("file-link.rs");
    #[cfg(unix)]
    let arr_link_ok = std::os::unix::fs::symlink(&arr_target_b, &arr_nested_file_link).is_ok();
    #[cfg(windows)]
    let arr_link_ok =
        std::os::windows::fs::symlink_file(&arr_target_b, &arr_nested_file_link).is_ok();
    if arr_link_ok {
        let arr_scratch_a = wt_arr_a.join(".tmp");
        fs::create_dir_all(&arr_scratch_a).unwrap();
        let arr_outer = arr_scratch_a.join("outer");
        create_dir_alias(&arr_outer, &arr_src_a);
        // Launch A first, capture a pre-launch arrival for B, then launch B.
        ordinary_launch_gate(&turn_arr_a, &wt_arr_a, false);
        let pre_b_launch_arrival = EngramHost::watcher_arrival_now();
        ordinary_launch_gate(&turn_arr_b, &wt_arr_b, false);
        let post_both_launch_arrival = EngramHost::watcher_arrival_now();
        let mut arr_roots: Vec<PathBuf> = collect_workspace_file_watch_scopes(&turn_arr_a.state)
            .into_iter()
            .chain(collect_workspace_file_watch_scopes(&turn_arr_b.state))
            .map(|s| s.root_path)
            .collect();
        arr_roots.sort();
        arr_roots.dedup();
        let (arr_live, arr_active) = {
            let inner = turn_arr_a.state.inner.lock().unwrap();
            (
                Arc::clone(&inner.workspace_watch_live_roots),
                Arc::clone(&inner.workspace_watch_has_active_checks),
            )
        };
        let mut arr_pending = WorkspacePendingChanges::default();
        arr_pending.watch_roots = arr_roots;
        arr_pending.live_watch_roots = Some(arr_live);
        arr_pending.has_active_engram_checks = Some(arr_active);
        let arr_pending = Mutex::new(arr_pending);
        TEST_WORKSPACE_WATCH_METADATA_ERROR_PATH.with(|slot| {
            *slot.borrow_mut() = Some((
                normalize_user_facing_path(&arr_outer),
                std::io::ErrorKind::PermissionDenied,
            ));
        });
        let _ = ingest_workspace_notify_event(
            &arr_pending,
            Ok(NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Data(
                notify::event::DataChange::Any,
            )))
            .add_path(arr_outer.join("file-link.rs"))),
            pre_b_launch_arrival,
            now,
        );
        let _ = ingest_workspace_notify_event(
            &arr_pending,
            Ok(
                NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Metadata(
                    notify::event::MetadataKind::Any,
                )))
                .add_path(arr_outer.join("file-link.rs")),
            ),
            post_both_launch_arrival,
            now,
        );
        TEST_WORKSPACE_WATCH_METADATA_ERROR_PATH.with(|slot| *slot.borrow_mut() = None);
        let arr_batch = arr_pending.lock().unwrap().take_at(now);
        let _ = turn_arr_a
            .state
            .process_workspace_dirty_batch(arr_batch.clone());
        let _ = turn_arr_b.state.process_workspace_dirty_batch(arr_batch);
        assert!(
            turn_arr_a.record(|r| r.engram.carried_checks[0].fence.is_some()),
            "post-launch metadata event on A's nested link entry must fence A"
        );
        assert!(
            turn_arr_b.record(|r| r.engram.carried_checks[0].fence.is_none()),
            "pre-launch data write to B must keep its pre-launch arrival and NOT be falsely fenced by A's later metadata event"
        );
    }

    // 13. Direct file symlink whose source target temporarily disappears after
    //     write before `fs::metadata` runs must NOT be misclassified as a directory
    //     link and silently dropped; `read_link` fallback must still resolve and
    //     fence the target worktree.
    let (turn_dl, wt_dl) = ordinary_carried_turn("dangling-file-link-target");
    let src_dl = wt_dl.join("src");
    fs::create_dir_all(&src_dl).unwrap();
    let target_dl = src_dl.join("temp_target.rs");
    fs::write(&target_dl, "pub fn dl() {}\n").unwrap();
    let scratch_dl = wt_dl.join(".tmp");
    fs::create_dir_all(&scratch_dl).unwrap();
    let link_dl = scratch_dl.join("dangling-file-link.rs");
    #[cfg(unix)]
    let dl_link_ok = std::os::unix::fs::symlink(&target_dl, &link_dl).is_ok();
    #[cfg(windows)]
    let dl_link_ok = std::os::windows::fs::symlink_file(&target_dl, &link_dl).is_ok();
    if dl_link_ok {
        ordinary_launch_gate(&turn_dl, &wt_dl, false);
        // Remove target file so `fs::metadata(&link_dl)` fails with `NotFound`
        // while `symlink_metadata(&link_dl)` still confirms the file symlink.
        fs::remove_file(&target_dl).unwrap();
        let scopes_dl = collect_workspace_file_watch_scopes(&turn_dl.state);
        let (live_dl, active_dl) = {
            let inner = turn_dl.state.inner.lock().unwrap();
            (
                Arc::clone(&inner.workspace_watch_live_roots),
                Arc::clone(&inner.workspace_watch_has_active_checks),
            )
        };
        let mut pending_dl = WorkspacePendingChanges::default();
        pending_dl.watch_roots = scopes_dl.iter().map(|s| s.root_path.clone()).collect();
        pending_dl.live_watch_roots = Some(live_dl);
        pending_dl.has_active_engram_checks = Some(active_dl);
        let pending_dl = Mutex::new(pending_dl);
        let _ = ingest_workspace_notify_event(
            &pending_dl,
            Ok(NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Data(
                notify::event::DataChange::Any,
            )))
            .add_path(link_dl)),
            EngramHost::watcher_arrival_now(),
            now,
        );
        let batch_dl = pending_dl.lock().unwrap().take_at(now);
        let pub_dl = turn_dl.state.process_workspace_dirty_batch(batch_dl);
        assert!(pub_dl.is_empty());
        assert!(
            turn_dl.record(|r| r.engram.carried_checks[0].fence.is_some()),
            "direct file symlink whose target temporarily disappeared must still resolve via read_link and fence"
        );
    }

    // 14. Unresolved direct file symlink `.tmp/file -> A/src/lib.rs` hits
    //     `PermissionDenied`, then is retargeted to `B/src/lib.rs` with ONLY
    //     Windows `Modify(Any)` before drain: `scratch_leaf_modify_any_retargeted`
    //     settles via GlobalLoss so A is fenced instead of being missed.
    let (turn_fl_rt_a, wt_fl_rt_a) = ordinary_carried_turn("unresolved-file-link-rt-a");
    let (turn_fl_rt_b, wt_fl_rt_b) = ordinary_carried_turn("unresolved-file-link-rt-b");
    let fl_rt_src_a = wt_fl_rt_a.join("src");
    let fl_rt_src_b = wt_fl_rt_b.join("src");
    fs::create_dir_all(&fl_rt_src_a).unwrap();
    fs::create_dir_all(&fl_rt_src_b).unwrap();
    let fl_rt_target_a = fl_rt_src_a.join("lib.rs");
    let fl_rt_target_b = fl_rt_src_b.join("lib.rs");
    fs::write(&fl_rt_target_a, "pub fn a() {}\n").unwrap();
    fs::write(&fl_rt_target_b, "pub fn b() {}\n").unwrap();
    let fl_rt_scratch = wt_fl_rt_a.join(".tmp");
    fs::create_dir_all(&fl_rt_scratch).unwrap();
    let fl_rt_link = fl_rt_scratch.join("direct-link.rs");
    #[cfg(unix)]
    let fl_rt_ok = std::os::unix::fs::symlink(&fl_rt_target_a, &fl_rt_link).is_ok();
    #[cfg(windows)]
    let fl_rt_ok = std::os::windows::fs::symlink_file(&fl_rt_target_a, &fl_rt_link).is_ok();
    if fl_rt_ok {
        ordinary_launch_gate(&turn_fl_rt_a, &wt_fl_rt_a, false);
        ordinary_launch_gate(&turn_fl_rt_b, &wt_fl_rt_b, false);
        let mut fl_rt_roots: Vec<PathBuf> =
            collect_workspace_file_watch_scopes(&turn_fl_rt_a.state)
                .into_iter()
                .chain(collect_workspace_file_watch_scopes(&turn_fl_rt_b.state))
                .map(|s| s.root_path)
                .collect();
        fl_rt_roots.sort();
        fl_rt_roots.dedup();
        let (fl_rt_live, fl_rt_active) = {
            let inner = turn_fl_rt_a.state.inner.lock().unwrap();
            (
                Arc::clone(&inner.workspace_watch_live_roots),
                Arc::clone(&inner.workspace_watch_has_active_checks),
            )
        };
        let mut fl_rt_pending = WorkspacePendingChanges::default();
        fl_rt_pending.watch_roots = fl_rt_roots;
        fl_rt_pending.live_watch_roots = Some(fl_rt_live);
        fl_rt_pending.has_active_engram_checks = Some(fl_rt_active);
        let fl_rt_pending = Mutex::new(fl_rt_pending);
        TEST_WORKSPACE_WATCH_METADATA_ERROR_PATH.with(|slot| {
            *slot.borrow_mut() = Some((
                normalize_user_facing_path(&fl_rt_link),
                std::io::ErrorKind::PermissionDenied,
            ));
        });
        let _ = ingest_workspace_notify_event(
            &fl_rt_pending,
            Ok(NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Any))
                .add_path(fl_rt_link.clone())),
            EngramHost::watcher_arrival_now(),
            now,
        );
        // Retarget direct file link to B with ONLY `Modify(Any)` while still unreadable.
        fs::remove_file(&fl_rt_link).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&fl_rt_target_b, &fl_rt_link).unwrap();
        #[cfg(windows)]
        std::os::windows::fs::symlink_file(&fl_rt_target_b, &fl_rt_link).unwrap();
        let _ = ingest_workspace_notify_event(
            &fl_rt_pending,
            Ok(NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Any))
                .add_path(fl_rt_link.clone())),
            EngramHost::watcher_arrival_now(),
            now,
        );
        TEST_WORKSPACE_WATCH_METADATA_ERROR_PATH.with(|slot| *slot.borrow_mut() = None);
        let (fl_rt_batch, fl_rt_drain) = fl_rt_pending.lock().unwrap().take_at_for_drain(now);
        let _ = turn_fl_rt_a
            .state
            .process_workspace_dirty_batch_with_retarget(
                fl_rt_batch.clone(),
                Some(&fl_rt_pending),
                None,
            );
        let _ = turn_fl_rt_b
            .state
            .process_workspace_dirty_batch_with_retarget(
                fl_rt_batch,
                Some(&fl_rt_pending),
                fl_rt_drain,
            );
        assert!(
            turn_fl_rt_a.record(|r| r.engram.carried_checks[0].fence.is_some()),
            "unresolved direct file symlink retargeted via Modify(Any) must settle via GlobalLoss and fence A"
        );
    }

    // 15. Retarget delivered under a resolved non-scratch spelling (`A/src/link`
    //     retargeted from B to C) while `A/.tmp/outer/link/lib.rs` (`outer -> A/src`)
    //     is unresolved: path-scoped `scratch_retarget_log` matches the resolved
    //     hop `A/src/link` so drain settles via GlobalLoss and fences B instead
    //     of following C.
    let (turn_rs_a, wt_rs_a) = ordinary_carried_turn("unresolved-resolved-spell-a");
    let (turn_rs_b, wt_rs_b) = ordinary_carried_turn("unresolved-resolved-spell-b");
    let (turn_rs_c, wt_rs_c) = ordinary_carried_turn("unresolved-resolved-spell-c");
    let rs_src_a = wt_rs_a.join("src");
    let rs_src_b = wt_rs_b.join("src");
    let rs_src_c = wt_rs_c.join("src");
    fs::create_dir_all(&rs_src_a).unwrap();
    fs::create_dir_all(&rs_src_b).unwrap();
    fs::create_dir_all(&rs_src_c).unwrap();
    fs::write(rs_src_b.join("lib.rs"), "pub fn b() {}\n").unwrap();
    fs::write(rs_src_c.join("lib.rs"), "pub fn c() {}\n").unwrap();
    let rs_nested_link = rs_src_a.join("link");
    create_dir_alias(&rs_nested_link, &rs_src_b);
    let rs_scratch_a = wt_rs_a.join(".tmp");
    fs::create_dir_all(&rs_scratch_a).unwrap();
    let rs_outer = rs_scratch_a.join("outer");
    create_dir_alias(&rs_outer, &rs_src_a);
    ordinary_launch_gate(&turn_rs_a, &wt_rs_a, false);
    ordinary_launch_gate(&turn_rs_b, &wt_rs_b, false);
    ordinary_launch_gate(&turn_rs_c, &wt_rs_c, false);
    let mut rs_roots: Vec<PathBuf> = collect_workspace_file_watch_scopes(&turn_rs_a.state)
        .into_iter()
        .chain(collect_workspace_file_watch_scopes(&turn_rs_b.state))
        .chain(collect_workspace_file_watch_scopes(&turn_rs_c.state))
        .map(|s| s.root_path)
        .collect();
    rs_roots.sort();
    rs_roots.dedup();
    let (rs_live, rs_active) = {
        let inner = turn_rs_a.state.inner.lock().unwrap();
        (
            Arc::clone(&inner.workspace_watch_live_roots),
            Arc::clone(&inner.workspace_watch_has_active_checks),
        )
    };
    let mut rs_pending = WorkspacePendingChanges::default();
    rs_pending.watch_roots = rs_roots;
    rs_pending.live_watch_roots = Some(rs_live);
    rs_pending.has_active_engram_checks = Some(rs_active);
    let rs_pending = Mutex::new(rs_pending);
    TEST_WORKSPACE_WATCH_METADATA_ERROR_PATH.with(|slot| {
        *slot.borrow_mut() = Some((
            normalize_user_facing_path(&rs_outer),
            std::io::ErrorKind::PermissionDenied,
        ));
    });
    let _ = ingest_workspace_notify_event(
        &rs_pending,
        Ok(NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Data(
            notify::event::DataChange::Any,
        )))
        .add_path(rs_outer.join("link").join("lib.rs"))),
        EngramHost::watcher_arrival_now(),
        now,
    );
    TEST_WORKSPACE_WATCH_METADATA_ERROR_PATH.with(|slot| *slot.borrow_mut() = None);
    // Retarget `A/src/link` to `C/src` and notify via ordinary Observe event naming `A/src/link`.
    remove_dir_alias(&rs_nested_link);
    create_dir_alias(&rs_nested_link, &rs_src_c);
    let _ = ingest_workspace_notify_event(
        &rs_pending,
        Ok(
            NotifyEvent::new(NotifyEventKind::Create(notify::event::CreateKind::Folder))
                .add_path(rs_nested_link),
        ),
        EngramHost::watcher_arrival_now(),
        now,
    );
    let (rs_batch, rs_tracks) = rs_pending.lock().unwrap().take_at_for_drain(now);
    let _ = turn_rs_b.state.process_workspace_dirty_batch_with_retarget(
        rs_batch,
        Some(&rs_pending),
        rs_tracks,
    );
    assert!(
        turn_rs_b.record(|r| r.engram.carried_checks[0].fence.is_some()),
        "resolved-spelling retarget of A/src/link from B to C while .tmp/outer/link/lib.rs is unresolved must settle via GlobalLoss and fence B"
    );

    // 16. Lexical watch root A leaves current scopes before drain after an
    //     access error on `A/.tmp/link/lib.rs` targeting separately watched B:
    //     `scratch_root_from_path` recovers A's root and still resolves B/src/lib.rs.
    let (turn_closed_a, wt_closed_a) = ordinary_carried_turn("unresolved-closed-root-a");
    let (turn_still_b, wt_still_b) = ordinary_carried_turn("unresolved-still-open-b");
    let still_src_b = wt_still_b.join("src");
    fs::create_dir_all(&still_src_b).unwrap();
    fs::write(still_src_b.join("lib.rs"), "pub fn still_b() {}\n").unwrap();
    let closed_scratch_a = wt_closed_a.join(".tmp");
    fs::create_dir_all(&closed_scratch_a).unwrap();
    let closed_alias_b = closed_scratch_a.join("link-to-b");
    create_dir_alias(&closed_alias_b, &still_src_b);
    ordinary_launch_gate(&turn_closed_a, &wt_closed_a, false);
    ordinary_launch_gate(&turn_still_b, &wt_still_b, false);
    let mut closed_roots: Vec<PathBuf> = collect_workspace_file_watch_scopes(&turn_closed_a.state)
        .into_iter()
        .chain(collect_workspace_file_watch_scopes(&turn_still_b.state))
        .map(|s| s.root_path)
        .collect();
    closed_roots.sort();
    closed_roots.dedup();
    let (closed_live, closed_active) = {
        let inner = turn_closed_a.state.inner.lock().unwrap();
        (
            Arc::clone(&inner.workspace_watch_live_roots),
            Arc::clone(&inner.workspace_watch_has_active_checks),
        )
    };
    let mut closed_pending = WorkspacePendingChanges::default();
    closed_pending.watch_roots = closed_roots;
    closed_pending.live_watch_roots = Some(closed_live);
    closed_pending.has_active_engram_checks = Some(closed_active);
    let closed_pending = Mutex::new(closed_pending);
    TEST_WORKSPACE_WATCH_METADATA_ERROR_PATH.with(|slot| {
        *slot.borrow_mut() = Some((
            normalize_user_facing_path(&closed_alias_b),
            std::io::ErrorKind::PermissionDenied,
        ));
    });
    let _ = ingest_workspace_notify_event(
        &closed_pending,
        Ok(NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Data(
            notify::event::DataChange::Any,
        )))
        .add_path(closed_alias_b.join("lib.rs"))),
        EngramHost::watcher_arrival_now(),
        now,
    );
    TEST_WORKSPACE_WATCH_METADATA_ERROR_PATH.with(|slot| *slot.borrow_mut() = None);
    let closed_batch = closed_pending.lock().unwrap().take_at(now);
    // Drain ONLY into `turn_still_b.state`, whose watch scopes do NOT include A.
    let _ = turn_still_b
        .state
        .process_workspace_dirty_batch(closed_batch);
    assert!(
        turn_still_b.record(|r| r.engram.carried_checks[0].fence.is_some()),
        "unresolved alias write under closed watch root A must still resolve and fence separately watched B"
    );

    // 17. Ordinary `Modify(Metadata(Permissions))` on a plain scratch parent dir
    //     after a transient delete-pending leaf `PermissionDenied` must NOT
    //     mark a retarget or falsely trigger GlobalLoss once the leaf clears.
    {
        let mut inner = turn_rec.state.inner.lock().unwrap();
        let idx = inner.find_session_index(&turn_rec.session_id).unwrap();
        inner.sessions[idx].engram.carried_checks[0].fence = None;
    }
    let meta_parent_dir = scratch_rec.join("plain-parent-meta");
    fs::create_dir_all(&meta_parent_dir).unwrap();
    let meta_leaf = meta_parent_dir.join("ephemeral.tmp");
    let pending_meta_parent = make_rec_pending();
    TEST_WORKSPACE_WATCH_METADATA_ERROR_PATH.with(|slot| {
        *slot.borrow_mut() = Some((
            normalize_user_facing_path(&meta_leaf),
            std::io::ErrorKind::PermissionDenied,
        ));
    });
    let _ = ingest_workspace_notify_event(
        &pending_meta_parent,
        Ok(NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Any)).add_path(meta_leaf)),
        EngramHost::watcher_arrival_now(),
        now,
    );
    TEST_WORKSPACE_WATCH_METADATA_ERROR_PATH.with(|slot| *slot.borrow_mut() = None);
    let _ = ingest_workspace_notify_event(
        &pending_meta_parent,
        Ok(
            NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Metadata(
                notify::event::MetadataKind::Permissions,
            )))
            .add_path(meta_parent_dir),
        ),
        EngramHost::watcher_arrival_now(),
        now,
    );
    let batch_meta_parent = pending_meta_parent.lock().unwrap().take_at(now);
    let _ = turn_rec
        .state
        .process_workspace_dirty_batch(batch_meta_parent);
    assert!(
        turn_rec.record(|r| r.engram.carried_checks[0].fence.is_none()),
        "Modify(Metadata(Permissions)) on a plain scratch parent must not falsely fence a transient delete-pending leaf"
    );

    // 18. Populated unresolved/missing maps (500 missing + 100 access-error
    //     entries) + 200 duplicate Windows `Modify(Any)` writes on unrelated
    //     plain leaves: O(log N + k) prefix lookup marks zero unrelated entries
    //     and leaves the open check unfenced once errors clear.
    let pending_populated = make_rec_pending();
    let populated_err_dir = scratch_rec.join("populated-err-leaves");
    let populated_plain_dir = scratch_rec.join("populated-plain");
    fs::create_dir_all(&populated_err_dir).unwrap();
    fs::create_dir_all(&populated_plain_dir).unwrap();
    let populated_plain_file = populated_plain_dir.join("hot.tmp");
    fs::write(&populated_plain_file, "hot").unwrap();
    for idx in 0..500 {
        let _ = ingest_workspace_notify_event(
            &pending_populated,
            Ok(NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Data(
                notify::event::DataChange::Any,
            )))
            .add_path(
                scratch_rec
                    .join(format!("pop-missing-{idx:03}"))
                    .join("x.tmp"),
            )),
            EngramHost::watcher_arrival_now(),
            now,
        );
    }
    TEST_WORKSPACE_WATCH_METADATA_ERROR_PREFIX.with(|slot| {
        *slot.borrow_mut() = Some((
            normalize_user_facing_path(&populated_err_dir),
            std::io::ErrorKind::PermissionDenied,
        ));
    });
    for idx in 0..100 {
        let _ = ingest_workspace_notify_event(
            &pending_populated,
            Ok(NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Any))
                .add_path(populated_err_dir.join(format!("err-{idx:03}.tmp")))),
            EngramHost::watcher_arrival_now(),
            now,
        );
    }
    TEST_WORKSPACE_WATCH_METADATA_ERROR_PREFIX.with(|slot| *slot.borrow_mut() = None);
    for _ in 0..200 {
        let _ = ingest_workspace_notify_event(
            &pending_populated,
            Ok(NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Any))
                .add_path(populated_plain_file.clone())),
            EngramHost::watcher_arrival_now(),
            now,
        );
    }
    let batch_populated = pending_populated.lock().unwrap().take_at(now);
    let _ = turn_rec
        .state
        .process_workspace_dirty_batch(batch_populated);
    assert!(
        turn_rec.record(|r| r.engram.carried_checks[0].fence.is_none()),
        "duplicate Windows Modify(Any) writes while unresolved/missing maps are populated must not mark unrelated entries or falsely fence"
    );

    // 19. Closed watch root A with nested `.tmp` segment inside symlinked target
    //     (`A/.tmp/outer/.tmp/file.rs` where `outer -> B/src` and `B/src/.tmp` is
    //     a plain dir): `scratch_ingress_root_components` recovers exact ingress
    //     root A instead of picking the deepest `.tmp` (`A/.tmp/outer`), so
    //     `outer` is still resolved and separately watched B is fenced.
    let (turn_nested_a, wt_nested_a) = ordinary_carried_turn("unresolved-closed-nested-tmp-a");
    let (turn_nested_b, wt_nested_b) = ordinary_carried_turn("unresolved-closed-nested-tmp-b");
    let nested_b_src_tmp = wt_nested_b.join("src").join(".tmp");
    fs::create_dir_all(&nested_b_src_tmp).unwrap();
    fs::write(nested_b_src_tmp.join("file.rs"), "pub fn nested() {}\n").unwrap();
    let nested_scratch_a = wt_nested_a.join(".tmp");
    fs::create_dir_all(&nested_scratch_a).unwrap();
    let nested_outer = nested_scratch_a.join("outer");
    create_dir_alias(&nested_outer, &wt_nested_b.join("src"));
    ordinary_launch_gate(&turn_nested_a, &wt_nested_a, false);
    ordinary_launch_gate(&turn_nested_b, &wt_nested_b, false);
    let mut nested_roots: Vec<PathBuf> = collect_workspace_file_watch_scopes(&turn_nested_a.state)
        .into_iter()
        .chain(collect_workspace_file_watch_scopes(&turn_nested_b.state))
        .map(|s| s.root_path)
        .collect();
    nested_roots.sort();
    nested_roots.dedup();
    let (nested_live, nested_active) = {
        let inner = turn_nested_a.state.inner.lock().unwrap();
        (
            Arc::clone(&inner.workspace_watch_live_roots),
            Arc::clone(&inner.workspace_watch_has_active_checks),
        )
    };
    let mut nested_pending = WorkspacePendingChanges::default();
    nested_pending.watch_roots = nested_roots;
    nested_pending.live_watch_roots = Some(nested_live);
    nested_pending.has_active_engram_checks = Some(nested_active);
    let nested_pending = Mutex::new(nested_pending);
    TEST_WORKSPACE_WATCH_METADATA_ERROR_PATH.with(|slot| {
        *slot.borrow_mut() = Some((
            normalize_user_facing_path(&nested_outer),
            std::io::ErrorKind::PermissionDenied,
        ));
    });
    let _ = ingest_workspace_notify_event(
        &nested_pending,
        Ok(NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Data(
            notify::event::DataChange::Any,
        )))
        .add_path(nested_outer.join(".tmp").join("file.rs"))),
        EngramHost::watcher_arrival_now(),
        now,
    );
    TEST_WORKSPACE_WATCH_METADATA_ERROR_PATH.with(|slot| *slot.borrow_mut() = None);
    let (nested_batch, nested_tracks) = nested_pending.lock().unwrap().take_at_for_drain(now);
    // Drain ONLY into `turn_nested_b.state` (A is no longer a watched scope).
    let _ = turn_nested_b
        .state
        .process_workspace_dirty_batch_with_retarget(
            nested_batch,
            Some(&nested_pending),
            nested_tracks,
        );
    assert!(
        turn_nested_b.record(|r| r.engram.carried_checks[0].fence.is_some()),
        "closed watch root A with nested `.tmp` inside symlinked target must recover exact ingress root A and fence B"
    );

    // 20. Post-`take_at_for_drain` retarget interleaving: retarget arrives in
    //     `pending` AFTER `take_at_for_drain` and BEFORE drain retries disk I/O.
    //     `scratch_in_flight_drains` keeps `scratch_retarget_log` active so drain
    //     sees the post-take retarget, settles via GlobalLoss (fencing A), and
    //     clears the log when the drain guard drops.
    let (turn_pt_a, wt_pt_a) = ordinary_carried_turn("unresolved-post-take-a");
    let (turn_pt_b, wt_pt_b) = ordinary_carried_turn("unresolved-post-take-b");
    let pt_src_a = wt_pt_a.join("src");
    let pt_src_b = wt_pt_b.join("src");
    fs::create_dir_all(&pt_src_a).unwrap();
    fs::create_dir_all(&pt_src_b).unwrap();
    fs::write(pt_src_a.join("lib.rs"), "pub fn pta() {}\n").unwrap();
    fs::write(pt_src_b.join("lib.rs"), "pub fn ptb() {}\n").unwrap();
    let pt_scratch = wt_pt_a.join(".tmp");
    fs::create_dir_all(&pt_scratch).unwrap();
    let pt_alias = pt_scratch.join("post-take-alias");
    create_dir_alias(&pt_alias, &pt_src_a);
    ordinary_launch_gate(&turn_pt_a, &wt_pt_a, false);
    ordinary_launch_gate(&turn_pt_b, &wt_pt_b, false);
    let mut pt_roots: Vec<PathBuf> = collect_workspace_file_watch_scopes(&turn_pt_a.state)
        .into_iter()
        .chain(collect_workspace_file_watch_scopes(&turn_pt_b.state))
        .map(|s| s.root_path)
        .collect();
    pt_roots.sort();
    pt_roots.dedup();
    let (pt_live, pt_active) = {
        let inner = turn_pt_a.state.inner.lock().unwrap();
        (
            Arc::clone(&inner.workspace_watch_live_roots),
            Arc::clone(&inner.workspace_watch_has_active_checks),
        )
    };
    let mut pt_pending = WorkspacePendingChanges::default();
    pt_pending.watch_roots = pt_roots;
    pt_pending.live_watch_roots = Some(pt_live);
    pt_pending.has_active_engram_checks = Some(pt_active);
    let pt_pending = Mutex::new(pt_pending);
    TEST_WORKSPACE_WATCH_METADATA_ERROR_PATH.with(|slot| {
        *slot.borrow_mut() = Some((
            normalize_user_facing_path(&pt_alias),
            std::io::ErrorKind::PermissionDenied,
        ));
    });
    let _ = ingest_workspace_notify_event(
        &pt_pending,
        Ok(NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Data(
            notify::event::DataChange::Any,
        )))
        .add_path(pt_alias.join("lib.rs"))),
        EngramHost::watcher_arrival_now(),
        now,
    );
    TEST_WORKSPACE_WATCH_METADATA_ERROR_PATH.with(|slot| *slot.borrow_mut() = None);
    let (pt_batch, pt_drain) = pt_pending.lock().unwrap().take_at_for_drain(now);
    assert!(
        pt_drain.is_some(),
        "unverified scratch batch must arm in-flight retarget tracking"
    );
    // Retarget `pt_alias` from A to B AFTER `take_at_for_drain` and BEFORE drain runs!
    remove_dir_alias(&pt_alias);
    create_dir_alias(&pt_alias, &pt_src_b);
    let _ = ingest_workspace_notify_event(
        &pt_pending,
        Ok(NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Any)).add_path(pt_alias)),
        EngramHost::watcher_arrival_now(),
        now,
    );
    let _ = turn_pt_a.state.process_workspace_dirty_batch_with_retarget(
        pt_batch,
        Some(&pt_pending),
        pt_drain,
    );
    assert!(
        turn_pt_a.record(|r| r.engram.carried_checks[0].fence.is_some()),
        "retarget arriving after take_at_for_drain and before drain retry must settle via GlobalLoss and fence A"
    );
    assert!(
        !pt_pending
            .lock()
            .unwrap()
            .scratch_retarget_tracking_active(),
        "in-flight drain guard must disarm retarget tracking after drain finishes"
    );

    // 21. Cross-scratch-root retarget: `A/.tmp/outer -> B/.tmp` and
    //     `B/.tmp/link -> C/src` retargeted to `D/src` via `RootScratch(B)`
    //     event on `B/.tmp/link` (Windows `Modify(Any)`): hop-by-hop walker
    //     checks `B/.tmp/link` in `scratch_retarget_log` and settles via
    //     GlobalLoss so C is fenced instead of being missed.
    let (turn_xs_a, wt_xs_a) = ordinary_carried_turn("unresolved-cross-scratch-a");
    let (turn_xs_b, wt_xs_b) = ordinary_carried_turn("unresolved-cross-scratch-b");
    let (turn_xs_c, wt_xs_c) = ordinary_carried_turn("unresolved-cross-scratch-c");
    let (turn_xs_d, wt_xs_d) = ordinary_carried_turn("unresolved-cross-scratch-d");
    let xs_src_c = wt_xs_c.join("src");
    let xs_src_d = wt_xs_d.join("src");
    fs::create_dir_all(&xs_src_c).unwrap();
    fs::create_dir_all(&xs_src_d).unwrap();
    fs::write(xs_src_c.join("lib.rs"), "pub fn xsc() {}\n").unwrap();
    fs::write(xs_src_d.join("lib.rs"), "pub fn xsd() {}\n").unwrap();
    let xs_scratch_b = wt_xs_b.join(".tmp");
    fs::create_dir_all(&xs_scratch_b).unwrap();
    let xs_link_b = xs_scratch_b.join("link");
    create_dir_alias(&xs_link_b, &xs_src_c);
    let xs_scratch_a = wt_xs_a.join(".tmp");
    fs::create_dir_all(&xs_scratch_a).unwrap();
    let xs_outer_a = xs_scratch_a.join("outer");
    create_dir_alias(&xs_outer_a, &xs_scratch_b);
    ordinary_launch_gate(&turn_xs_a, &wt_xs_a, false);
    ordinary_launch_gate(&turn_xs_b, &wt_xs_b, false);
    ordinary_launch_gate(&turn_xs_c, &wt_xs_c, false);
    ordinary_launch_gate(&turn_xs_d, &wt_xs_d, false);
    let mut xs_roots: Vec<PathBuf> = collect_workspace_file_watch_scopes(&turn_xs_a.state)
        .into_iter()
        .chain(collect_workspace_file_watch_scopes(&turn_xs_b.state))
        .chain(collect_workspace_file_watch_scopes(&turn_xs_c.state))
        .chain(collect_workspace_file_watch_scopes(&turn_xs_d.state))
        .map(|s| s.root_path)
        .collect();
    xs_roots.sort();
    xs_roots.dedup();
    let (xs_live, xs_active) = {
        let inner = turn_xs_a.state.inner.lock().unwrap();
        (
            Arc::clone(&inner.workspace_watch_live_roots),
            Arc::clone(&inner.workspace_watch_has_active_checks),
        )
    };
    let mut xs_pending = WorkspacePendingChanges::default();
    xs_pending.watch_roots = xs_roots;
    xs_pending.live_watch_roots = Some(xs_live);
    xs_pending.has_active_engram_checks = Some(xs_active);
    let xs_pending = Mutex::new(xs_pending);
    TEST_WORKSPACE_WATCH_METADATA_ERROR_PATH.with(|slot| {
        *slot.borrow_mut() = Some((
            normalize_user_facing_path(&xs_outer_a),
            std::io::ErrorKind::PermissionDenied,
        ));
    });
    let _ = ingest_workspace_notify_event(
        &xs_pending,
        Ok(NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Data(
            notify::event::DataChange::Any,
        )))
        .add_path(xs_outer_a.join("link").join("lib.rs"))),
        EngramHost::watcher_arrival_now(),
        now,
    );
    TEST_WORKSPACE_WATCH_METADATA_ERROR_PATH.with(|slot| *slot.borrow_mut() = None);
    // Retarget `B/.tmp/link` from C to D and deliver ONLY a `RootScratch(B)` `Modify(Any)` event!
    remove_dir_alias(&xs_link_b);
    create_dir_alias(&xs_link_b, &xs_src_d);
    let _ = ingest_workspace_notify_event(
        &xs_pending,
        Ok(NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Any)).add_path(xs_link_b)),
        EngramHost::watcher_arrival_now(),
        now,
    );
    let (xs_batch, xs_tracks) = xs_pending.lock().unwrap().take_at_for_drain(now);
    let _ = turn_xs_c.state.process_workspace_dirty_batch_with_retarget(
        xs_batch,
        Some(&xs_pending),
        xs_tracks,
    );
    assert!(
        turn_xs_c.record(|r| r.engram.carried_checks[0].fence.is_some()),
        "cross-scratch-root retarget of B/.tmp/link from C to D must settle via GlobalLoss and fence C"
    );

    // 22. Path-scoped isolation: unrelated `Observe` `Modify(Any)` and `Create`
    //     in repo B while `A/.tmp/alias/lib.rs` (`alias -> A/src`) recovers from
    //     `PermissionDenied` must fence A ONLY and must NOT escalate to
    //     GlobalLoss or falsely fence untouched repo C.
    let (turn_iso_a, wt_iso_a) = ordinary_carried_turn("unresolved-iso-a");
    let (turn_iso_b, wt_iso_b) = ordinary_carried_turn("unresolved-iso-b");
    let (turn_iso_c, wt_iso_c) = ordinary_carried_turn("unresolved-iso-c");
    let iso_src_a = wt_iso_a.join("src");
    let iso_src_b = wt_iso_b.join("src");
    let iso_src_c = wt_iso_c.join("src");
    fs::create_dir_all(&iso_src_a).unwrap();
    fs::create_dir_all(&iso_src_b).unwrap();
    fs::create_dir_all(&iso_src_c).unwrap();
    fs::write(iso_src_a.join("lib.rs"), "pub fn isoa() {}\n").unwrap();
    fs::write(iso_src_b.join("unrelated.rs"), "pub fn isob() {}\n").unwrap();
    fs::write(iso_src_c.join("lib.rs"), "pub fn isoc() {}\n").unwrap();
    let iso_scratch_a = wt_iso_a.join(".tmp");
    fs::create_dir_all(&iso_scratch_a).unwrap();
    let iso_alias_a = iso_scratch_a.join("alias");
    create_dir_alias(&iso_alias_a, &iso_src_a);
    ordinary_launch_gate(&turn_iso_a, &wt_iso_a, false);
    ordinary_launch_gate(&turn_iso_b, &wt_iso_b, false);
    ordinary_launch_gate(&turn_iso_c, &wt_iso_c, false);
    let mut iso_roots: Vec<PathBuf> = collect_workspace_file_watch_scopes(&turn_iso_a.state)
        .into_iter()
        .chain(collect_workspace_file_watch_scopes(&turn_iso_b.state))
        .chain(collect_workspace_file_watch_scopes(&turn_iso_c.state))
        .map(|s| s.root_path)
        .collect();
    iso_roots.sort();
    iso_roots.dedup();
    let (iso_live, iso_active) = {
        let inner = turn_iso_a.state.inner.lock().unwrap();
        (
            Arc::clone(&inner.workspace_watch_live_roots),
            Arc::clone(&inner.workspace_watch_has_active_checks),
        )
    };
    let mut iso_pending = WorkspacePendingChanges::default();
    iso_pending.watch_roots = iso_roots;
    iso_pending.live_watch_roots = Some(iso_live);
    iso_pending.has_active_engram_checks = Some(iso_active);
    let iso_pending = Mutex::new(iso_pending);
    TEST_WORKSPACE_WATCH_METADATA_ERROR_PATH.with(|slot| {
        *slot.borrow_mut() = Some((
            normalize_user_facing_path(&iso_alias_a),
            std::io::ErrorKind::PermissionDenied,
        ));
    });
    let _ = ingest_workspace_notify_event(
        &iso_pending,
        Ok(NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Data(
            notify::event::DataChange::Any,
        )))
        .add_path(iso_alias_a.join("lib.rs"))),
        EngramHost::watcher_arrival_now(),
        now,
    );
    TEST_WORKSPACE_WATCH_METADATA_ERROR_PATH.with(|slot| *slot.borrow_mut() = None);
    // Unrelated Observe Modify(Any) + Create in repo B.
    let _ = ingest_workspace_notify_event(
        &iso_pending,
        Ok(NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Any))
            .add_path(iso_src_b.join("unrelated.rs"))),
        EngramHost::watcher_arrival_now(),
        now,
    );
    let _ = ingest_workspace_notify_event(
        &iso_pending,
        Ok(
            NotifyEvent::new(NotifyEventKind::Create(notify::event::CreateKind::File))
                .add_path(iso_src_b.join("new.rs")),
        ),
        EngramHost::watcher_arrival_now(),
        now,
    );
    let (iso_batch, iso_drain) = iso_pending.lock().unwrap().take_at_for_drain(now);
    let _ = turn_iso_a
        .state
        .process_workspace_dirty_batch_with_retarget(iso_batch.clone(), Some(&iso_pending), None);
    let _ = turn_iso_c
        .state
        .process_workspace_dirty_batch_with_retarget(iso_batch, Some(&iso_pending), iso_drain);
    assert!(
        turn_iso_a.record(|r| r.engram.carried_checks[0].fence.is_some()),
        "recovered A/.tmp/alias/lib.rs must fence A"
    );
    assert!(
        turn_iso_c.record(|r| r.engram.carried_checks[0].fence.is_none()),
        "unrelated Observe Modify(Any)/Create in repo B must NOT escalate A's recovered alias to GlobalLoss on untouched repo C"
    );

    // 23. Windows parent-directory `Modify(Any)` on a plain scratch directory
    //     after a transient delete-pending leaf `PermissionDenied` must NOT
    //     falsely trigger GlobalLoss once the leaf clears to NotFound/plain,
    //     WHEREAS Windows `Modify(Any)` on a real symlink parent retargeted
    //     from A to B MUST still trigger GlobalLoss and fence A.
    {
        let mut inner = turn_rec.state.inner.lock().unwrap();
        let idx = inner.find_session_index(&turn_rec.session_id).unwrap();
        inner.sessions[idx].engram.carried_checks[0].fence = None;
    }
    let any_parent_dir = scratch_rec.join("plain-parent-modify-any");
    fs::create_dir_all(&any_parent_dir).unwrap();
    let any_leaf = any_parent_dir.join("ephemeral.tmp");
    let pending_any_parent = make_rec_pending();
    TEST_WORKSPACE_WATCH_METADATA_ERROR_PATH.with(|slot| {
        *slot.borrow_mut() = Some((
            normalize_user_facing_path(&any_leaf),
            std::io::ErrorKind::PermissionDenied,
        ));
    });
    let _ = ingest_workspace_notify_event(
        &pending_any_parent,
        Ok(NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Any)).add_path(any_leaf)),
        EngramHost::watcher_arrival_now(),
        now,
    );
    TEST_WORKSPACE_WATCH_METADATA_ERROR_PATH.with(|slot| *slot.borrow_mut() = None);
    let _ = ingest_workspace_notify_event(
        &pending_any_parent,
        Ok(NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Any)).add_path(any_parent_dir)),
        EngramHost::watcher_arrival_now(),
        now,
    );
    let (batch_any_parent, tracks_any_parent) =
        pending_any_parent.lock().unwrap().take_at_for_drain(now);
    let _ = turn_rec.state.process_workspace_dirty_batch_with_retarget(
        batch_any_parent,
        Some(&pending_any_parent),
        tracks_any_parent,
    );
    assert!(
        turn_rec.record(|r| r.engram.carried_checks[0].fence.is_none()),
        "Windows Modify(Any) on a plain scratch parent dir must not falsely fence a cleared transient access-error leaf"
    );

    // Positive counterpart: symlink parent retargeted via Windows `Modify(Any)`
    // (`FSCTL_SET_REPARSE_POINT`) while descendant hit transient `PermissionDenied`.
    let (turn_ma_a, wt_ma_a) = ordinary_carried_turn("unresolved-link-modany-a");
    let (turn_ma_b, wt_ma_b) = ordinary_carried_turn("unresolved-link-modany-b");
    let ma_src_a = wt_ma_a.join("src");
    let ma_src_b = wt_ma_b.join("src");
    fs::create_dir_all(&ma_src_a).unwrap();
    fs::create_dir_all(&ma_src_b).unwrap();
    fs::write(ma_src_a.join("lib.rs"), "pub fn maa() {}\n").unwrap();
    fs::write(ma_src_b.join("lib.rs"), "pub fn mab() {}\n").unwrap();
    let ma_scratch = wt_ma_a.join(".tmp");
    fs::create_dir_all(&ma_scratch).unwrap();
    let ma_alias = ma_scratch.join("link-modany");
    create_dir_alias(&ma_alias, &ma_src_a);
    ordinary_launch_gate(&turn_ma_a, &wt_ma_a, false);
    ordinary_launch_gate(&turn_ma_b, &wt_ma_b, false);
    let mut ma_roots: Vec<PathBuf> = collect_workspace_file_watch_scopes(&turn_ma_a.state)
        .into_iter()
        .chain(collect_workspace_file_watch_scopes(&turn_ma_b.state))
        .map(|s| s.root_path)
        .collect();
    ma_roots.sort();
    ma_roots.dedup();
    let (ma_live, ma_active) = {
        let inner = turn_ma_a.state.inner.lock().unwrap();
        (
            Arc::clone(&inner.workspace_watch_live_roots),
            Arc::clone(&inner.workspace_watch_has_active_checks),
        )
    };
    let mut ma_pending = WorkspacePendingChanges::default();
    ma_pending.watch_roots = ma_roots;
    ma_pending.live_watch_roots = Some(ma_live);
    ma_pending.has_active_engram_checks = Some(ma_active);
    let ma_pending = Mutex::new(ma_pending);
    TEST_WORKSPACE_WATCH_METADATA_ERROR_PATH.with(|slot| {
        *slot.borrow_mut() = Some((
            normalize_user_facing_path(&ma_alias),
            std::io::ErrorKind::PermissionDenied,
        ));
    });
    let _ = ingest_workspace_notify_event(
        &ma_pending,
        Ok(NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Data(
            notify::event::DataChange::Any,
        )))
        .add_path(ma_alias.join("lib.rs"))),
        EngramHost::watcher_arrival_now(),
        now,
    );
    TEST_WORKSPACE_WATCH_METADATA_ERROR_PATH.with(|slot| *slot.borrow_mut() = None);
    remove_dir_alias(&ma_alias);
    create_dir_alias(&ma_alias, &ma_src_b);
    let _ = ingest_workspace_notify_event(
        &ma_pending,
        Ok(NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Any)).add_path(ma_alias)),
        EngramHost::watcher_arrival_now(),
        now,
    );
    let (ma_batch, ma_tracks) = ma_pending.lock().unwrap().take_at_for_drain(now);
    let _ = turn_ma_a.state.process_workspace_dirty_batch_with_retarget(
        ma_batch,
        Some(&ma_pending),
        ma_tracks,
    );
    assert!(
        turn_ma_a.record(|r| r.engram.carried_checks[0].fence.is_some()),
        "Windows Modify(Any) retarget on a real symlink parent must settle via GlobalLoss and fence A"
    );

    // (k) Alias-only burst early-drain pressure: >64 confirmed aliases with
    // zero plain `.tmp/` churn (`scratch_roots.is_empty()`) must trigger early
    // drain immediately via confirmed-alias overflow while obeying the 250ms cooldown.
    let pending_alias_burst = make_pending();
    for idx in 0..70 {
        let _ = ingest_workspace_notify_event(
            &pending_alias_burst,
            Ok(NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Data(
                notify::event::DataChange::Any,
            )))
            .add_path(alias_a.join(format!("cross-{idx:02}.rs")))),
            EngramHost::watcher_arrival_now(),
            now,
        );
    }
    {
        let mut guard = pending_alias_burst.lock().unwrap();
        assert!(
            guard.scratch_roots.is_empty(),
            "alias-only burst should leave scratch_roots empty"
        );
        assert!(
            guard.due(now),
            "confirmed-alias overflow (>64 aliases) must trigger early drain even when scratch_roots is empty"
        );
        let _ = guard.take_at(now);
    }
    let soon = now + Duration::from_millis(50);
    for idx in 0..70 {
        let _ = ingest_workspace_notify_event(
            &pending_alias_burst,
            Ok(NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Data(
                notify::event::DataChange::Any,
            )))
            .add_path(alias_a.join(format!("cross-{idx:02}.rs")))),
            EngramHost::watcher_arrival_now(),
            soon,
        );
    }
    assert!(
        !pending_alias_burst.lock().unwrap().due(soon),
        "consecutive alias-only early drain within 250ms cooldown must be rate-limited"
    );
    assert!(
        pending_alias_burst
            .lock()
            .unwrap()
            .due(now + Duration::from_millis(250)),
        "alias-only early drain must resume once the 250ms cooldown expires"
    );
}

#[test]
fn post_collapse_spillover_plain_prefix_memo_bounds_callback_syscalls_and_invalidates_on_namespace_events()
 {
    let (turn, worktree) = ordinary_carried_turn("spillover-plain-memo");
    let src_dir = worktree.join("src");
    fs::create_dir_all(&src_dir).unwrap();
    fs::write(src_dir.join("lib.rs"), "pub fn memo() {}\n").unwrap();
    let scratch_root = worktree.join(".tmp");
    let deep_deps = scratch_root
        .join("target")
        .join("debug")
        .join("deps")
        .join("sub");
    fs::create_dir_all(&deep_deps).unwrap();
    let mut deep_files = Vec::new();
    for idx in 0..20 {
        let file = deep_deps.join(format!("crate-{idx:02}.o"));
        fs::write(&file, "obj").unwrap();
        deep_files.push(file);
    }

    ordinary_launch_gate(&turn, &worktree, false);
    let scopes = collect_workspace_file_watch_scopes(&turn.state);
    let (live_roots, has_active_checks) = {
        let inner = turn.state.inner.lock().unwrap();
        (
            Arc::clone(&inner.workspace_watch_live_roots),
            Arc::clone(&inner.workspace_watch_has_active_checks),
        )
    };
    let mut pending = WorkspacePendingChanges::default();
    pending.watch_roots = scopes.iter().map(|scope| scope.root_path.clone()).collect();
    pending.live_watch_roots = Some(live_roots);
    pending.has_active_engram_checks = Some(has_active_checks);
    let pending = Mutex::new(pending);
    let now = std::time::Instant::now();

    // 0. Pre-collapse sustained duplicate churn:
    // - 2,000 `Modify(Data)` writes cycling across 20 deep plain files + 200
    //   `Create(File)` events below collapse pressure incur O(unique files +
    //   unique dirs) syscalls total (<= 30 across ingress AND drain).
    // - 200 Windows `Modify(Any)` writes cycling across those 20 depth-6 files
    //   skip ALL repeated ancestor directory walks (<= 210 calls: 1 leaf probe
    //   per `Modify(Any)` + 0 repeated ancestor probes, vs 200 * 6 = 1,200+).
    TEST_WORKSPACE_WATCH_SYMLINK_METADATA_CALLS.with(|c| c.set(0));
    for step in 0..2_000 {
        let file = &deep_files[step % deep_files.len()];
        let _ = ingest_workspace_notify_event(
            &pending,
            Ok(NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Data(
                notify::event::DataChange::Any,
            )))
            .add_path(file.clone())),
            EngramHost::watcher_arrival_now(),
            now,
        );
    }
    for idx in 0..200 {
        let _ = ingest_workspace_notify_event(
            &pending,
            Ok(
                NotifyEvent::new(NotifyEventKind::Create(notify::event::CreateKind::File))
                    .add_path(deep_deps.join(format!("ephemeral-{idx:03}.tmp"))),
            ),
            EngramHost::watcher_arrival_now(),
            now,
        );
    }
    let pre_collapse_batch = pending.lock().unwrap().take_at(now);
    let pre_collapse_pub = turn.state.process_workspace_dirty_batch(pre_collapse_batch);
    let pre_collapse_calls = TEST_WORKSPACE_WATCH_SYMLINK_METADATA_CALLS.with(|c| c.get());
    assert!(pre_collapse_pub.is_empty());
    assert!(
        pre_collapse_calls <= 30,
        "2,000 duplicate plain Modify(Data) + 200 Create(File) events + drain must stay <= 30 symlink_metadata calls, got {pre_collapse_calls}"
    );
    TEST_WORKSPACE_WATCH_SYMLINK_METADATA_CALLS.with(|c| c.set(0));
    for step in 0..200 {
        let file = &deep_files[step % deep_files.len()];
        let _ = ingest_workspace_notify_event(
            &pending,
            Ok(NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Any)).add_path(file.clone())),
            EngramHost::watcher_arrival_now(),
            now,
        );
    }
    let win_modify_batch = pending.lock().unwrap().take_at(now);
    let win_modify_pub = turn.state.process_workspace_dirty_batch(win_modify_batch);
    let win_modify_calls = TEST_WORKSPACE_WATCH_SYMLINK_METADATA_CALLS.with(|c| c.get());
    assert!(win_modify_pub.is_empty());
    assert!(
        win_modify_calls <= 210,
        "200 depth-6 Windows Modify(Any) writes must avoid repeated ancestor walks (<= 210 calls vs 1,200+ uncached), got {win_modify_calls}"
    );

    // 0b. Cache-warm in-place file reparse conversion + pre-drain retarget/remove
    // AND plain-write -> remove -> symlink-B regressions:
    // (1) Warm plain file `warm_leaf` -> convert in-place to file symlink -> A/src/lib.rs
    //     -> deliver `Modify(Any)` -> THEN retarget `warm_leaf` to B/src/lib.rs BEFORE
    //     drain: delivery-time leaf inspection captures A immediately so A is fenced
    //     and B is NOT falsely fenced.
    // (2) Warm plain file `plain_leaf` -> deliver `Modify(Any)` while plain -> THEN
    //     delete and replace with file symlink -> B/src/lib.rs BEFORE drain: earlier
    //     plain write stays `scratch_plain_verified` and must NOT falsely fence B.
    let (turn_rep_a, wt_rep_a) = ordinary_carried_turn("spillover-warm-file-reparse-a");
    let (turn_rep_b, wt_rep_b) = ordinary_carried_turn("spillover-warm-file-reparse-b");
    let src_rep_a = wt_rep_a.join("src");
    let src_rep_b = wt_rep_b.join("src");
    fs::create_dir_all(&src_rep_a).unwrap();
    fs::create_dir_all(&src_rep_b).unwrap();
    let target_rep_a = src_rep_a.join("lib.rs");
    let target_rep_b = src_rep_b.join("lib.rs");
    fs::write(&target_rep_a, "pub fn rep_a() {}\n").unwrap();
    fs::write(&target_rep_b, "pub fn rep_b() {}\n").unwrap();
    let scratch_rep = wt_rep_a.join(".tmp");
    fs::create_dir_all(&scratch_rep).unwrap();
    let warm_leaf = scratch_rep.join("warm-reparse-leaf.rs");
    let plain_leaf = scratch_rep.join("plain-then-symlink.rs");
    fs::write(&warm_leaf, "").unwrap();
    fs::write(&plain_leaf, "plain").unwrap();
    ordinary_launch_gate(&turn_rep_a, &wt_rep_a, false);
    ordinary_launch_gate(&turn_rep_b, &wt_rep_b, false);
    let mut rep_roots: Vec<PathBuf> = collect_workspace_file_watch_scopes(&turn_rep_a.state)
        .into_iter()
        .chain(collect_workspace_file_watch_scopes(&turn_rep_b.state))
        .map(|s| s.root_path)
        .collect();
    rep_roots.sort();
    rep_roots.dedup();
    let (live_rep, active_rep) = {
        let inner = turn_rep_a.state.inner.lock().unwrap();
        (
            Arc::clone(&inner.workspace_watch_live_roots),
            Arc::clone(&inner.workspace_watch_has_active_checks),
        )
    };
    let mut pending_rep = WorkspacePendingChanges::default();
    pending_rep.watch_roots = rep_roots;
    pending_rep.live_watch_roots = Some(live_rep);
    pending_rep.has_active_engram_checks = Some(active_rep);
    let pending_rep = Mutex::new(pending_rep);
    // Warm both files in the plain-file memo.
    let _ = ingest_workspace_notify_event(
        &pending_rep,
        Ok(NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Data(
            notify::event::DataChange::Any,
        )))
        .add_path(warm_leaf.clone())),
        EngramHost::watcher_arrival_now(),
        now,
    );
    let _ = ingest_workspace_notify_event(
        &pending_rep,
        Ok(NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Any)).add_path(plain_leaf.clone())),
        EngramHost::watcher_arrival_now(),
        now,
    );
    fs::remove_file(&warm_leaf).unwrap();
    #[cfg(unix)]
    let warm_reparse_created = std::os::unix::fs::symlink(&target_rep_a, &warm_leaf).is_ok();
    #[cfg(windows)]
    let warm_reparse_created =
        std::os::windows::fs::symlink_file(&target_rep_a, &warm_leaf).is_ok();
    if warm_reparse_created {
        // 1. Write through converted `warm_leaf -> A` via `Modify(Any)` without Create/Remove.
        let _ = ingest_workspace_notify_event(
            &pending_rep,
            Ok(NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Any))
                .add_path(warm_leaf.clone())),
            EngramHost::watcher_arrival_now(),
            now,
        );
        // Retarget `warm_leaf` to B BEFORE drain (and emit Remove + Create).
        fs::remove_file(&warm_leaf).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&target_rep_b, &warm_leaf).unwrap();
        #[cfg(windows)]
        std::os::windows::fs::symlink_file(&target_rep_b, &warm_leaf).unwrap();
        let _ = ingest_workspace_notify_event(
            &pending_rep,
            Ok(NotifyEvent::new(NotifyEventKind::Remove(RemoveKind::File))
                .add_path(warm_leaf.clone())),
            EngramHost::watcher_arrival_now(),
            now,
        );
        let _ = ingest_workspace_notify_event(
            &pending_rep,
            Ok(
                NotifyEvent::new(NotifyEventKind::Create(notify::event::CreateKind::File))
                    .add_path(warm_leaf.clone()),
            ),
            EngramHost::watcher_arrival_now(),
            now,
        );
        // 2. Replace `plain_leaf` (which had only a plain `Modify(Any)`) with symlink -> B BEFORE drain.
        fs::remove_file(&plain_leaf).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&target_rep_b, &plain_leaf).unwrap();
        #[cfg(windows)]
        std::os::windows::fs::symlink_file(&target_rep_b, &plain_leaf).unwrap();
        let _ = ingest_workspace_notify_event(
            &pending_rep,
            Ok(NotifyEvent::new(NotifyEventKind::Remove(RemoveKind::File))
                .add_path(plain_leaf.clone())),
            EngramHost::watcher_arrival_now(),
            now,
        );
        let _ = ingest_workspace_notify_event(
            &pending_rep,
            Ok(
                NotifyEvent::new(NotifyEventKind::Create(notify::event::CreateKind::File))
                    .add_path(plain_leaf.clone()),
            ),
            EngramHost::watcher_arrival_now(),
            now,
        );
        for ordinal in 0..600 {
            let _ = ingest_workspace_notify_event(
                &pending_rep,
                Ok(NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Data(
                    notify::event::DataChange::Any,
                )))
                .add_path(scratch_rep.join(format!("warm-collapse-{ordinal:03}.tmp")))),
                EngramHost::watcher_arrival_now(),
                now,
            );
        }
        let batch_rep = pending_rep.lock().unwrap().take_at(now);
        let pub_rep_a = turn_rep_a
            .state
            .process_workspace_dirty_batch(batch_rep.clone());
        let pub_rep_b = turn_rep_b.state.process_workspace_dirty_batch(batch_rep);
        assert!(pub_rep_a.is_empty() && pub_rep_b.is_empty());
        assert!(
            turn_rep_a.record(|r| r.engram.carried_checks[0].fence.is_some()),
            "warm plain file converted in-place to alias A, written via Modify(Any), and retargeted to B before drain must fence A"
        );
        assert!(
            turn_rep_b.record(|r| r.engram.carried_checks[0].fence.is_none()),
            "neither retargeted warm_leaf nor earlier plain_leaf write replaced by symlink B before drain may falsely fence B"
        );
    }

    // 1. Collapse `.tmp` with 600 plain files.
    for ordinal in 0..600 {
        let _ = ingest_workspace_notify_event(
            &pending,
            Ok(NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Data(
                notify::event::DataChange::Any,
            )))
            .add_path(scratch_root.join(format!("collapse-{ordinal:03}.tmp")))),
            EngramHost::watcher_arrival_now(),
            now,
        );
    }

    // Deliver 200 post-collapse `Modify(Data)` writes cycling over 20 deep files
    // at depth 6 (`.tmp/target/debug/deps/sub/crate-XX.o`). Both shared ancestor
    // dirs and repeated plain leaf files are memoized in separate bounded maps
    // (<= 30 calls total, and leaves never consume directory prefix capacity).
    TEST_WORKSPACE_WATCH_SYMLINK_METADATA_CALLS.with(|c| c.set(0));
    for step in 0..200 {
        let file = &deep_files[step % deep_files.len()];
        let _ = ingest_workspace_notify_event(
            &pending,
            Ok(NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Data(
                notify::event::DataChange::Any,
            )))
            .add_path(file.clone())),
            EngramHost::watcher_arrival_now(),
            now,
        );
    }
    let post_collapse_calls = TEST_WORKSPACE_WATCH_SYMLINK_METADATA_CALLS.with(|c| c.get());
    assert!(
        post_collapse_calls <= 30,
        "post-collapse spillover plain-dir + plain-file memos must bound 200 depth-6 Modify(Data) writes across 20 files to <= 30 symlink_metadata calls, got {post_collapse_calls}"
    );
    assert!(
        pending.lock().unwrap().scratch_plain_prefix_count <= 8,
        "leaf files must never consume directory-only plain-prefix memo capacity"
    );

    // Verify exact native PathBuf matching: memoizing `.tmp/target/debug/deps`
    // must NOT satisfy an alternate-case spelling `.tmp/target/debug/Deps`.
    {
        let guard = pending.lock().unwrap();
        assert!(guard.scratch_plain_prefix_contains(&deep_deps));
        assert!(
            !guard.scratch_plain_prefix_contains(
                &scratch_root
                    .join("target")
                    .join("debug")
                    .join("deps")
                    .join("Sub")
            ),
            "plain-prefix memo lookup must use exact native PathBuf equality, never case-folded matches"
        );
    }

    // Replace one previously memoized plain dir `.tmp/target/debug/swap` with a
    // symlink/junction to `src`:
    // 1. Delivering `Create(Folder)` on `swap` alone must invalidate the memo
    //    WITHOUT falsely fencing `src` before any descendant write arrives.
    // 2. Delivering a descendant write `swap/lib.rs` must then re-probe `swap`,
    //    discover the link, and fence the open check.
    let swap_dir = scratch_root.join("target").join("debug").join("swap");
    fs::create_dir_all(&swap_dir).unwrap();
    let swap_file = swap_dir.join("lib.rs");
    fs::write(&swap_file, "plain").unwrap();
    let _ = ingest_workspace_notify_event(
        &pending,
        Ok(NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Data(
            notify::event::DataChange::Any,
        )))
        .add_path(swap_file.clone())),
        EngramHost::watcher_arrival_now(),
        now,
    );
    assert!(
        pending
            .lock()
            .unwrap()
            .scratch_plain_prefix_contains(&swap_dir),
        "plain swap dir must be memoized before replacement"
    );
    fs::remove_dir_all(&swap_dir).unwrap();
    #[cfg(windows)]
    {
        let output = Command::new("cmd")
            .args(["/d", "/c", "mklink", "/J"])
            .arg(&swap_dir)
            .arg(&src_dir)
            .output()
            .expect("create replacement junction");
        assert!(output.status.success());
    }
    #[cfg(unix)]
    std::os::unix::fs::symlink(&src_dir, &swap_dir).unwrap();

    // First test `Modify(Any)` (Windows in-place FSCTL_SET_REPARSE_POINT signal):
    // must invalidate the memoized plain dir without fencing on its own.
    let _ = ingest_workspace_notify_event(
        &pending,
        Ok(NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Any)).add_path(swap_dir.clone())),
        EngramHost::watcher_arrival_now(),
        now,
    );
    assert!(
        !pending
            .lock()
            .unwrap()
            .scratch_plain_prefix_contains(&swap_dir),
        "Modify(Any) on scratch dir must invalidate its plain-prefix memo entry"
    );
    // Also test `Create(Folder)` on the link itself: must NOT rescue or fence yet.
    let _ = ingest_workspace_notify_event(
        &pending,
        Ok(
            NotifyEvent::new(NotifyEventKind::Create(notify::event::CreateKind::Folder))
                .add_path(swap_dir.clone()),
        ),
        EngramHost::watcher_arrival_now(),
        now,
    );
    // Drain right after link-node events ONLY: check must remain UNFENCED!
    let batch_link_only = pending.lock().unwrap().take_at(now);
    let pub_link_only = turn.state.process_workspace_dirty_batch(batch_link_only);
    assert!(pub_link_only.is_empty());
    assert!(
        turn.record(|r| r.engram.carried_checks[0].fence.is_none()),
        "Create(Folder) / Modify(Any) on link node itself must NOT fence target before a descendant write arrives"
    );

    // Re-collapse `.tmp` in a fresh window, memoize a second plain dir
    // `swap_in_window`, replace it with a junction, invalidate it IN THE SAME
    // DRAIN WINDOW via `Modify(Any)` (without calling `take_at` in between),
    // and deliver a descendant write `swap_in_window/lib.rs`: must fence!
    let swap_in_window = scratch_root
        .join("target")
        .join("debug")
        .join("swap_in_window");
    fs::create_dir_all(&swap_in_window).unwrap();
    let swap_in_window_file = swap_in_window.join("lib.rs");
    fs::write(&swap_in_window_file, "plain").unwrap();
    for ordinal in 0..600 {
        let _ = ingest_workspace_notify_event(
            &pending,
            Ok(NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Data(
                notify::event::DataChange::Any,
            )))
            .add_path(scratch_root.join(format!("collapse2-{ordinal:03}.tmp")))),
            EngramHost::watcher_arrival_now(),
            now,
        );
    }
    let _ = ingest_workspace_notify_event(
        &pending,
        Ok(NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Data(
            notify::event::DataChange::Any,
        )))
        .add_path(swap_in_window_file.clone())),
        EngramHost::watcher_arrival_now(),
        now,
    );
    assert!(
        pending
            .lock()
            .unwrap()
            .scratch_plain_prefix_contains(&swap_in_window),
        "swap_in_window must be memoized as plain before in-window replacement"
    );
    fs::remove_dir_all(&swap_in_window).unwrap();
    #[cfg(windows)]
    {
        let output = Command::new("cmd")
            .args(["/d", "/c", "mklink", "/J"])
            .arg(&swap_in_window)
            .arg(&src_dir)
            .output()
            .expect("create in-window replacement junction");
        assert!(output.status.success());
    }
    #[cfg(unix)]
    std::os::unix::fs::symlink(&src_dir, &swap_in_window).unwrap();
    let _ = ingest_workspace_notify_event(
        &pending,
        Ok(NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Any))
            .add_path(swap_in_window.clone())),
        EngramHost::watcher_arrival_now(),
        now,
    );
    assert!(
        !pending
            .lock()
            .unwrap()
            .scratch_plain_prefix_contains(&swap_in_window),
        "in-window Modify(Any) must evict swap_in_window before descendant write"
    );
    let _ = ingest_workspace_notify_event(
        &pending,
        Ok(NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Data(
            notify::event::DataChange::Any,
        )))
        .add_path(swap_in_window_file)),
        EngramHost::watcher_arrival_now(),
        now,
    );
    let batch = pending.lock().unwrap().take_at(now);
    let pub_events = turn.state.process_workspace_dirty_batch(batch);
    assert!(pub_events.is_empty());
    assert!(
        turn.record(|r| r.engram.carried_checks[0].fence.is_some()),
        "descendant write through replaced scratch junction after in-window memo invalidation must fence open check"
    );
}

#[path = "engram_watcher_scratch_retarget.rs"]
mod scratch_retarget;
