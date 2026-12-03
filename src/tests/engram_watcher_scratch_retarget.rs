use super::*;

struct ResetWatchTestHooks;

impl Drop for ResetWatchTestHooks {
    fn drop(&mut self) {
        TEST_WORKSPACE_WATCH_METADATA_ERROR_PATH.with(|slot| *slot.borrow_mut() = None);
        TEST_WORKSPACE_WATCH_METADATA_ERROR_PREFIX.with(|slot| *slot.borrow_mut() = None);
        TEST_WORKSPACE_WATCH_AFTER_PROBE_HOOK.with(|slot| *slot.borrow_mut() = None);
    }
}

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

fn make_pending_for_states(states: &[&AppState]) -> Mutex<WorkspacePendingChanges> {
    let mut roots: Vec<PathBuf> = states
        .iter()
        .flat_map(|state| collect_workspace_file_watch_scopes(state))
        .map(|s| s.root_path)
        .collect();
    roots.sort();
    roots.dedup();
    let (live, active) = {
        let inner = states[0].inner.lock().unwrap();
        (
            Arc::clone(&inner.workspace_watch_live_roots),
            Arc::clone(&inner.workspace_watch_has_active_checks),
        )
    };
    let mut pending = WorkspacePendingChanges::default();
    pending.watch_roots = roots;
    pending.live_watch_roots = Some(live);
    pending.has_active_engram_checks = Some(active);
    Mutex::new(pending)
}

#[test]
fn in_place_reparse_point_deletion_on_failed_component_fences_via_global_loss() {
    let _reset = ResetWatchTestHooks;
    let now = std::time::Instant::now();
    let (turn_a, wt_a) = ordinary_carried_turn("reparse-delete-plain-a");
    let src_a = wt_a.join("src");
    fs::create_dir_all(&src_a).unwrap();
    fs::write(src_a.join("lib.rs"), "pub fn a() {}\n").unwrap();
    let scratch_a = wt_a.join(".tmp");
    fs::create_dir_all(&scratch_a).unwrap();
    let link_a = scratch_a.join("link");
    create_dir_alias(&link_a, &src_a);
    ordinary_launch_gate(&turn_a, &wt_a, false);
    let pending = make_pending_for_states(&[&turn_a.state]);

    // Delivery-time inspection fails on `link_a` (never confirmed plain).
    TEST_WORKSPACE_WATCH_METADATA_ERROR_PATH.with(|slot| {
        *slot.borrow_mut() = Some((
            normalize_user_facing_path(&link_a),
            std::io::ErrorKind::PermissionDenied,
        ));
    });
    let _ = ingest_workspace_notify_event(
        &pending,
        Ok(NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Data(
            notify::event::DataChange::Any,
        )))
        .add_path(link_a.join("lib.rs"))),
        EngramHost::watcher_arrival_now(),
        now,
    );
    TEST_WORKSPACE_WATCH_METADATA_ERROR_PATH.with(|slot| *slot.borrow_mut() = None);

    // Simulate Windows in-place `FSCTL_DELETE_REPARSE_POINT`: `link_a` becomes a
    // plain directory (with `lib.rs` absent/plain) and only `Modify(Any)` is
    // delivered on `link_a`.
    remove_dir_alias(&link_a);
    fs::create_dir_all(&link_a).unwrap();
    let _ = ingest_workspace_notify_event(
        &pending,
        Ok(NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Any)).add_path(link_a)),
        EngramHost::watcher_arrival_now(),
        now,
    );

    let (batch, drain_id) = pending.lock().unwrap().take_at_for_drain(now);
    let _ =
        turn_a
            .state
            .process_workspace_dirty_batch_with_retarget(batch, Some(&pending), drain_id);
    assert!(
        turn_a.record(|r| r.engram.carried_checks[0].fence.is_some()),
        "in-place Modify(Any) reparse deletion on the exact failed component must settle via GlobalLoss and fence A"
    );
}

#[test]
fn mid_walk_plain_to_junction_conversion_does_not_misroute_into_replacement() {
    let _reset = ResetWatchTestHooks;
    let now = std::time::Instant::now();
    let (turn_a, wt_a) = ordinary_carried_turn("mid-walk-conv-a");
    let (turn_b, wt_b) = ordinary_carried_turn("mid-walk-conv-b");
    let (turn_c, wt_c) = ordinary_carried_turn("mid-walk-conv-c");
    let nested_b = wt_b.join("src").join("nested");
    let src_c = wt_c.join("src");
    fs::create_dir_all(&nested_b).unwrap();
    fs::create_dir_all(&src_c).unwrap();
    fs::write(nested_b.join("file.rs"), "pub fn b() {}\n").unwrap();
    fs::write(src_c.join("file.rs"), "pub fn c() {}\n").unwrap();
    let scratch_a = wt_a.join(".tmp");
    fs::create_dir_all(&scratch_a).unwrap();
    let outer_a = scratch_a.join("outer");
    create_dir_alias(&outer_a, &wt_b.join("src"));
    ordinary_launch_gate(&turn_a, &wt_a, false);
    ordinary_launch_gate(&turn_b, &wt_b, false);
    ordinary_launch_gate(&turn_c, &wt_c, false);

    // Put `pending` in an Arc so the mid-walk hook can also deliver `Modify(Any)`.
    let pending = Arc::new(make_pending_for_states(&[
        &turn_a.state,
        &turn_b.state,
        &turn_c.state,
    ]));
    TEST_WORKSPACE_WATCH_METADATA_ERROR_PATH.with(|slot| {
        *slot.borrow_mut() = Some((
            normalize_user_facing_path(&outer_a),
            std::io::ErrorKind::PermissionDenied,
        ));
    });
    let _ = ingest_workspace_notify_event(
        &pending,
        Ok(NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Data(
            notify::event::DataChange::Any,
        )))
        .add_path(outer_a.join("nested").join("file.rs"))),
        EngramHost::watcher_arrival_now(),
        now,
    );
    TEST_WORKSPACE_WATCH_METADATA_ERROR_PATH.with(|slot| *slot.borrow_mut() = None);

    let (batch, drain_id) = pending.lock().unwrap().take_at_for_drain(now);

    // Interleave right after `resolve_scratch_alias_chain` probes `B/src/nested`
    // as a plain directory: convert `B/src/nested` to a junction `-> C/src` and
    // deliver `Modify(Any)` on `B/src/nested`. Because the chain walker never
    // calls `fs::canonicalize` AND checks `has_any_since` on every intermediate
    // component of the traced route, the mid-walk conversion settles via
    // GlobalLoss so original target B is fenced instead of being silently
    // misrouted into C.
    let nested_b_hook = nested_b.clone();
    let src_c_hook = src_c.clone();
    let pending_hook = Arc::clone(&pending);
    TEST_WORKSPACE_WATCH_AFTER_PROBE_HOOK.with(|slot| {
        *slot.borrow_mut() = Some((
            normalize_user_facing_path(&nested_b_hook),
            Box::new(move || {
                fs::remove_dir_all(&nested_b_hook).unwrap();
                create_dir_alias(&nested_b_hook, &src_c_hook);
                let _ = ingest_workspace_notify_event(
                    &pending_hook,
                    Ok(NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Any))
                        .add_path(nested_b_hook)),
                    EngramHost::watcher_arrival_now(),
                    now,
                );
            }),
        ));
    });

    let _ =
        turn_b
            .state
            .process_workspace_dirty_batch_with_retarget(batch, Some(&pending), drain_id);
    assert!(
        turn_b.record(|r| r.engram.carried_checks[0].fence.is_some()),
        "original target B must be fenced via GlobalLoss when B/src/nested converts to a junction mid-walk with Modify(Any)"
    );
    let _ = turn_c;
}

