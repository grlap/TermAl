use super::*;
use crate::api::WorkspaceFilesChangedEvent;
use crate::paths::normalize_user_facing_path;
use crate::test_support::temp_root::TestTempRoot;
use crate::workspace_watch::{
    TEST_WATCH_ATTRIBUTION_VISITS, ingest_workspace_notify_event, windows_watch_path,
};
use notify::event::{CreateKind, ModifyKind, RemoveKind, RenameMode};
use notify::{Event, EventKind};
use std::fs;

#[test]
fn selecting_a_connector_retires_scratch_even_when_listing_fails() {
    let temp = TestTempRoot::create("watch-owner");
    let root = temp.join("packages");
    let scratch = root.join(".tmp");
    let sibling = root.join("src");
    // Both were eligible when the owner was the outer workspace.
    let mut branch = Branch::default();
    branch.installed.insert(scratch.clone(), None);
    branch.installed.insert(sibling.clone(), None);
    let mut changes = Vec::new();
    let (complete, _) = branch.sync(
        &root,
        &root,
        &Directories::new(),
        &BTreeSet::new(),
        &mut BTreeSet::new(),
        &mut |path, mode| {
            changes.push((path.to_owned(), mode));
            true
        },
    );
    assert!(!complete);
    assert_eq!(changes, [(scratch, None)]);
    assert_eq!(branch.installed, Directories::from([(sibling, None)]));
}

#[test]
fn recursive_child_past_max_path_can_be_watched() {
    use notify::Watcher;
    use std::os::windows::ffi::OsStrExt;

    let root = TestTempRoot::create("watch-long");
    // The separator plus one child name takes the logical path to 261 units.
    let child = root.join("x".repeat(260 - root.as_os_str().encode_wide().count()));
    fs::create_dir(&child).unwrap();
    let mut watcher = notify::recommended_watcher(|_: notify::Result<Event>| {}).unwrap();
    watcher
        .watch(
            &windows_watch_path(root.path()),
            RecursiveMode::NonRecursive,
        )
        .unwrap();
    watcher
        .watch(&windows_watch_path(&child), RecursiveMode::Recursive)
        .unwrap();
    watcher.unwatch(&windows_watch_path(&child)).unwrap();
}

#[test]
fn backend_keys_round_trip_to_logical_drive_and_share_paths() {
    for (logical, key) in [
        (r"C:\repo\src", r"\\?\C:\repo\src"),
        (r"\\server\share\src", r"\\?\UNC\server\share\src"),
    ] {
        let backend = windows_watch_path(Path::new(logical));
        assert_eq!(backend, Path::new(key));
        assert_eq!(normalize_user_facing_path(&backend), Path::new(logical));
    }
}

struct Fixture {
    state: AppState,
    pending: Mutex<WorkspacePendingChanges>,
    snapshot: WorkspaceWatchSnapshot,
    split: SplitWatches,
    root: PathBuf,
    now: Instant,
    watches: BTreeMap<PathBuf, RecursiveMode>,
    refuse: Option<PathBuf>,
    refused: usize,
    registrations: usize,
}

impl Fixture {
    fn new() -> Self {
        let state = crate::tests::test_app_state();
        let temp = state.test_temp_root.as_ref().unwrap().path();
        let root = normalize_user_facing_path(&fs::canonicalize(temp).unwrap()).join("repo");
        fs::create_dir(&root).unwrap();
        let live = state
            .inner
            .lock()
            .unwrap()
            .workspace_watch_live_roots
            .clone();
        let mut pending = WorkspacePendingChanges::default();
        pending.live_watch_roots = Some(live);
        let fixture = Self {
            state,
            pending: Mutex::new(pending),
            snapshot: WorkspaceWatchSnapshot::default(),
            split: SplitWatches::default(),
            root,
            now: Instant::now(),
            watches: BTreeMap::new(),
            refuse: None,
            refused: 0,
            registrations: 0,
        };
        fixture.select(&fixture.root);
        fixture
    }

    fn select(&self, path: &Path) {
        self.state.inner.lock().unwrap().create_session(
            crate::wire::Agent::Codex,
            None,
            path.to_string_lossy().into_owned(),
            None,
            None,
        );
    }

