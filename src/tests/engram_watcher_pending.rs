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
    // onto `<worktree>/.tmp` must neither publish to UI nor fence the check,
    // and must record an explicit scratch-overflow diagnostic.
    let _ = take_workspace_watch_diagnostics();
    let mut overflow_pending = make_pending();
    let now = std::time::Instant::now();
    overflow_pending.ingest(
        Ok(NotifyEvent::new(NotifyEventKind::Remove(RemoveKind::File)).add_path(vanished_file)),
        EngramHost::watcher_arrival_now(),
        now,
    );
    for ordinal in 0..600 {
        let sibling = scratch
            .join(format!("plain-{ordinal:03}"))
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
        "heavy scratch burst should trigger early drain before the debounce timer expires"
    );
    let overflow_batch = overflow_pending.take();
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
            && !fact.scratch_namespace_event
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
            && fact.scratch_namespace_event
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
                && fact.scratch_namespace_event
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