#[test]
fn closed_worktree_under_surviving_hard_ignored_target_ancestor_still_fences_alias_target() {
    let _reset = ResetWatchTestHooks;
    let now = std::time::Instant::now();
    let (turn_parent, wt_parent) = ordinary_carried_turn("closed-under-target-parent");
    let (turn_b, wt_b) = ordinary_carried_turn("closed-under-target-b");
    let src_b = wt_b.join("src");
    fs::create_dir_all(&src_b).unwrap();
    fs::write(src_b.join("lib.rs"), "pub fn b() {}\n").unwrap();

    // Create watched worktree `A` INSIDE `wt_parent/target/worktree-a`.
    let wt_a = wt_parent.join("target").join("worktree-a");
    let scratch_a = wt_a.join(".tmp");
    fs::create_dir_all(&scratch_a).unwrap();
    let link_to_b = scratch_a.join("link-to-b");
    create_dir_alias(&link_to_b, &src_b);

    ordinary_launch_gate(&turn_parent, &wt_parent, false);
    ordinary_launch_gate(&turn_b, &wt_b, false);

    // At ingress, `wt_parent`, `wt_a` (under `wt_parent/target`), and `wt_b`
    // are all watched.
    let pending = make_pending_for_states(&[&turn_parent.state, &turn_b.state]);
    {
        let mut guard = pending.lock().unwrap();
        guard.watch_roots.push(normalize_user_facing_path(&wt_a));
        guard.watch_roots.sort();
        guard.watch_roots.dedup();
    }

    TEST_WORKSPACE_WATCH_METADATA_ERROR_PATH.with(|slot| {
        *slot.borrow_mut() = Some((
            normalize_user_facing_path(&link_to_b),
            std::io::ErrorKind::PermissionDenied,
        ));
    });
    let _ = ingest_workspace_notify_event(
        &pending,
        Ok(NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Data(
            notify::event::DataChange::Any,
        )))
        .add_path(link_to_b.join("lib.rs"))),
        EngramHost::watcher_arrival_now(),
        now,
    );
    TEST_WORKSPACE_WATCH_METADATA_ERROR_PATH.with(|slot| *slot.borrow_mut() = None);

    // At drain, `wt_a` has closed while BOTH `wt_parent` (registered in
    // `turn_b.state`'s actual drain scopes via `create_project`, so `wt_parent`'s
    // `target/` dir lexically classifies `wt_a/.tmp/...` as `Ignored`) and
    // `wt_b` remain open in the SAME AppState.
    let (batch, drain_id) = pending.lock().unwrap().take_at_for_drain(now);
    {
        let mut inner = turn_b.state.inner.lock().unwrap();
        inner.create_project(
            None,
            wt_parent.to_string_lossy().into_owned(),
            default_local_remote_id(),
        );
    }
    let drain_roots: Vec<PathBuf> = collect_workspace_file_watch_scopes(&turn_b.state)
        .into_iter()
        .map(|s| s.root_path)
        .collect();
    assert_eq!(
        workspace_file_event_classification(&link_to_b.join("lib.rs"), &drain_roots, &[]),
        WorkspaceEventClass::Ignored,
        "closed nested worktree path must lexically classify as Ignored under surviving parent's target/ at drain"
    );
    let _ =
        turn_b
            .state
            .process_workspace_dirty_batch_with_retarget(batch, Some(&pending), drain_id);
    assert!(
        turn_b.record(|r| r.engram.carried_checks[0].fence.is_some()),
        "admitted scratch fact from closed worktree under surviving repo's target/ must recover ingress root and fence B"
    );
}

#[test]
fn closed_worktree_under_target_ignored_link_removal_still_fences_via_global_loss() {
    let _reset = ResetWatchTestHooks;
    let now = std::time::Instant::now();
    let (turn_parent, wt_parent) = ordinary_carried_turn("closed-target-rm-parent");
    let (turn_b, wt_b) = ordinary_carried_turn("closed-target-rm-b");
    let src_b = wt_b.join("src");
    fs::create_dir_all(&src_b).unwrap();
    fs::write(src_b.join("lib.rs"), "pub fn b() {}\n").unwrap();

    let wt_a = wt_parent.join("target").join("worktree-a");
    let scratch_a = wt_a.join(".tmp");
    fs::create_dir_all(&scratch_a).unwrap();
    let link_to_b = scratch_a.join("link-to-b");
    create_dir_alias(&link_to_b, &src_b);

    ordinary_launch_gate(&turn_parent, &wt_parent, false);
    ordinary_launch_gate(&turn_b, &wt_b, false);

    let pending = make_pending_for_states(&[&turn_parent.state, &turn_b.state]);
    let wt_a_norm = normalize_user_facing_path(&wt_a);
    {
        let mut guard = pending.lock().unwrap();
        guard.watch_roots.push(wt_a_norm.clone());
        guard.watch_roots.sort();
        guard.watch_roots.dedup();
    }

    // Admit `P/target/worktree-a/.tmp/link-to-b/lib.rs` with delivery probe failure.
    TEST_WORKSPACE_WATCH_METADATA_ERROR_PATH.with(|slot| {
        *slot.borrow_mut() = Some((
            normalize_user_facing_path(&link_to_b),
            std::io::ErrorKind::PermissionDenied,
        ));
    });
    let _ = ingest_workspace_notify_event(
        &pending,
        Ok(NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Data(
            notify::event::DataChange::Any,
        )))
        .add_path(link_to_b.join("lib.rs"))),
        EngramHost::watcher_arrival_now(),
        now,
    );
    TEST_WORKSPACE_WATCH_METADATA_ERROR_PATH.with(|slot| *slot.borrow_mut() = None);

    // Close `wt_a` while `wt_parent` remains watched, then remove `link_to_b`
    // and deliver `Remove`: ingress classifies it as `Ignored` under `wt_parent`.
    {
        let mut guard = pending.lock().unwrap();
        guard.watch_roots.retain(|root| root != &wt_a_norm);
        assert_eq!(
            workspace_file_event_classification(&link_to_b, &guard.watch_roots, &[]),
            WorkspaceEventClass::Ignored,
            "removal after worktree A closes must classify as Ignored under surviving parent P"
        );
    }
    remove_dir_alias(&link_to_b);
    let _ = ingest_workspace_notify_event(
        &pending,
        Ok(
            NotifyEvent::new(NotifyEventKind::Remove(notify::event::RemoveKind::Folder))
                .add_path(link_to_b.clone()),
        ),
        EngramHost::watcher_arrival_now(),
        now,
    );

    // Register `wt_parent` in `turn_b.state`'s drain scopes so drain classifies
    // `wt_a/.tmp/link-to-b/lib.rs` as Ignored as well.
    {
        let mut inner = turn_b.state.inner.lock().unwrap();
        inner.create_project(
            None,
            wt_parent.to_string_lossy().into_owned(),
            default_local_remote_id(),
        );
    }
    let (batch, drain_id) = pending.lock().unwrap().take_at_for_drain(now);
    let _ =
        turn_b
            .state
            .process_workspace_dirty_batch_with_retarget(batch, Some(&pending), drain_id);
    assert!(
        turn_b.record(|r| r.engram.carried_checks[0].fence.is_some()),
        "Ignored-classified removal of closed nested worktree's failed alias must settle via GlobalLoss and fence B"
    );

    // Also test the overflow + reopen case (Codex R14 High #2): fill the
    // `ignored` namespace bucket past 2,048 entries, take the batch into
    // in-flight drain, remove the alias while `wt_a` is closed (so the removal
    // arrives as `Ignored` AFTER `ignored` already overflowed), then REOPEN
    // `wt_a` in `turn_b.state`'s drain scopes so drain classifies the path as
    // `RootScratch(wt_a)`. Because the removal overlapped an active unverified
    // scratch root (`wt_a`), it was promoted into `tracked` and STILL fences B!
    {
        let mut inner = turn_b.state.inner.lock().unwrap();
        let idx = inner.find_session_index(&turn_b.session_id).unwrap();
        inner.sessions[idx].engram.carried_checks[0].fence = None;
    }
    create_dir_alias(&link_to_b, &src_b);
    {
        let mut guard = pending.lock().unwrap();
        guard.watch_roots.push(wt_a_norm.clone());
        guard.watch_roots.sort();
        guard.watch_roots.dedup();
    }
    TEST_WORKSPACE_WATCH_METADATA_ERROR_PATH.with(|slot| {
        *slot.borrow_mut() = Some((
            normalize_user_facing_path(&link_to_b),
            std::io::ErrorKind::PermissionDenied,
        ));
    });
    let _ = ingest_workspace_notify_event(
        &pending,
        Ok(NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Data(
            notify::event::DataChange::Any,
        )))
        .add_path(link_to_b.join("lib.rs"))),
        EngramHost::watcher_arrival_now(),
        now,
    );
    TEST_WORKSPACE_WATCH_METADATA_ERROR_PATH.with(|slot| *slot.borrow_mut() = None);
    // Overflow `ignored` with 2,500 unrelated `wt_parent/target/debug/...` events.
    let parent_target_debug = wt_parent.join("target").join("debug");
    for idx in 0..2_500 {
        let _ = ingest_workspace_notify_event(
            &pending,
            Ok(
                NotifyEvent::new(NotifyEventKind::Create(notify::event::CreateKind::File))
                    .add_path(parent_target_debug.join(format!("ovf_{idx}.o"))),
            ),
            EngramHost::watcher_arrival_now(),
            now,
        );
    }
    // Take batch into in-flight drain, close `wt_a`, remove `link_to_b` (arrives
    // as `Ignored` post-overflow!), then REOPEN `wt_a` in `turn_b.state` before drain.
    let (batch_reopen, drain_reopen) = pending.lock().unwrap().take_at_for_drain(now);
    {
        let mut guard = pending.lock().unwrap();
        guard.watch_roots.retain(|root| root != &wt_a_norm);
        assert_eq!(
            workspace_file_event_classification(&link_to_b, &guard.watch_roots, &[]),
            WorkspaceEventClass::Ignored
        );
    }
    remove_dir_alias(&link_to_b);
    let _ = ingest_workspace_notify_event(
        &pending,
        Ok(
            NotifyEvent::new(NotifyEventKind::Remove(notify::event::RemoveKind::Folder))
                .add_path(link_to_b.clone()),
        ),
        EngramHost::watcher_arrival_now(),
        now,
    );
    // Reopen `wt_a` in `turn_b.state`'s drain scopes so drain classifies as RootScratch!
    {
        let mut inner = turn_b.state.inner.lock().unwrap();
        inner.create_project(
            None,
            wt_a.to_string_lossy().into_owned(),
            default_local_remote_id(),
        );
    }
    let reopen_roots: Vec<PathBuf> = collect_workspace_file_watch_scopes(&turn_b.state)
        .into_iter()
        .map(|s| s.root_path)
        .collect();
    assert!(
        matches!(
            workspace_file_event_classification(&link_to_b.join("lib.rs"), &reopen_roots, &[]),
            WorkspaceEventClass::RootScratch(_)
        ),
        "reopened nested worktree must classify as RootScratch at drain"
    );
    let _ = turn_b.state.process_workspace_dirty_batch_with_retarget(
        batch_reopen,
        Some(&pending),
        drain_reopen,
    );
    assert!(
        turn_b.record(|r| r.engram.carried_checks[0].fence.is_some()),
        "removal of closed nested worktree's alias after ignored-bucket overflow must still fence B even if A reopens before drain"
    );
}