    // Model only the kernel's two subscription modes. Each matching handle
    // delivers a separate event through the real callback and counters.
    fn notify(&self, path: &Path, kind: EventKind) {
        for (dir, mode) in &self.watches {
            if path.parent() == Some(dir)
                || (*mode == RecursiveMode::Recursive && path != dir && path.starts_with(dir))
            {
                // notify reports paths under the spelling used to register.
                let event = Event::new(kind).add_path(windows_watch_path(path));
                ingest_workspace_notify_event(&self.pending, Ok(event), self.now);
            }
        }
    }

    fn write(&self, path: &Path) {
        fs::write(path, "change").unwrap();
        self.notify(path, EventKind::Modify(ModifyKind::Any));
    }

    // Return synchronously after the loop's registration step, including
    // publication. No timers or waiting for a silent backend.
    fn tick(&mut self) -> Vec<PathBuf> {
        let mut events = self.state.file_events.subscribe();
        let batch = self.pending.lock().unwrap().take();
        let refreshed =
            self.snapshot
                .refresh_for_batch(&self.state, &self.pending, self.now, &batch);
        let watches = &mut self.watches;
        TEST_WATCH_ATTRIBUTION_VISITS.set(0);
        self.split.sync(
            &mut self.snapshot,
            &self.pending,
            self.now,
            refreshed,
            &self.state,
            &mut |path, mode| {
                assert!(self.state.inner.is_not_held_by_current_thread_for_test());
                let ingress = self.pending.try_lock().unwrap();
                assert!(
                    ingress
                        .live_watch_roots
                        .as_ref()
                        .unwrap()
                        .try_lock()
                        .is_ok()
                );
                self.registrations += 1;
                if let Some(mode) = mode {
                    if self.refuse.as_deref() == Some(path) {
                        self.refused += 1;
                        return false;
                    }
                    assert_eq!(watches.insert(path.to_owned(), mode), None);
                } else {
                    watches.remove(path);
                }
                true
            },
        );
        assert_eq!(TEST_WATCH_ATTRIBUTION_VISITS.get(), 0);
        let mut gaps = Vec::new();
        while let Ok(payload) = events.try_recv() {
            let event: WorkspaceFilesChangedEvent = serde_json::from_str(&payload).unwrap();
            for change in event.changes {
                assert_eq!(change.kind, WorkspaceFileChangeKind::Subtree);
                gaps.push(PathBuf::from(change.path));
            }
        }
        gaps
    }

    fn drain(&mut self) -> Vec<PathBuf> {
        let batch = self.pending.lock().unwrap().take();
        self.snapshot
            .refresh_for_batch(&self.state, &self.pending, self.now, &batch);
        self.state
            .process_workspace_dirty_batch_with_roots(batch, &self.snapshot.roots)
            .into_iter()
            .map(|change| PathBuf::from(change.path))
            .collect()
    }
}

#[test]
fn excluded_writes_never_enter_the_callback_and_ordinary_writes_arrive_once() {
    let mut f = Fixture::new();
    let root = f.root.clone();
    let excluded = ["target", ".git", ".tmp", ".evidence", "node_modules"];
    for dir in excluded {
        fs::create_dir(root.join(dir)).unwrap();
    }
    let nested = root.join("packages/app");
    fs::create_dir_all(nested.join("target")).unwrap();
    f.select(&nested);
    let source = root.join("src/lib.rs");
    fs::create_dir(source.parent().unwrap()).unwrap();
    let outside = root.parent().unwrap().join("outside");
    fs::create_dir(&outside).unwrap();
    crate::tests::fixture_link_directory(&root.join("link"), &outside);
    assert_eq!(f.tick(), [root.clone()]);
    assert!(!f.watches.contains_key(&root.join("link")));
    fs::remove_dir(root.join("link")).unwrap();
    for dir in excluded {
        f.write(&root.join(dir).join("generated"));
    }
    f.write(&nested.join("target/build"));
    assert_eq!(f.pending.lock().unwrap().counts.delivered, 0);
    f.write(&source);
    assert_eq!(f.pending.lock().unwrap().counts.delivered, 1);
    assert_eq!(f.drain(), [source]);
    let file = nested.join("main.rs");
    f.write(&file);
    assert_eq!(f.pending.lock().unwrap().counts.delivered, 2);
    assert_eq!(f.drain(), [file]);
}