#[cfg(windows)]
#[test]
fn windows_83_short_name_symlink_target_expands_without_following_junctions() {
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    let _reset = ResetWatchTestHooks;
    let now = std::time::Instant::now();
    let (turn_a, wt_a) = ordinary_carried_turn("win-83-short-a");
    let (turn_b, wt_b) = ordinary_carried_turn("win-83-short-b");
    let (turn_c, wt_c) = ordinary_carried_turn("win-83-short-c");
    let nested_b = wt_b.join("src").join("nested_junction_dir");
    let src_c = wt_c.join("src");
    fs::create_dir_all(wt_b.join("src")).unwrap();
    fs::create_dir_all(&src_c).unwrap();
    fs::write(src_c.join("file.rs"), "pub fn c() {}\n").unwrap();
    create_dir_alias(&nested_b, &src_c);

    // (a) Verify `windows_expand_long_path_no_follow` NEVER follows junctions.
    let expanded_no_follow = windows_expand_long_path_no_follow(&nested_b.join("file.rs"))
        .expect("expand path through junction without following");
    assert_eq!(
        engram_path_key(&expanded_no_follow),
        engram_path_key(&nested_b.join("file.rs")),
        "GetLongPathNameW must preserve junction path under B without following into C"
    );

    // (b) If NTFS 8.3 short names are enabled on this volume, verify an 8.3
    // short-name symlink target into B recovers and fences B on drain retry.
    let long_src_b = wt_b.join("src").join("very_long_source_subdir");
    fs::create_dir_all(&long_src_b).unwrap();
    let target_file = long_src_b.join("lib.rs");
    fs::write(&target_file, "pub fn short83() {}\n").unwrap();
    let wide_long: Vec<u16> = long_src_b
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let mut short_buf = vec![0u16; 512];
    let short_len = unsafe {
        windows_sys::Win32::Storage::FileSystem::GetShortPathNameW(
            wide_long.as_ptr(),
            short_buf.as_mut_ptr(),
            short_buf.len() as u32,
        )
    };
    if short_len > 0 && (short_len as usize) < short_buf.len() {
        let short_path = PathBuf::from(std::ffi::OsString::from_wide(
            &short_buf[..short_len as usize],
        ));
        if engram_path_key(&short_path) != engram_path_key(&long_src_b) {
            let scratch_a = wt_a.join(".tmp");
            fs::create_dir_all(&scratch_a).unwrap();
            let short_alias = scratch_a.join("short-alias");
            create_dir_alias(&short_alias, &short_path);
            ordinary_launch_gate(&turn_a, &wt_a, false);
            ordinary_launch_gate(&turn_b, &wt_b, false);
            let pending = make_pending_for_states(&[&turn_a.state, &turn_b.state]);
            TEST_WORKSPACE_WATCH_METADATA_ERROR_PATH.with(|slot| {
                *slot.borrow_mut() = Some((
                    normalize_user_facing_path(&short_alias),
                    std::io::ErrorKind::PermissionDenied,
                ));
            });
            let _ = ingest_workspace_notify_event(
                &pending,
                Ok(NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Data(
                    notify::event::DataChange::Any,
                )))
                .add_path(short_alias.join("lib.rs"))),
                EngramHost::watcher_arrival_now(),
                now,
            );
            TEST_WORKSPACE_WATCH_METADATA_ERROR_PATH.with(|slot| *slot.borrow_mut() = None);
            let (batch, drain_id) = pending.lock().unwrap().take_at_for_drain(now);
            let _ = turn_b.state.process_workspace_dirty_batch_with_retarget(
                batch,
                Some(&pending),
                drain_id,
            );
            assert!(
                turn_b.record(|r| r.engram.carried_checks[0].fence.is_some()),
                "unresolved scratch alias targeting B via NTFS 8.3 short path must expand long path and fence B"
            );

            // (c) Chained hop retarget: `A/.tmp/outer-chain -> B(short)/src/very_long_source_subdir`
            // with `bridge -> C/src` retargeted to `D/src`, delivered under `B(long)/.../bridge`.
            let (turn_d, wt_d) = ordinary_carried_turn("win-83-short-d");
            let src_d = wt_d.join("src");
            fs::create_dir_all(&src_d).unwrap();
            fs::write(src_d.join("file.rs"), "pub fn d() {}\n").unwrap();
            let bridge_long = long_src_b.join("bridge");
            create_dir_alias(&bridge_long, &src_c);
            ordinary_launch_gate(&turn_c, &wt_c, false);
            ordinary_launch_gate(&turn_d, &wt_d, false);
            let pending_chain = make_pending_for_states(&[
                &turn_a.state,
                &turn_b.state,
                &turn_c.state,
                &turn_d.state,
            ]);
            TEST_WORKSPACE_WATCH_METADATA_ERROR_PATH.with(|slot| {
                *slot.borrow_mut() = Some((
                    normalize_user_facing_path(&short_alias),
                    std::io::ErrorKind::PermissionDenied,
                ));
            });
            let _ = ingest_workspace_notify_event(
                &pending_chain,
                Ok(NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Data(
                    notify::event::DataChange::Any,
                )))
                .add_path(short_alias.join("bridge").join("file.rs"))),
                EngramHost::watcher_arrival_now(),
                now,
            );
            TEST_WORKSPACE_WATCH_METADATA_ERROR_PATH.with(|slot| *slot.borrow_mut() = None);
            // Retarget `bridge` from C to D and deliver event under LONG spelling!
            remove_dir_alias(&bridge_long);
            create_dir_alias(&bridge_long, &src_d);
            let _ = ingest_workspace_notify_event(
                &pending_chain,
                Ok(NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Any))
                    .add_path(bridge_long)),
                EngramHost::watcher_arrival_now(),
                now,
            );
            let (chain_batch, chain_drain) = pending_chain.lock().unwrap().take_at_for_drain(now);
            let _ = turn_c.state.process_workspace_dirty_batch_with_retarget(
                chain_batch,
                Some(&pending_chain),
                chain_drain,
            );
            assert!(
                turn_c.record(|r| r.engram.carried_checks[0].fence.is_some()),
                "retargeting an intermediate NTFS 8.3 short-path hop delivered under its long spelling must settle via GlobalLoss and fence C"
            );
        }
    }
    let _ = (turn_a, turn_c);
}

#[cfg(any(windows, target_os = "macos"))]
#[test]
fn batch_metadata_cache_keys_native_entry_not_normalized_alias() {
    let _reset = ResetWatchTestHooks;
    let (_turn, wt) = ordinary_carried_turn("cache-native-key");
    let plain_dir = wt.join("src");
    fs::create_dir_all(&plain_dir).unwrap();
    let mut cache = WorkspaceBatchMetadataCache::default();

    // Two distinct native spellings that produce the same `normalize_user_facing_path`
    // must occupy distinct entries in the no-follow metadata memo (preventing
    // macOS `/var` vs `/private/var` symlink/plain-dir collisions).
    #[cfg(windows)]
    let (spelling_a, spelling_b) = {
        let norm = normalize_user_facing_path(&plain_dir);
        let verbatim = PathBuf::from(format!(r"\\?\{}", norm.to_string_lossy()));
        (norm, verbatim)
    };
    #[cfg(target_os = "macos")]
    let (spelling_a, spelling_b) = (PathBuf::from("/var"), PathBuf::from("/private/var"));

    assert_eq!(
        normalize_user_facing_path(&spelling_a),
        normalize_user_facing_path(&spelling_b)
    );
    assert_ne!(spelling_a, spelling_b);

    TEST_WORKSPACE_WATCH_SYMLINK_METADATA_CALLS.with(|c| c.set(0));
    let _ = cache.scratch_component_status(&spelling_a, false);
    let after_a = TEST_WORKSPACE_WATCH_SYMLINK_METADATA_CALLS.with(|c| c.get());
    let _ = cache.scratch_component_status(&spelling_b, false);
    let after_b = TEST_WORKSPACE_WATCH_SYMLINK_METADATA_CALLS.with(|c| c.get());
    assert_eq!(
        after_a, 1,
        "first native spelling should probe symlink_metadata once"
    );
    assert_eq!(
        after_b, 2,
        "distinct native spelling sharing normalized key must NOT reuse the first spelling's no-follow cache entry"
    );
}

#[test]
fn preserve_leaf_mode_skips_inaccessible_leaf_probe_and_fences_resolved_parent_only() {
    let _reset = ResetWatchTestHooks;
    let now = std::time::Instant::now();
    let (turn_a, wt_a) = ordinary_carried_turn("preserve-leaf-perm-a");
    let (turn_b, wt_b) = ordinary_carried_turn("preserve-leaf-perm-b");
    let src_a = wt_a.join("src");
    fs::create_dir_all(&src_a).unwrap();
    let locked_leaf = src_a.join("locked.rs");
    fs::write(&locked_leaf, "pub fn locked() {}\n").unwrap();
    let scratch_a = wt_a.join(".tmp");
    fs::create_dir_all(&scratch_a).unwrap();
    let outer_a = scratch_a.join("outer");
    create_dir_alias(&outer_a, &src_a);
    ordinary_launch_gate(&turn_a, &wt_a, false);
    ordinary_launch_gate(&turn_b, &wt_b, false);
    let pending = make_pending_for_states(&[&turn_a.state, &turn_b.state]);

    // Delivery-time `Create` on `A/.tmp/outer/locked.rs` fails on `outer_a`.
    TEST_WORKSPACE_WATCH_METADATA_ERROR_PATH.with(|slot| {
        *slot.borrow_mut() = Some((
            normalize_user_facing_path(&outer_a),
            std::io::ErrorKind::PermissionDenied,
        ));
    });
    let _ = ingest_workspace_notify_event(
        &pending,
        Ok(
            NotifyEvent::new(NotifyEventKind::Create(notify::event::CreateKind::File))
                .add_path(outer_a.join("locked.rs")),
        ),
        EngramHost::watcher_arrival_now(),
        now,
    );

    // Before drain, `outer_a` recovers while the target leaf `A/src/locked.rs`
    // itself is inaccessible (`PermissionDenied`).
    TEST_WORKSPACE_WATCH_METADATA_ERROR_PATH.with(|slot| {
        *slot.borrow_mut() = Some((
            normalize_user_facing_path(&locked_leaf),
            std::io::ErrorKind::PermissionDenied,
        ));
    });
    let (batch, drain_id) = pending.lock().unwrap().take_at_for_drain(now);
    let _ = turn_a.state.process_workspace_dirty_batch_with_retarget(
        batch.clone(),
        Some(&pending),
        None,
    );
    let _ =
        turn_b
            .state
            .process_workspace_dirty_batch_with_retarget(batch, Some(&pending), drain_id);
    assert!(
        turn_a.record(|r| r.engram.carried_checks[0].fence.is_some()),
        "recovered outer alias must fence A for namespace Create on locked leaf"
    );
    assert!(
        turn_b.record(|r| r.engram.carried_checks[0].fence.is_none()),
        "preserve_leaf mode must skip probing the leaf itself and must NOT escalate to GlobalLoss on untouched B"
    );
}

#[test]
fn ignored_target_churn_and_sustained_drain_pruning_do_not_saturate_retarget_log() {
    let _reset = ResetWatchTestHooks;
    let now = std::time::Instant::now();
    let (turn_a, wt_a) = ordinary_carried_turn("retarget-log-churn-a");
    let (turn_c, wt_c) = ordinary_carried_turn("retarget-log-churn-c");
    let src_a = wt_a.join("src");
    fs::create_dir_all(&src_a).unwrap();
    fs::write(src_a.join("lib.rs"), "pub fn a() {}\n").unwrap();
    let scratch_a = wt_a.join(".tmp");
    let plain_dir = scratch_a.join("plain-err");
    fs::create_dir_all(&plain_dir).unwrap();
    let alias_a = scratch_a.join("alias");
    create_dir_alias(&alias_a, &src_a);
    let ephemeral_leaf = plain_dir.join("ephemeral.tmp");
    ordinary_launch_gate(&turn_a, &wt_a, false);
    ordinary_launch_gate(&turn_c, &wt_c, false);
    let pending = make_pending_for_states(&[&turn_a.state, &turn_c.state]);

    // (a) Queue a transient access-error plain leaf AND a transient access-error
    // alias, then flood >2,048 unique `Ignored` `target/` events (both Create
    // and Modify(Any)) during the unresolved window.
    TEST_WORKSPACE_WATCH_METADATA_ERROR_PATH.with(|slot| {
        *slot.borrow_mut() = Some((
            normalize_user_facing_path(&ephemeral_leaf),
            std::io::ErrorKind::PermissionDenied,
        ));
    });
    let _ = ingest_workspace_notify_event(
        &pending,
        Ok(NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Any))
            .add_path(ephemeral_leaf.clone())),
        EngramHost::watcher_arrival_now(),
        now,
    );
    TEST_WORKSPACE_WATCH_METADATA_ERROR_PATH.with(|slot| *slot.borrow_mut() = None);

    let target_dir = wt_a.join("target").join("debug").join("deps");
    for idx in 0..2_500 {
        let _ = ingest_workspace_notify_event(
            &pending,
            Ok(
                NotifyEvent::new(NotifyEventKind::Create(notify::event::CreateKind::File))
                    .add_path(target_dir.join(format!("crate_{idx}.rmeta"))),
            ),
            EngramHost::watcher_arrival_now(),
            now,
        );
        let _ = ingest_workspace_notify_event(
            &pending,
            Ok(NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Any))
                .add_path(target_dir.join(format!("crate_{idx}.o")))),
            EngramHost::watcher_arrival_now(),
            now,
        );
    }

    let (batch_plain, drain_plain) = pending.lock().unwrap().take_at_for_drain(now);
    let _ = turn_a.state.process_workspace_dirty_batch_with_retarget(
        batch_plain,
        Some(&pending),
        drain_plain,
    );
    assert!(
        turn_a.record(|r| r.engram.carried_checks[0].fence.is_none()),
        ">2048 unrelated Ignored target/ events must NOT overflow tracked retarget log or falsely fence a cleared access-error leaf"
    );

    // Same >2,048 Ignored target/ flood while `alias_a` recovers: fences A ONLY,
    // untouched C stays unfenced!
    TEST_WORKSPACE_WATCH_METADATA_ERROR_PATH.with(|slot| {
        *slot.borrow_mut() = Some((
            normalize_user_facing_path(&alias_a),
            std::io::ErrorKind::PermissionDenied,
        ));
    });
    let _ = ingest_workspace_notify_event(
        &pending,
        Ok(NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Data(
            notify::event::DataChange::Any,
        )))
        .add_path(alias_a.join("lib.rs"))),
        EngramHost::watcher_arrival_now(),
        now,
    );
    TEST_WORKSPACE_WATCH_METADATA_ERROR_PATH.with(|slot| *slot.borrow_mut() = None);
    for idx in 0..2_500 {
        let _ = ingest_workspace_notify_event(
            &pending,
            Ok(
                NotifyEvent::new(NotifyEventKind::Create(notify::event::CreateKind::File))
                    .add_path(target_dir.join(format!("build2_{idx}.rmeta"))),
            ),
            EngramHost::watcher_arrival_now(),
            now,
        );
    }
    let (batch_alias, drain_alias) = pending.lock().unwrap().take_at_for_drain(now);
    let _ = turn_a.state.process_workspace_dirty_batch_with_retarget(
        batch_alias.clone(),
        Some(&pending),
        None,
    );
    let _ = turn_c.state.process_workspace_dirty_batch_with_retarget(
        batch_alias,
        Some(&pending),
        drain_alias,
    );
    assert!(
        turn_a.record(|r| r.engram.carried_checks[0].fence.is_some()),
        "recovered non-ignored alias A/.tmp/alias/lib.rs must fence A"
    );
    assert!(
        turn_c.record(|r| r.engram.carried_checks[0].fence.is_none()),
        ">2048 unrelated Ignored target/ events must NOT escalate non-ignored alias to GlobalLoss on untouched C"
    );

    // (b) Sustained overlapping drain batches with continuous `MissingIntermediate`
    // entries must prune stale `tracked` entries whose `seq <= min_outstanding_seq`
    // rather than retaining them indefinitely while tracking stays active.
    let _ = ingest_workspace_notify_event(
        &pending,
        Ok(NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Data(
            notify::event::DataChange::Any,
        )))
        .add_path(scratch_a.join("missing-batch-1").join("x.tmp"))),
        EngramHost::watcher_arrival_now(),
        now,
    );
    for idx in 0..300 {
        let _ = ingest_workspace_notify_event(
            &pending,
            Ok(
                NotifyEvent::new(NotifyEventKind::Create(notify::event::CreateKind::File))
                    .add_path(src_a.join(format!("churn_b1_{idx}.rs"))),
            ),
            EngramHost::watcher_arrival_now(),
            now,
        );
    }
    assert_eq!(
        pending
            .lock()
            .unwrap()
            .scratch_retarget_log_tracked_entry_count(),
        300
    );
    // Take batch 1 (keeps in-flight drain 1 active), then queue batch 2 BEFORE
    // batch 1 finishes so tracking NEVER drops to inactive between batches!
    let (_batch_1, drain_1) = pending.lock().unwrap().take_at_for_drain(now);
    let _ = ingest_workspace_notify_event(
        &pending,
        Ok(NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Data(
            notify::event::DataChange::Any,
        )))
        .add_path(scratch_a.join("missing-batch-2").join("x.tmp"))),
        EngramHost::watcher_arrival_now(),
        now,
    );
    for idx in 0..10 {
        let _ = ingest_workspace_notify_event(
            &pending,
            Ok(
                NotifyEvent::new(NotifyEventKind::Create(notify::event::CreateKind::File))
                    .add_path(src_a.join(format!("churn_b2_{idx}.rs"))),
            ),
            EngramHost::watcher_arrival_now(),
            now,
        );
    }
    // Finishing drain 1 advances `min_outstanding_retarget_seq` to batch 2's
    // snapshot seq, pruning all 300 stale batch-1 entries while keeping the 10
    // newer batch-2 entries intact!
    let _ = turn_c.state.process_workspace_dirty_batch_with_retarget(
        Vec::new(),
        Some(&pending),
        drain_1,
    );
    assert_eq!(
        pending
            .lock()
            .unwrap()
            .scratch_retarget_log_tracked_entry_count(),
        10,
        "finishing an in-flight drain while a newer unresolved batch is queued must prune stale tracked entries <= min_outstanding_seq"
    );
}