#[test]
fn split_rename_halves_change_coverage_and_a_failed_install_retries_without_an_event() {
    let mut f = Fixture::new();
    f.tick();
    let source = f.root.join("src");
    let excluded = f.root.join("target");
    fs::create_dir(&source).unwrap();
    f.refuse = Some(source.clone());
    f.notify(&source, EventKind::Create(CreateKind::Any));
    assert!(f.tick().is_empty());
    assert!(!f.watches.contains_key(&source));
    f.refuse = None;
    f.now += RETRY;
    assert_eq!(f.tick(), [source.clone()]);
    assert_eq!(f.watches[&source], RecursiveMode::Recursive);

    for (from, to) in [(&source, &excluded), (&excluded, &source)] {
        fs::rename(from, to).unwrap();
        f.notify(from, EventKind::Modify(ModifyKind::Name(RenameMode::From)));
        f.notify(to, EventKind::Modify(ModifyKind::Name(RenameMode::To)));
        assert_eq!(f.tick(), [source.clone()]);
        assert!(!f.watches.contains_key(&excluded));
        assert_eq!(f.watches.contains_key(&source), to == &source);
    }
    fs::remove_dir(&source).unwrap();
    f.notify(&source, EventKind::Remove(RemoveKind::Any));
    assert_eq!(f.tick(), [source.clone()]);
    assert!(!f.watches.contains_key(&source));

    // Miss a creation. A subsequent rescan should retain healthy watches.
    fs::create_dir(&source).unwrap();
    f.now += WATCH_BACKSTOP;
    assert_eq!(f.tick(), [source.clone()]);
    let installed = f.registrations;
    let rescan = Event::new(EventKind::Other).set_flag(notify::event::Flag::Rescan);
    ingest_workspace_notify_event(&f.pending, Ok(rescan), f.now);
    assert!(f.tick().is_empty());
    assert_eq!(f.registrations, installed);
    assert_eq!(f.watches[&source], RecursiveMode::Recursive);

    // Unlike a rescan, a backend error can mean a registration was lost.
    f.watches.remove(&source);
    ingest_workspace_notify_event(&f.pending, Err(notify::Error::generic("watch lost")), f.now);
    assert_eq!(f.tick(), [f.root.clone()]);
    assert_eq!(f.watches[&source], RecursiveMode::Recursive);

    // The old spelling can still resolve on a case-insensitive volume.
    // Only the on-disk spelling should survive post-attach validation.
    let renamed = f.root.join("Src");
    let parked = f.root.parent().unwrap().join("parked");
    fs::rename(&source, &parked).unwrap();
    fs::rename(&parked, &renamed).unwrap();
    f.notify(
        &source,
        EventKind::Modify(ModifyKind::Name(RenameMode::From)),
    );
    f.notify(
        &renamed,
        EventKind::Modify(ModifyKind::Name(RenameMode::To)),
    );
    f.tick();
    assert!(!f.watches.contains_key(&source));
    assert_eq!(f.watches[&renamed], RecursiveMode::Recursive);
}

#[test]
fn a_file_hint_and_persistent_child_failure_do_not_reprobe_siblings() {
    use super::super::TEST_DIRECTORY_OPENS;
    let mut f = Fixture::new();
    let source = f.root.join("src");
    fs::create_dir(&source).unwrap();
    fs::create_dir(f.root.join("sibling")).unwrap();
    f.refuse = Some(source.clone());
    assert_eq!(f.tick(), [f.root.clone()]);
    assert_eq!(f.refused, 1);
    assert!(!f.watches.contains_key(&source));

    // The initial full scan failed to attach src. Recover without a hint
    // or another enumeration, then deliver changes inside it.
    f.refuse = None;
    f.now += RETRY;
    TEST_DIRECTORY_OPENS.set(0);
    assert_eq!(f.tick(), [source.clone()]);
    // One root probe plus identity and post-attach validation for src.
    assert!(TEST_DIRECTORY_OPENS.get() <= 3);
    f.write(&source.join("main.rs"));
    assert_eq!(f.drain(), [source.join("main.rs")]);

    let file = f.root.join("settings");
    fs::write(&file, "value").unwrap();
    TEST_DIRECTORY_OPENS.set(0);
    f.notify(&file, EventKind::Create(CreateKind::Any));
    assert!(f.tick().is_empty());
    assert_eq!(TEST_DIRECTORY_OPENS.get(), 0);

    let denied = f.root.join("denied");
    fs::create_dir(&denied).unwrap();
    f.refused = 0;
    f.refuse = Some(denied.clone());
    f.notify(&denied, EventKind::Create(CreateKind::Any));
    // A simultaneous full pass consumes the name hint. Its retry must
    // still be targeted, and a continuing refusal must not loop.
    let rescan = Event::new(EventKind::Other).set_flag(notify::event::Flag::Rescan);
    ingest_workspace_notify_event(&f.pending, Ok(rescan), f.now);
    assert!(f.tick().is_empty());
    assert_eq!(f.refused, 1);
    f.now += RETRY;
    TEST_DIRECTORY_OPENS.set(0);
    assert!(f.tick().is_empty());
    assert!(TEST_DIRECTORY_OPENS.get() <= 2);
    assert_eq!(f.refused, 2);
    f.now += RETRY;
    assert!(f.tick().is_empty());
    assert_eq!(f.refused, 2);
    f.now += WATCH_BACKSTOP;
    assert!(f.tick().is_empty());
    assert_eq!(f.refused, 3);
    f.now += RETRY;
    assert!(f.tick().is_empty());
    assert_eq!(f.refused, 3);
    f.refuse = None;
    f.now += WATCH_BACKSTOP;
    assert_eq!(f.tick(), [denied]);
}