#[test]
fn cross_root_hop_under_reopened_target_worktree_after_ignored_overflow_fences_original_target() {
    let _reset = ResetWatchTestHooks;
    let now = std::time::Instant::now();
    let (turn_a, wt_a) = ordinary_carried_turn("xroot-reopen-a");
    let (turn_p, wt_p) = ordinary_carried_turn("xroot-reopen-p");
    let (turn_b, wt_b) = ordinary_carried_turn("xroot-reopen-b");
    let (turn_c, wt_c) = ordinary_carried_turn("xroot-reopen-c");
    let src_b = wt_b.join("src");
    let src_c = wt_c.join("src");
    fs::create_dir_all(&src_b).unwrap();
    fs::create_dir_all(&src_c).unwrap();
    fs::write(src_b.join("lib.rs"), "pub fn b() {}\n").unwrap();
    fs::write(src_c.join("lib.rs"), "pub fn c() {}\n").unwrap();

    // Worktree X lives inside P/target/worktree-x, with `X/src/bridge -> B/src`.
    let wt_x = wt_p.join("target").join("worktree-x");
    let src_x = wt_x.join("src");
    fs::create_dir_all(&src_x).unwrap();
    let bridge = src_x.join("bridge");
    create_dir_alias(&bridge, &src_b);

    // `A/.tmp/outer -> P/target/worktree-x/src`.
    let scratch_a = wt_a.join(".tmp");
    fs::create_dir_all(&scratch_a).unwrap();
    let outer_a = scratch_a.join("outer");
    create_dir_alias(&outer_a, &src_x);

    ordinary_launch_gate(&turn_a, &wt_a, false);
    ordinary_launch_gate(&turn_p, &wt_p, false);
    ordinary_launch_gate(&turn_b, &wt_b, false);
    ordinary_launch_gate(&turn_c, &wt_c, false);

    let pending =
        make_pending_for_states(&[&turn_a.state, &turn_p.state, &turn_b.state, &turn_c.state]);
    let wt_x_norm = normalize_user_facing_path(&wt_x);
    {
        let mut guard = pending.lock().unwrap();
        guard.watch_roots.push(wt_x_norm.clone());
        guard.watch_roots.sort();
        guard.watch_roots.dedup();
    }

    // Admit unresolved write through `A/.tmp/outer/bridge/lib.rs` (delivery fails on `outer_a`).
    TEST_WORKSPACE_WATCH_METADATA_ERROR_PATH.with(|slot| {
        *slot.borrow_mut() = Some((
            normalize_user_facing_path(&outer_a),
            std::io::ErrorKind::PermissionDenied,
        ));
    });
    let _ = ingest_workspace_notify_event(
        &pending,
        Ok(NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Data(
            notify::event::DataChange::Any,
        )))
        .add_path(outer_a.join("bridge").join("lib.rs"))),
        EngramHost::watcher_arrival_now(),
        now,
    );
    TEST_WORKSPACE_WATCH_METADATA_ERROR_PATH.with(|slot| *slot.borrow_mut() = None);

    // Close X while P remains watched, fill `ignored` bucket past 2,048 under
    // `P/target/debug`, then retarget `bridge` from B to C while X is closed!
    {
        let mut guard = pending.lock().unwrap();
        guard.watch_roots.retain(|root| root != &wt_x_norm);
        assert_eq!(
            workspace_file_event_classification(&bridge, &guard.watch_roots, &[]),
            WorkspaceEventClass::Ignored
        );
    }
    let p_target_debug = wt_p.join("target").join("debug");
    for idx in 0..2_500 {
        let _ = ingest_workspace_notify_event(
            &pending,
            Ok(
                NotifyEvent::new(NotifyEventKind::Create(notify::event::CreateKind::File))
                    .add_path(p_target_debug.join(format!("xovf_{idx}.o"))),
            ),
            EngramHost::watcher_arrival_now(),
            now,
        );
    }
    remove_dir_alias(&bridge);
    create_dir_alias(&bridge, &src_c);
    let _ = ingest_workspace_notify_event(
        &pending,
        Ok(
            NotifyEvent::new(NotifyEventKind::Create(notify::event::CreateKind::Folder))
                .add_path(bridge.clone()),
        ),
        EngramHost::watcher_arrival_now(),
        now,
    );

    // Reopen X in `turn_b.state`'s drain scopes so `bridge` classifies as
    // `Observe` at drain! Because `ignored` overflow is scoped to `P/target`
    // (independent of drain-time reclassification), drain still sees the
    // overflow under `P/target`, settles via GlobalLoss, and fences B.
    {
        let mut inner = turn_b.state.inner.lock().unwrap();
        inner.create_project(
            None,
            wt_p.to_string_lossy().into_owned(),
            default_local_remote_id(),
        );
        inner.create_project(
            None,
            wt_x.to_string_lossy().into_owned(),
            default_local_remote_id(),
        );
    }
    let drain_roots: Vec<PathBuf> = collect_workspace_file_watch_scopes(&turn_b.state)
        .into_iter()
        .map(|s| s.root_path)
        .collect();
    assert_eq!(
        workspace_file_event_classification(&bridge, &drain_roots, &[]),
        WorkspaceEventClass::Observe,
        "reopened nested worktree X must classify bridge as Observe at drain"
    );
    let (batch, drain_id) = pending.lock().unwrap().take_at_for_drain(now);
    let _ =
        turn_b
            .state
            .process_workspace_dirty_batch_with_retarget(batch, Some(&pending), drain_id);
    assert!(
        turn_b.record(|r| r.engram.carried_checks[0].fence.is_some()),
        "cross-root hop retargeted under P/target after ignored-bucket overflow must still fence original target B even if X reopens before drain"
    );
    let _ = turn_c;
}