#[test]
fn selecting_and_removing_an_inner_root_changes_the_connectors_mode() {
    let mut f = Fixture::new();
    let connector = f.root.join("packages");
    let nested = connector.join("app");
    fs::create_dir_all(nested.join("target")).unwrap();
    f.tick();
    assert_eq!(f.watches[&connector], RecursiveMode::Recursive);
    f.select(&nested);
    f.tick();
    assert_eq!(f.watches[&connector], RecursiveMode::NonRecursive);
    assert_eq!(f.watches[&nested], RecursiveMode::NonRecursive);
    let missing = connector.join(".tmp/checkout");
    assert_eq!(
        super::super::covering_directory(&missing, &f.snapshot.plan.desired, &f.snapshot.roots)
            .unwrap()
            .root,
        connector
    );
    f.write(&nested.join("target/cache"));
    assert_eq!(f.pending.lock().unwrap().counts.delivered, 0);
    f.state.inner.lock().unwrap().remove_session_at(1).unwrap();
    f.tick();
    assert_eq!(f.watches[&connector], RecursiveMode::Recursive);
    assert!(!f.watches.contains_key(&nested));
    f.write(&nested.join("app.rs"));
    assert_eq!(f.pending.lock().unwrap().counts.delivered, 1);
    assert_eq!(f.drain(), [nested.join("app.rs")]);
}

#[test]
fn selected_worktree_below_scratch_publishes_one_gap_on_silent_loss_and_rearms_on_return() {
    let mut f = Fixture::new();
    let scratch = f.root.join(".tmp");
    let selected = scratch.join("checkout");
    let parked = f.root.parent().unwrap().join("parked");
    let source = selected.join("src/main.rs");
    fs::create_dir_all(source.parent().unwrap()).unwrap();
    let second = selected.join("tests");
    fs::create_dir(&second).unwrap();
    f.select(&selected);
    f.tick();
    assert!(!f.watches.contains_key(&scratch));
    f.write(&source);
    assert_eq!(f.drain(), [source.clone()]);

    fs::rename(&scratch, &parked).unwrap();
    f.now += RETRY;
    assert_eq!(f.tick(), [selected.clone()]);
    assert_eq!(f.watches.len(), 1);
    f.now += RETRY;
    assert!(f.tick().is_empty());
    fs::rename(&parked, &scratch).unwrap();
    f.now += RETRY;
    assert_eq!(f.tick(), [selected.clone()]);
    assert_eq!(f.watches[&second], RecursiveMode::Recursive);
    f.write(&source);
    assert_eq!(f.drain(), [source.clone()]);

    // The old directory still exists, but its original name now resolves
    // to a different ID. Simulate the backend silently dropping its handles.
    fs::rename(&scratch, &parked).unwrap();
    f.watches.retain(|path, _| !path.starts_with(&selected));
    fs::create_dir_all(source.parent().unwrap()).unwrap();
    fs::create_dir(&second).unwrap();
    f.now += RETRY;
    assert_eq!(f.tick(), [selected]);
    assert_eq!(f.watches[&second], RecursiveMode::Recursive);
    f.write(&source);
    assert_eq!(f.drain(), [source]);
    let installed = f.registrations;
    f.now += RETRY;
    assert!(f.tick().is_empty());
    f.now += WATCH_BACKSTOP;
    assert!(f.tick().is_empty());
    assert_eq!(f.registrations, installed);
}