#[cfg(windows)]
#[test]
fn missing_windows_short_name_intermediate_junction_fails_closed_to_global_loss() {
    let _reset = ResetWatchTestHooks;
    let now = std::time::Instant::now();
    let (turn_a, wt_a) = ordinary_carried_turn("win-missing-short-a");
    let (turn_b, wt_b) = ordinary_carried_turn("win-missing-short-b");
    let src_b = wt_b.join("src");
    fs::create_dir_all(&src_b).unwrap();
    fs::write(src_b.join("lib.rs"), "pub fn b() {}\n").unwrap();

    // `A/.tmp/outer` targets a non-existent NTFS 8.3 short-name intermediate
    // path `P/VERYLO~1` (simulating a removed junction whose `Remove` arrived
    // under the long spelling `P/Very Long Junction`).
    let missing_short_target = wt_a.join("VERYLO~1");
    let scratch_a = wt_a.join(".tmp");
    fs::create_dir_all(&scratch_a).unwrap();
    let outer_a = scratch_a.join("outer");
    create_dir_alias(&outer_a, &missing_short_target);

    ordinary_launch_gate(&turn_a, &wt_a, false);
    ordinary_launch_gate(&turn_b, &wt_b, false);
    let pending = make_pending_for_states(&[&turn_a.state, &turn_b.state]);

    TEST_WORKSPACE_WATCH_METADATA_ERROR_PATH.with(|slot| {
        *slot.borrow_mut() = Some((
            normalize_user_facing_path(&outer_a),
            std::io::ErrorKind::PermissionDenied,
        ));
    });
    let _ = ingest_workspace_notify_event(
        &pending,
        Ok(NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Data(
            notify::event::DataChange::Any,
        )))
        .add_path(outer_a.join("lib.rs"))),
        EngramHost::watcher_arrival_now(),
        now,
    );
    TEST_WORKSPACE_WATCH_METADATA_ERROR_PATH.with(|slot| *slot.borrow_mut() = None);

    // Deliver removal under the long spelling only.
    let _ = ingest_workspace_notify_event(
        &pending,
        Ok(
            NotifyEvent::new(NotifyEventKind::Remove(notify::event::RemoveKind::Folder))
                .add_path(wt_a.join("Very Long Junction")),
        ),
        EngramHost::watcher_arrival_now(),
        now,
    );

    let (batch, drain_id) = pending.lock().unwrap().take_at_for_drain(now);
    let _ =
        turn_b
            .state
            .process_workspace_dirty_batch_with_retarget(batch, Some(&pending), drain_id);
    assert!(
        turn_b.record(|r| r.engram.carried_checks[0].fence.is_some()),
        "missing intermediate short-name component in recovered chain must fail closed via GlobalLoss and fence B"
    );

    // Also cover a non-ASCII 8.3 missing leaf whose UTF-8 byte length exceeds 8
    // bytes (`RÉSUMÉ~1.RS` has an 8-character stem but 10 UTF-8 bytes): a
    // missing leaf symlink with that alias must also fail closed via GlobalLoss!
    {
        let mut inner = turn_b.state.inner.lock().unwrap();
        let idx = inner.find_session_index(&turn_b.session_id).unwrap();
        inner.sessions[idx].engram.carried_checks[0].fence = None;
    }
    let unicode_short_leaf = wt_a.join("RÉSUMÉ~1.RS");
    let leaf_link = scratch_a.join("unicode-short-leaf.rs");
    if std::os::windows::fs::symlink_file(&unicode_short_leaf, &leaf_link).is_ok() {
        let pending_leaf = make_pending_for_states(&[&turn_a.state, &turn_b.state]);
        TEST_WORKSPACE_WATCH_METADATA_ERROR_PATH.with(|slot| {
            *slot.borrow_mut() = Some((
                normalize_user_facing_path(&leaf_link),
                std::io::ErrorKind::PermissionDenied,
            ));
        });
        let _ = ingest_workspace_notify_event(
            &pending_leaf,
            Ok(NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Data(
                notify::event::DataChange::Any,
            )))
            .add_path(leaf_link.clone())),
            EngramHost::watcher_arrival_now(),
            now,
        );
        TEST_WORKSPACE_WATCH_METADATA_ERROR_PATH.with(|slot| *slot.borrow_mut() = None);
        let (leaf_batch, leaf_drain) = pending_leaf.lock().unwrap().take_at_for_drain(now);
        let _ = turn_b.state.process_workspace_dirty_batch_with_retarget(
            leaf_batch,
            Some(&pending_leaf),
            leaf_drain,
        );
        assert!(
            turn_b.record(|r| r.engram.carried_checks[0].fence.is_some()),
            "missing non-ASCII 8.3 short leaf (RÉSUMÉ~1.RS, >8 UTF-8 bytes) must fail closed via GlobalLoss and fence B"
        );
    }
}

#[cfg(any(windows, target_os = "macos"))]
#[test]
fn retarget_log_normalizes_user_facing_path_for_keys_and_lookups() {
    let mut log = WorkspaceScratchRetargetLog::default();
    let base_seq = log.current_seq();

    #[cfg(windows)]
    let (normalized_path, raw_alias_path, scope_norm, scope_raw) = (
        PathBuf::from(r"C:\repo\target\x\src\bridge"),
        PathBuf::from(r"\\?\C:\repo\target\x\src\bridge"),
        PathBuf::from(r"C:\repo\target"),
        PathBuf::from(r"\\?\C:\repo\target"),
    );
    #[cfg(target_os = "macos")]
    let (normalized_path, raw_alias_path, scope_norm, scope_raw) = (
        PathBuf::from("/var/repo/target/x/src/bridge"),
        PathBuf::from("/private/var/repo/target/x/src/bridge"),
        PathBuf::from("/var/repo/target"),
        PathBuf::from("/private/var/repo/target"),
    );

    log.record(&normalized_path, true, false, None);
    assert!(
        log.has_namespace_since(&raw_alias_path, base_seq),
        "raw walker path spelling must match normalized ingress retarget log key"
    );
    assert!(
        log.has_any_since(&raw_alias_path, base_seq),
        "has_any_since must also normalize raw walker path spellings"
    );

    // Scoped ignored overflow recorded under normalized `scope_norm` must also
    // match a raw walker query under `scope_raw/...`!
    let mut ovf_log = WorkspaceScratchRetargetLog::default();
    let ovf_base = ovf_log.current_seq();
    for idx in 0..2_100 {
        let p = scope_norm.join(format!("debug/file_{idx}.o"));
        ovf_log.record(&p, true, true, Some(&scope_norm));
    }
    assert!(
        ovf_log.has_namespace_since(&scope_raw.join("x/src/bridge"), ovf_base),
        "scoped ignored overflow under normalized root must match raw walker path spelling"
    );
}

#[test]
fn scratch_alias_targeting_hard_ignored_dir_fences_engram_while_root_scratch_target_drops() {
    let _reset = ResetWatchTestHooks;
    let now = std::time::Instant::now();
    let (turn_a, wt_a) = ordinary_carried_turn("scratch-alias-hard-ignored-dist");
    let src_dist = wt_a.join("src").join("dist");
    let other_scratch = wt_a.join(".tmp").join("other");
    fs::create_dir_all(&src_dist).unwrap();
    fs::create_dir_all(&other_scratch).unwrap();
    fs::write(src_dist.join("lib.rs"), "pub fn tracked_dist() {}\n").unwrap();
    fs::write(other_scratch.join("file.txt"), "scratch\n").unwrap();

    let link_to_dist = wt_a.join(".tmp").join("link-to-dist");
    let link_to_scratch = wt_a.join(".tmp").join("link-to-scratch");
    create_dir_alias(&link_to_dist, &src_dist);
    create_dir_alias(&link_to_scratch, &other_scratch);

    ordinary_launch_gate(&turn_a, &wt_a, false);
    let roots = vec![normalize_user_facing_path(&wt_a)];
    assert_eq!(
        workspace_file_event_classification(&src_dist.join("lib.rs"), &roots, &[]),
        WorkspaceEventClass::Ignored,
        "precondition: src/dist/lib.rs lexically classifies as hard-ignored"
    );
    assert!(
        matches!(
            workspace_file_event_classification(&other_scratch.join("file.txt"), &roots, &[]),
            WorkspaceEventClass::RootScratch(_)
        ),
        "precondition: .tmp/other/file.txt classifies as RootScratch"
    );

    // 1. Delivery-time resolution path: `.tmp/link-to-scratch/file.txt` stays
    // inside root `.tmp` and is dropped without fencing.
    let pending_scratch = make_pending_for_states(&[&turn_a.state]);
    let _ = ingest_workspace_notify_event(
        &pending_scratch,
        Ok(NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Data(
            notify::event::DataChange::Any,
        )))
        .add_path(link_to_scratch.join("file.txt"))),
        EngramHost::watcher_arrival_now(),
        now,
    );
    let (batch, drain_id) = pending_scratch.lock().unwrap().take_at_for_drain(now);
    let published = turn_a.state.process_workspace_dirty_batch_with_retarget(
        batch,
        Some(&pending_scratch),
        drain_id,
    );
    assert!(
        published.is_empty(),
        "root-scratch alias target must never publish UI SSE changes"
    );
    assert!(
        turn_a.record(|r| r.engram.carried_checks[0].fence.is_none()),
        "alias targeting another root .tmp path must stay dropped and never fence"
    );

    // 2. Delivery-time resolution path: `.tmp/link-to-dist/lib.rs` resolves to
    // `src/dist/lib.rs` (hard-ignored directory name) and MUST fence Engram
    // while keeping UI SSE suppressed.
    let pending_delivery = make_pending_for_states(&[&turn_a.state]);
    let _ = ingest_workspace_notify_event(
        &pending_delivery,
        Ok(NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Data(
            notify::event::DataChange::Any,
        )))
        .add_path(link_to_dist.join("lib.rs"))),
        EngramHost::watcher_arrival_now(),
        now,
    );
    let (batch, drain_id) = pending_delivery.lock().unwrap().take_at_for_drain(now);
    let published = turn_a.state.process_workspace_dirty_batch_with_retarget(
        batch,
        Some(&pending_delivery),
        drain_id,
    );
    assert!(
        published.is_empty(),
        "resolved scratch alias into hard-ignored dir must keep UI SSE suppressed"
    );
    assert!(
        turn_a.record(|r| r.engram.carried_checks[0].fence.is_some()),
        "delivery-time scratch alias resolving to hard-ignored src/dist/lib.rs must fence open Engram checks"
    );

    // 3. Drain-fallback resolution path: delivery probe fails on `link-to-dist`,
    // then drain resolves it to `src/dist/lib.rs` and MUST fence Engram while
    // keeping UI SSE suppressed (and `.tmp/link-to-scratch` still drops).
    {
        let mut inner = turn_a.state.inner.lock().unwrap();
        let idx = inner.find_session_index(&turn_a.session_id).unwrap();
        inner.sessions[idx].engram.carried_checks[0].fence = None;
    }
    let pending_drain_scratch = make_pending_for_states(&[&turn_a.state]);
    TEST_WORKSPACE_WATCH_METADATA_ERROR_PATH.with(|slot| {
        *slot.borrow_mut() = Some((
            normalize_user_facing_path(&link_to_scratch),
            std::io::ErrorKind::PermissionDenied,
        ));
    });
    let _ = ingest_workspace_notify_event(
        &pending_drain_scratch,
        Ok(NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Data(
            notify::event::DataChange::Any,
        )))
        .add_path(link_to_scratch.join("file.txt"))),
        EngramHost::watcher_arrival_now(),
        now,
    );
    TEST_WORKSPACE_WATCH_METADATA_ERROR_PATH.with(|slot| *slot.borrow_mut() = None);
    let (batch, drain_id) = pending_drain_scratch.lock().unwrap().take_at_for_drain(now);
    let published = turn_a.state.process_workspace_dirty_batch_with_retarget(
        batch,
        Some(&pending_drain_scratch),
        drain_id,
    );
    assert!(published.is_empty());
    assert!(
        turn_a.record(|r| r.engram.carried_checks[0].fence.is_none()),
        "drain-fallback alias targeting another root .tmp path must still drop"
    );

    let pending_drain_dist = make_pending_for_states(&[&turn_a.state]);
    TEST_WORKSPACE_WATCH_METADATA_ERROR_PATH.with(|slot| {
        *slot.borrow_mut() = Some((
            normalize_user_facing_path(&link_to_dist),
            std::io::ErrorKind::PermissionDenied,
        ));
    });
    let _ = ingest_workspace_notify_event(
        &pending_drain_dist,
        Ok(NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Data(
            notify::event::DataChange::Any,
        )))
        .add_path(link_to_dist.join("lib.rs"))),
        EngramHost::watcher_arrival_now(),
        now,
    );
    TEST_WORKSPACE_WATCH_METADATA_ERROR_PATH.with(|slot| *slot.borrow_mut() = None);
    let (batch, drain_id) = pending_drain_dist.lock().unwrap().take_at_for_drain(now);
    let published = turn_a.state.process_workspace_dirty_batch_with_retarget(
        batch,
        Some(&pending_drain_dist),
        drain_id,
    );
    assert!(
        published.is_empty(),
        "drain-fallback scratch alias into hard-ignored dir must keep UI SSE suppressed"
    );
    assert!(
        turn_a.record(|r| r.engram.carried_checks[0].fence.is_some()),
        "drain-fallback scratch alias resolving to hard-ignored src/dist/lib.rs must fence open Engram checks"
    );
}

#[test]
fn oversized_plain_scratch_path_drops_at_idle_ingress_while_parent_dir_escape_observes() {
    let _reset = ResetWatchTestHooks;
    let now = std::time::Instant::now();
    let root = TestTempRoot::create("oversized-scratch-idle");
    let root_norm = normalize_user_facing_path(root.path());
    let mut pending = WorkspacePendingChanges::default();
    pending.watch_roots = vec![root_norm.clone()];
    pending.has_active_engram_checks = Some(Arc::new(std::sync::atomic::AtomicBool::new(false)));
    let pending = Mutex::new(pending);

    // Oversized (> 16 KiB) plain `.tmp/` path when idle: must classify as
    // `RootScratch` and drop without waking the drain thread.
    let huge_segment = "a".repeat(WORKSPACE_PENDING_PATH_BYTES + 128);
    let oversized_scratch = root_norm.join(".tmp").join(&huge_segment);
    assert!(oversized_scratch.as_os_str().len() > WORKSPACE_PENDING_PATH_BYTES);
    assert!(matches!(
        workspace_file_event_classification(&oversized_scratch, &[root_norm.clone()], &[]),
        WorkspaceEventClass::RootScratch(_)
    ));
    let _ = ingest_workspace_notify_event(
        &pending,
        Ok(NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Data(
            notify::event::DataChange::Any,
        )))
        .add_path(oversized_scratch)),
        EngramHost::watcher_arrival_now(),
        now,
    );
    {
        let mut guard = pending.lock().unwrap();
        assert!(
            guard.oldest.is_none(),
            "oversized plain .tmp/ path at idle must not arm pending drain"
        );
        assert!(
            guard.take().is_empty(),
            "oversized plain .tmp/ path at idle must be dropped at ingress"
        );
    }

    // Oversized path containing `..` escaping `.tmp/` must still classify as
    // `Observe` and queue fail-closed (never silently dropped).
    let oversized_escape = root_norm
        .join(".tmp")
        .join("..")
        .join("src")
        .join(&huge_segment);
    assert!(oversized_escape.as_os_str().len() > WORKSPACE_PENDING_PATH_BYTES);
    assert_eq!(
        workspace_file_event_classification(&oversized_escape, &[root_norm], &[]),
        WorkspaceEventClass::Observe,
        "oversized path containing ParentDir must still classify fail-closed as Observe"
    );
    let _ = ingest_workspace_notify_event(
        &pending,
        Ok(NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Data(
            notify::event::DataChange::Any,
        )))
        .add_path(oversized_escape)),
        EngramHost::watcher_arrival_now(),
        now,
    );
    {
        let mut guard = pending.lock().unwrap();
        assert!(
            guard.oldest.is_some(),
            "oversized ParentDir escape must still wake pending drain"
        );
        assert!(
            !guard.take().is_empty(),
            "oversized ParentDir escape must be retained fail-closed"
        );
    }
}

#[test]
fn oversized_active_scratch_paths_never_retain_oversized_keys_and_route_to_overflow() {
    let _reset = ResetWatchTestHooks;
    let now = std::time::Instant::now();
    let (turn_a, wt_a) = ordinary_carried_turn("oversized-active-scratch");
    let src_a = wt_a.join("src");
    let scratch_a = wt_a.join(".tmp");
    let blocked_dir = scratch_a.join("blocked");
    fs::create_dir_all(&src_a).unwrap();
    fs::create_dir_all(&blocked_dir).unwrap();
    fs::write(src_a.join("lib.rs"), "pub fn a() {}\n").unwrap();
    let link_to_src = scratch_a.join("link-src");
    create_dir_alias(&link_to_src, &src_a);
    ordinary_launch_gate(&turn_a, &wt_a, false);

    let huge_segment = "x".repeat(WORKSPACE_PENDING_PATH_BYTES + 128);

    // 1. AccessOrIoError (`record_unresolved_scratch_paths`): oversized `.tmp/`
    // path while active checks are open must route to the global overflow
    // summary without retaining any oversized path key, and must fence turn A.
    let pending_access = make_pending_for_states(&[&turn_a.state]);
    TEST_WORKSPACE_WATCH_METADATA_ERROR_PATH.with(|slot| {
        *slot.borrow_mut() = Some((
            normalize_user_facing_path(&blocked_dir),
            std::io::ErrorKind::PermissionDenied,
        ));
    });
    let oversized_blocked = blocked_dir.join(&huge_segment);
    assert!(oversized_blocked.as_os_str().len() > WORKSPACE_PENDING_PATH_BYTES);
    let _ = ingest_workspace_notify_event(
        &pending_access,
        Ok(NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Data(
            notify::event::DataChange::Any,
        )))
        .add_path(oversized_blocked)),
        EngramHost::watcher_arrival_now(),
        now,
    );
    TEST_WORKSPACE_WATCH_METADATA_ERROR_PATH.with(|slot| *slot.borrow_mut() = None);
    let (batch, drain_id) = pending_access.lock().unwrap().take_at_for_drain(now);
    assert!(!batch.is_empty());
    assert!(
        batch
            .iter()
            .all(|(p, _)| p.as_os_str().len() <= WORKSPACE_PENDING_PATH_BYTES),
        "access-error active queue must never retain >16 KiB path keys"
    );
    let _ = turn_a.state.process_workspace_dirty_batch_with_retarget(
        batch,
        Some(&pending_access),
        drain_id,
    );
    assert!(
        turn_a.record(|r| r.engram.carried_checks[0].fence.is_some()),
        "oversized access-error scratch path must fail closed via overflow and fence A"
    );

    // 2a. MissingIntermediate (`record_missing_intermediate_scratch_paths`) with
    // a short missing ancestor: must retain ONLY the bounded missing ancestor
    // (<= 16 KiB) and NOT fence while that ancestor stays absent.
    {
        let mut inner = turn_a.state.inner.lock().unwrap();
        let idx = inner.find_session_index(&turn_a.session_id).unwrap();
        inner.sessions[idx].engram.carried_checks[0].fence = None;
    }
    let pending_missing_short = make_pending_for_states(&[&turn_a.state]);
    let oversized_under_vanished = scratch_a.join("vanished").join(&huge_segment).join("leaf");
    assert!(oversized_under_vanished.as_os_str().len() > WORKSPACE_PENDING_PATH_BYTES);
    let _ = ingest_workspace_notify_event(
        &pending_missing_short,
        Ok(NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Data(
            notify::event::DataChange::Any,
        )))
        .add_path(oversized_under_vanished)),
        EngramHost::watcher_arrival_now(),
        now,
    );
    let (batch, drain_id) = pending_missing_short.lock().unwrap().take_at_for_drain(now);
    assert!(
        batch
            .iter()
            .all(|(p, _)| p.as_os_str().len() <= WORKSPACE_PENDING_PATH_BYTES),
        "missing-intermediate active queue must never retain >16 KiB full path keys"
    );
    assert!(
        batch
            .iter()
            .any(|(_, fact)| fact.scratch_missing_overflow_ancestor),
        "oversized path under short missing ancestor must route to bounded missing-ancestor tracking"
    );
    let _ = turn_a.state.process_workspace_dirty_batch_with_retarget(
        batch,
        Some(&pending_missing_short),
        drain_id,
    );
    assert!(
        turn_a.record(|r| r.engram.carried_checks[0].fence.is_none()),
        "still-absent bounded missing ancestor must stay unfenced"
    );

    // 2b. MissingIntermediate where the first missing component itself exceeds
    // 16 KiB: inject `NotFound` deterministically so both Windows and Linux
    // exercise `record_missing_intermediate_scratch_paths`'s `ancestor_oversized`
    // guard (instead of OS `ENAMETOOLONG` routing through `AccessOrIoError`).
    let pending_missing_huge = make_pending_for_states(&[&turn_a.state]);
    let oversized_missing_dir = scratch_a.join(&huge_segment);
    let oversized_first_missing = oversized_missing_dir.join("leaf");
    assert!(oversized_first_missing.as_os_str().len() > WORKSPACE_PENDING_PATH_BYTES);
    TEST_WORKSPACE_WATCH_METADATA_ERROR_PATH.with(|slot| {
        *slot.borrow_mut() = Some((
            normalize_user_facing_path(&oversized_missing_dir),
            std::io::ErrorKind::NotFound,
        ));
    });
    let _ = ingest_workspace_notify_event(
        &pending_missing_huge,
        Ok(NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Data(
            notify::event::DataChange::Any,
        )))
        .add_path(oversized_first_missing)),
        EngramHost::watcher_arrival_now(),
        now,
    );
    TEST_WORKSPACE_WATCH_METADATA_ERROR_PATH.with(|slot| *slot.borrow_mut() = None);
    let (batch, drain_id) = pending_missing_huge.lock().unwrap().take_at_for_drain(now);
    assert!(!batch.is_empty());
    assert!(
        batch
            .iter()
            .all(|(p, _)| p.as_os_str().len() <= WORKSPACE_PENDING_PATH_BYTES),
        "oversized first missing ancestor must never be retained in missing-ancestor map"
    );
    let _ = turn_a.state.process_workspace_dirty_batch_with_retarget(
        batch,
        Some(&pending_missing_huge),
        drain_id,
    );
    assert!(
        turn_a.record(|r| r.engram.carried_checks[0].fence.is_some()),
        "oversized first missing ancestor must fail closed via missing overflow summary and fence A"
    );

    // 3. ConfirmedLink (`record_confirmed_scratch_aliases`): oversized resolved
    // target through `.tmp/link-src/<>16KiB>` must route to bounded target-root
    // overflow (<= 16 KiB) and still fence A while keeping UI SSE suppressed.
    {
        let mut inner = turn_a.state.inner.lock().unwrap();
        let idx = inner.find_session_index(&turn_a.session_id).unwrap();
        inner.sessions[idx].engram.carried_checks[0].fence = None;
    }
    let pending_alias = make_pending_for_states(&[&turn_a.state]);
    let oversized_alias_leaf = link_to_src.join(&huge_segment);
    assert!(oversized_alias_leaf.as_os_str().len() > WORKSPACE_PENDING_PATH_BYTES);
    let _ = ingest_workspace_notify_event(
        &pending_alias,
        Ok(NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Data(
            notify::event::DataChange::Any,
        )))
        .add_path(oversized_alias_leaf)),
        EngramHost::watcher_arrival_now(),
        now,
    );
    let (batch, drain_id) = pending_alias.lock().unwrap().take_at_for_drain(now);
    assert!(!batch.is_empty());
    assert!(
        batch
            .iter()
            .all(|(p, _)| p.as_os_str().len() <= WORKSPACE_PENDING_PATH_BYTES),
        "confirmed-alias active queue must never retain >16 KiB resolved target paths"
    );
    let published = turn_a.state.process_workspace_dirty_batch_with_retarget(
        batch,
        Some(&pending_alias),
        drain_id,
    );
    assert!(
        published.is_empty(),
        "oversized confirmed-alias overflow must keep UI SSE suppressed"
    );
    assert!(
        turn_a.record(|r| r.engram.carried_checks[0].fence.is_some()),
        "oversized confirmed-alias target must route to target-root overflow and fence A"
    );
}
