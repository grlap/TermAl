// active-turn file change tracking tests.
//
// domain: when an agent turn is active on a session, TermAl subscribes to
// filesystem notifications (via `notify`) against the session's workdir and
// records each touched path into `SessionRecord.active_turn_file_changes`.
// when the turn ends the accumulated set is flushed as a single
// `Message::FileChanges` summary entry in the session transcript so the user
// can see what the agent changed in that turn.
//
// the production entry points these tests exercise:
//   - `StateInner.record_active_turn_file_changes` — ingests
//     `WorkspaceFileChangeEvent`s from the watcher and dispatches them into
//     the right session's `active_turn_file_changes` map. events for paths
//     outside a session's workdir are ignored. when two events describe the
//     same path, one with a `session_id` hint and one without, the hinted
//     event wins (the unhinted copy is treated as a duplicate on other
//     sessions sharing the same project root).
//   - `push_active_turn_file_changes_on_record` — drains the map into a
//     `Message::FileChanges` transcript entry with a pluralized title.
//   - `finish_active_turn_file_change_tracking` — called when the turn ends
//     (e.g. via `finish_turn_ok_if_runtime_matches`). it closes the turn and,
//     if a turn was in fact active, opens a short grace window via
//     `active_turn_file_change_grace_deadline = now + ACTIVE_TURN_FILE_CHANGE_GRACE`
//     (currently 750 ms). if no turn was active it is a no-op that clears
//     any stale tracking state.
//
// grace window rationale: filesystem watchers debounce, so a file the agent
// modified during its turn can surface as a `WorkspaceFileChangeEvent` a few
// hundred milliseconds after the turn technically finishes. without a grace
// window those late events would either attach to the next turn (wrong
// attribution) or be dropped entirely. during the grace window,
// `record_active_turn_file_changes` still accepts matching paths, emits a
// late `Message::FileChanges` summary once the first late event lands, and
// then closes the window so subsequent late events do not double-post.
//
// session-scoped hints rationale: multiple sessions can share the same
// project root (e.g. two codex sessions pointed at the same repo). the
// watcher cannot, on its own, decide which session owns a change. if the
// runtime emits a `session_id` hint on the event, that hint is authoritative
// and the same path must not be fanned out to the other sessions sharing
// the workdir.

use super::*;

struct BlockedFileChangeCapture {
    release: Option<mpsc::Sender<()>>,
    worker: Option<std::thread::JoinHandle<usize>>,
}

impl BlockedFileChangeCapture {
    fn finish(mut self) -> usize {
        self.release.take().unwrap().send(()).unwrap();
        self.worker.take().unwrap().join().unwrap()
    }
}

impl Drop for BlockedFileChangeCapture {
    fn drop(&mut self) {
        if let Some(release) = self.release.take() {
            let _ = release.send(());
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

struct ResetFileChangeCaptureHooksOnDrop;

impl Drop for ResetFileChangeCaptureHooksOnDrop {
    fn drop(&mut self) {
        PATH_NORMALIZATION_TEST_HOOK.with(|hook| *hook.borrow_mut() = None);
        FILE_CHANGE_DELETED_OWNER_TEST_HOOK.with(|hook| *hook.borrow_mut() = None);
    }
}

fn block_file_change_capture(
    state: &Arc<AppState>,
    events: Vec<WorkspaceFileChangeEvent>,
) -> BlockedFileChangeCapture {
    let state = Arc::clone(state);
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let worker = std::thread::spawn(move || {
        let _reset_hooks = ResetFileChangeCaptureHooksOnDrop;
        let dropped = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = Arc::clone(&dropped);
        FILE_CHANGE_DELETED_OWNER_TEST_HOOK.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move |count| {
                counter.store(count, std::sync::atomic::Ordering::SeqCst);
            }));
        });
        let gate = std::cell::Cell::new(Some((entered_tx, release_rx)));
        PATH_NORMALIZATION_TEST_HOOK.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move |_| {
                if let Some((entered_tx, release_rx)) = gate.take() {
                    if entered_tx.send(()).is_ok() {
                        let _ = release_rx.recv();
                    }
                }
            }));
        });
        state.record_active_turn_file_changes(&events);
        dropped.load(std::sync::atomic::Ordering::SeqCst)
    });
    let blocked = BlockedFileChangeCapture {
        release: Some(release_tx),
        worker: Some(worker),
    };
    entered_rx.recv().expect(
        "blocked file change capture worker exited before entering path normalization hook",
    );
    blocked
}

fn file_change_capture_fixture() -> (Arc<AppState>, String, String) {
    let state = Arc::new(test_app_state());
    let root = state.test_temp_root.as_ref().unwrap().path().to_path_buf();
    let owner = {
        let mut inner = state.inner.lock().unwrap();
        let created = inner.create_session(
            Agent::Codex,
            None,
            root.to_string_lossy().into_owned(),
            None,
            None,
        );
        let record = inner.sessions.last_mut().unwrap();
        record.active_turn_generation = 1;
        record.active_turn_start_message_count = Some(record.session.messages.len());
        record.file_change_tracking = Some(Arc::new(FileChangeTrackingLifetime::new(Some((
            "original-prompt".to_owned(),
            global_message_index(record, record.session.messages.len()),
        )))));
        push_session_markdown_note_on_record(
            record,
            "original-prompt".to_owned(),
            "Original prompt",
            "fixture".to_owned(),
        );
        // The ordinary observed trace carries the captured naming scope and
        // source root (`observed_naming_identity`, `observed_source_root`).
        // Its claim and run ids are private and never reach the evidence note.
        let mut trace = EngramRuntimeObservedTurn::started(
            "original-prompt".to_owned(),
            record.active_turn_generation,
        );
        trace.opening_root = Some(EngramRuntimeOpeningRoot {
            store: EngramAuthorityStoreKey {
                database_path: root.join("store"),
                project_id: "original-project".to_owned(),
            },
            binding: EngramControlWorkBinding {
                root_execution_id: "private-root-execution".to_owned(),
                work_id: "original-work".to_owned(),
                run_id: "private-run".to_owned(),
                work_revision: 1,
                claim_id: "private-claim".to_owned(),
                claim_fence: 1,
            },
            provenance: EngramRootCapture::Unconfirmed,
            source_root: Some(EngramTurnSourceRoot {
                root: root.join("sibling-root").to_string_lossy().into_owned(),
                common_dir_key: "original-store".to_owned(),
                short_ref: "original-work".to_owned(),
                claim_id: "original-claim".to_owned(),
                generation: 1,
                sealed_revision: None,
                sealed_source_id: None,
            }),
        });
        record.engram.unadmitted_active_turn = Some(trace);
        created.session.id
    };
    let path = root.join("deleted.rs").to_string_lossy().into_owned();
    (state, owner, path)
}

fn file_change_capture_event(
    owner: &str,
    path: &str,
    kind: WorkspaceFileChangeKind,
) -> WorkspaceFileChangeEvent {
    WorkspaceFileChangeEvent {
        path: path.to_owned(),
        kind,
        root_path: None,
        session_id: Some(owner.to_owned()),
        mtime_ms: None,
        size_bytes: None,
    }
}

fn named_root_completion_fixture() -> (Arc<AppState>, String, String) {
    let (state, owner, _) = file_change_capture_fixture();
    let root = state.test_temp_root.as_ref().unwrap().path().to_path_buf();
    init_git_document_test_repo(&root);
    fs::write(root.join("fixture.txt"), "fixture\n").unwrap();
    run_git_test_command_output(&root, &["add", "--", "fixture.txt"]);
    run_git_test_command_output(&root, &["commit", "--no-gpg-sign", "-m", "fixture"]);
    let named_root = root.join("sibling-root");
    run_git_test_command_output(
        &root,
        &[
            "worktree",
            "add",
            "--detach",
            named_root.to_str().unwrap(),
            "HEAD",
        ],
    );
    let workdir = root.join("session-dir");
    fs::create_dir(&workdir).unwrap();
    let path = named_root.join("generated.rs");
    fs::write(&path, "fn generated() {}\n").unwrap();
    assert!(!path.starts_with(&workdir));
    let (handle, _receiver) = test_codex_runtime_handle("file-change-completion");
    let mut inner = state.inner.lock().unwrap();
    let record = &mut inner.sessions[0];
    record.runtime = SessionRuntime::Codex(handle);
    record.session.workdir = workdir.to_string_lossy().into_owned();
    record.session.status = SessionStatus::Active;
    record.engram.observed_source_root_mut().unwrap().root =
        named_root.to_string_lossy().into_owned();
    drop(inner);
    (state, owner, path.to_string_lossy().into_owned())
}

fn complete_named_root_turn(state: &AppState, owner: &str) {
    let (token, turn_ref) = {
        let inner = state.inner.lock().unwrap();
        let record = &inner.sessions[0];
        (
            record.runtime.runtime_token().unwrap(),
            record.engram.observed_turn_ref().unwrap().to_owned(),
        )
    };
    // Run the real terminal path, which consumes the observation trace before
    // completing file tracking. No Engram connection is needed for attribution.
    state
        .finish_turn_ok_if_runtime_and_generation_match(owner, &token, 1)
        .unwrap();
    let mut inner = state.inner.lock().unwrap();
    let record = &mut inner.sessions[0];
    assert!(record.engram.unadmitted_active_turn.is_none());
    assert_eq!(
        record.engram.runtime_closed_turn_ref.as_deref(),
        Some(turn_ref.as_str())
    );
    assert_eq!(record.session.status, SessionStatus::Idle);
    assert!(record.active_turn_start_message_count.is_none());
    assert!(record.active_turn_file_change_grace_deadline.is_some());
    // Start eligibility at the completion boundary without depending on how
    // long persistence or queue reconciliation took on the test host.
    record.active_turn_file_change_grace_deadline =
        Some(std::time::Instant::now() + ACTIVE_TURN_FILE_CHANGE_GRACE);
}

fn assert_named_root_late_summary(state: &AppState, path: &str) {
    let inner = state.inner.lock().unwrap();
    let record = &inner.sessions[0];
    let summaries = record
        .session
        .messages
        .iter()
        .filter_map(|message| match message {
            Message::FileChanges { files, .. } => Some(files),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        summaries.len(),
        1,
        "the completed turn retains its file summary"
    );
    assert_eq!(summaries[0].len(), 1);
    assert_eq!(summaries[0][0].path, path);
    assert_eq!(summaries[0][0].kind, WorkspaceFileChangeKind::Created);
    assert!(!record.session.messages.iter().any(|message|
        matches!(message, Message::Markdown { title, .. } if title == "Unresolved file changes")));
    assert!(record.active_turn_file_changes.is_empty());
}

#[test]
fn named_root_late_event_survives_actual_observation_close() {
    let _scope = TestTempRootDirectoryScope::repository_local();
    let (state, owner, path) = named_root_completion_fixture();
    complete_named_root_turn(&state, &owner);
    state.record_active_turn_file_changes(&[file_change_capture_event(
        &owner,
        &path,
        WorkspaceFileChangeKind::Created,
    )]);
    assert_named_root_late_summary(&state, &path);
}

#[test]
fn named_root_capture_applied_after_actual_observation_close_stays_resolved() {
    let _scope = TestTempRootDirectoryScope::repository_local();
    let (state, owner, path) = named_root_completion_fixture();
    let capture = block_file_change_capture(
        &state,
        vec![file_change_capture_event(
            &owner,
            &path,
            WorkspaceFileChangeKind::Created,
        )],
    );
    complete_named_root_turn(&state, &owner);
    assert_eq!(capture.finish(), 0);
    assert_named_root_late_summary(&state, &path);
}

#[test]
fn named_root_completion_keeps_pre_close_scope_change_fences() {
    let _scope = TestTempRootDirectoryScope::repository_local();
    for change in ["claim", "store", "seal", "naming"] {
        let (state, owner, path) = named_root_completion_fixture();
        let capture = block_file_change_capture(
            &state,
            vec![file_change_capture_event(
                &owner,
                &path,
                WorkspaceFileChangeKind::Created,
            )],
        );
        {
            let mut inner = state.inner.lock().unwrap();
            let record = &mut inner.sessions[0];
            match change {
                "claim" => {
                    record.engram.observed_source_root_mut().unwrap().claim_id =
                        "replacement-claim".to_owned()
                }
                "store" => {
                    record
                        .engram
                        .observed_source_root_mut()
                        .unwrap()
                        .common_dir_key = "replacement-store".to_owned()
                }
                "seal" => {
                    record
                        .engram
                        .observed_source_root_mut()
                        .unwrap()
                        .sealed_revision = Some("sealed".to_owned())
                }
                "naming" => {
                    record
                        .engram
                        .unadmitted_active_turn
                        .as_mut()
                        .unwrap()
                        .opening_root
                        .as_mut()
                        .unwrap()
                        .store
                        .project_id = "replacement-project".to_owned()
                }
                _ => unreachable!(),
            }
        }
        complete_named_root_turn(&state, &owner);
        assert_eq!(capture.finish(), 0);
        let inner = state.inner.lock().unwrap();
        let messages = &inner.sessions[0].session.messages;
        assert!(
            !messages
                .iter()
                .any(|message| matches!(message, Message::FileChanges { .. })),
            "{change}"
        );
        assert_eq!(
            messages
                .iter()
                .filter(|message| matches!(message,
            Message::Markdown { title, .. } if title == "Unresolved file changes"))
                .count(),
            1,
            "{change}"
        );
    }
}

#[test]
fn global_file_changes_summary_covers_distinct_workdir_and_named_root() {
    let (state, owner, _) = file_change_capture_fixture();
    let root = state.test_temp_root.as_ref().unwrap().path().to_path_buf();
    let workdir = root.join("session-dir");
    fs::create_dir_all(&workdir).unwrap();
    state.inner.lock().unwrap().sessions[0].session.workdir =
        workdir.to_string_lossy().into_owned();
    let source_path = root
        .join("sibling-root/source.rs")
        .to_string_lossy()
        .into_owned();
    state.record_active_turn_file_changes(&[file_change_capture_event(
        &owner,
        &source_path,
        WorkspaceFileChangeKind::Modified,
    )]);
    state.record_active_turn_file_changes(&[file_change_capture_event(
        &owner,
        "",
        WorkspaceFileChangeKind::Subtree,
    )]);
    let mut inner = state.inner.lock().unwrap();
    let record = &mut inner.sessions[0];
    assert_eq!(record.active_turn_file_changes.len(), 1);
    assert_eq!(
        record.active_turn_file_changes.get(""),
        Some(&WorkspaceFileChangeKind::Subtree)
    );
    assert!(push_active_turn_file_changes_on_record(
        record,
        "global-summary".to_owned()
    ));
    let Message::FileChanges { files, .. } = record.session.messages.last().unwrap() else {
        panic!("persisted file summary")
    };
    assert_eq!(files.len(), 1);
    assert!(files[0].path.is_empty());
    assert_eq!(files[0].kind, WorkspaceFileChangeKind::Subtree);
}

// These fixtures create their own Git policy. They exercise notification
// delivery and attribution; no native recursive watcher or tree walk runs.
fn ignored_tree_delivery(state: &AppState, paths: &[PathBuf]) -> Vec<WorkspaceFileChangeEvent> {
    let mut pending = WorkspacePendingChanges::default();
    for path in paths {
        pending.ingest(
            Ok(
                NotifyEvent::new(NotifyEventKind::Create(notify::event::CreateKind::File))
                    .add_path(path.clone()),
            ),
            std::time::Instant::now(),
        );
    }
    state.process_workspace_dirty_batch(pending.take())
}

#[test]
fn watcher_ignored_tree_does_not_publish_or_attribute_checkout_contents() {
    let _scope = TestTempRootDirectoryScope::repository_local();
    let (state, owner, _) = file_change_capture_fixture();
    let root = state.test_temp_root.as_ref().unwrap().path().to_path_buf();
    init_git_document_test_repo(&root);
    fs::write(root.join(".gitignore"), ".worktrees/\n").unwrap();
    let ignored = root.join(".worktrees/new-checkout");
    fs::create_dir_all(ignored.join("src")).unwrap();
    let files = [ignored.join("src/lib.rs"), ignored.join("Cargo.toml")];
    for file in &files {
        fs::write(file, "fixture\n").unwrap();
    }
    let publication = ignored_tree_delivery(&state, &files);
    assert!(
        publication.is_empty(),
        "ignored checkout must not reach UI publication: {} entries",
        publication.len()
    );
    let inner = state.inner.lock().unwrap();
    let record = inner
        .sessions
        .iter()
        .find(|r| r.session.id == owner)
        .unwrap();
    assert!(
        record.active_turn_file_changes.is_empty(),
        "ignored checkout must not enter the turn summary"
    );
}

#[test]
fn watcher_ignored_tree_filter_keeps_tracked_and_nonignored_untracked_changes() {
    let _scope = TestTempRootDirectoryScope::repository_local();
    let (state, owner, _) = file_change_capture_fixture();
    let root = state.test_temp_root.as_ref().unwrap().path().to_path_buf();
    init_git_document_test_repo(&root);
    fs::write(root.join(".gitignore"), "*.generated\n").unwrap();
    let tracked = root.join("tracked.generated");
    let untracked = root.join("new.rs");
    fs::write(&tracked, "tracked fixture\n").unwrap();
    run_git_test_command_output(&root, &["add", "-f", "--", "tracked.generated"]);
    fs::write(&untracked, "untracked fixture\n").unwrap();
    let files = [tracked, untracked];
    let publication = ignored_tree_delivery(&state, &files);
    assert_eq!(
        publication.len(),
        2,
        "Git-ignored tracked files still require refresh"
    );
    let inner = state.inner.lock().unwrap();
    let record = inner
        .sessions
        .iter()
        .find(|r| r.session.id == owner)
        .unwrap();
    for path in &files {
        assert!(
            record
                .active_turn_file_changes
                .contains_key(&path.to_string_lossy().into_owned())
        );
    }
}

// Charge one exact path at the ordinary trie boundary, independently of
// any extra state the watcher keeps for unconfirmed notifications.
fn ordinary_single_path_budget(path: &FsPath) -> usize {
    use std::mem::size_of;
    type Fact = (WorkspaceFileChangeKind, bool, bool, Option<NotifyEventKind>);
    type Node = (
        BTreeMap<std::ffi::OsString, ()>,
        Option<Fact>,
        Option<Fact>,
        bool,
        usize,
        usize,
        usize,
    );
    let mut budget = size_of::<Node>() + size_of::<Fact>();
    for part in path.components() {
        let key = part.as_os_str().to_owned();
        budget += size_of::<Node>() + key.capacity() * size_of::<u16>() + 128;
        budget += key.len() * 2 + 1;
    }
    budget
}

#[test]
fn watcher_ignored_tree_routes_active_nested_worktree_changes_to_its_own_turn() {
    let _scope = TestTempRootDirectoryScope::repository_local();
    let (state, owner, _) = file_change_capture_fixture();
    let root = state.test_temp_root.as_ref().unwrap().path().to_path_buf();
    init_git_document_test_repo(&root);
    fs::write(root.join(".gitignore"), ".worktrees/\n").unwrap();
    let nested = root.join(".worktrees").join("active");
    run_git_test_command_output(&root, &["add", "--", ".gitignore"]);
    run_git_test_command_output(
        &root,
        &[
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "commit",
            "--no-gpg-sign",
            "-m",
            "fixture",
        ],
    );
    run_git_test_command_output(
        &root,
        &[
            "worktree",
            "add",
            "--detach",
            nested.to_str().unwrap(),
            "HEAD",
        ],
    );
    let child = {
        let mut inner = state.inner.lock().unwrap();
        let created = inner.create_session(
            Agent::Codex,
            None,
            nested.to_string_lossy().into_owned(),
            None,
            None,
        );
        let record = inner.sessions.last_mut().unwrap();
        record.active_turn_generation = 1;
        record.active_turn_start_message_count = Some(record.session.messages.len());
        created.session.id
    };
    let path = nested.join("real.rs");
    fs::write(&path, "real nested source\n").unwrap();
    let mut pending = WorkspacePendingChanges::default();
    pending.test_byte_budget = Some(ordinary_single_path_budget(&path));
    pending.watch_roots.extend([root, nested]);
    let event = NotifyEvent::new(NotifyEventKind::Create(notify::event::CreateKind::File))
        .add_path(path.clone());
    pending.ingest(Ok(event), std::time::Instant::now());
    let publication = state.process_workspace_dirty_batch(pending.take());
    assert_eq!(
        publication.len(),
        1,
        "only the nested source change is published"
    );
    assert!(
        publication[0].root_path.is_none(),
        "publication must also refresh tabs opened from sibling session roots"
    );
    let inner = state.inner.lock().unwrap();
    let ancestor = inner
        .sessions
        .iter()
        .find(|r| r.session.id == owner)
        .unwrap();
    let own = inner
        .sessions
        .iter()
        .find(|r| r.session.id == child)
        .unwrap();
    assert!(
        ancestor.active_turn_file_changes.is_empty(),
        "parent ignore policy must suppress nested checkout attribution"
    );
    let expected = path.to_string_lossy();
    assert_eq!(
        (
            publication[0].path.as_str(),
            own.active_turn_file_changes.contains_key(expected.as_ref())
        ),
        (expected.as_ref(), true),
        "the ordinary byte budget must retain the exact path in publication and attribution"
    );
}

#[test]
fn watcher_ignored_covering_marker_preserves_active_nested_root_refresh() {
    let _scope = TestTempRootDirectoryScope::repository_local();
    let (state, owner, _) = file_change_capture_fixture();
    let root = state.test_temp_root.as_ref().unwrap().path().to_path_buf();
    init_git_document_test_repo(&root);
    fs::write(root.join(".gitignore"), ".worktrees/\n").unwrap();
    run_git_test_command_output(&root, &["add", "--", ".gitignore"]);
    run_git_test_command_output(
        &root,
        &[
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.invalid",
            "commit",
            "--no-gpg-sign",
            "-m",
            "fixture",
        ],
    );
    let nested = root.join(".worktrees").join("active");
    run_git_test_command_output(
        &root,
        &[
            "worktree",
            "add",
            "--detach",
            nested.to_str().unwrap(),
            "HEAD",
        ],
    );
    let child = {
        let mut inner = state.inner.lock().unwrap();
        let created = inner.create_session(
            Agent::Codex,
            None,
            nested.to_string_lossy().into_owned(),
            None,
            None,
        );
        let record = inner.sessions.last_mut().unwrap();
        record.active_turn_generation = 1;
        record.active_turn_start_message_count = Some(record.session.messages.len());
        created.session.id
    };
    let path = nested.join("real.rs");
    fs::write(&path, "real nested source\n").unwrap();
    let mut pending = WorkspacePendingChanges::default();
    for event in [
        NotifyEvent::new(NotifyEventKind::Create(notify::event::CreateKind::Folder))
            .add_path(root.join(".worktrees")),
        NotifyEvent::new(NotifyEventKind::Create(notify::event::CreateKind::File))
            .add_path(path.clone()),
    ] {
        pending.ingest(Ok(event), std::time::Instant::now());
    }
    let batch = pending.take();
    assert_eq!(
        batch.len(),
        1,
        "covering ingress must absorb the exact child fact"
    );
    let publication = state.process_workspace_dirty_batch(batch);
    assert_eq!(
        publication.len(),
        1,
        "retain only the known nested root's covering refresh"
    );
    assert_eq!(publication[0].path, nested.to_string_lossy());
    assert_eq!(publication[0].kind, WorkspaceFileChangeKind::Subtree);
    assert!(publication[0].root_path.is_none());
    let inner = state.inner.lock().unwrap();
    let ancestor = inner
        .sessions
        .iter()
        .find(|r| r.session.id == owner)
        .unwrap();
    let own = inner
        .sessions
        .iter()
        .find(|r| r.session.id == child)
        .unwrap();
    assert!(ancestor.active_turn_file_changes.is_empty());
    assert_eq!(
        own.active_turn_file_changes.get(nested.to_str().unwrap()),
        Some(&WorkspaceFileChangeKind::Subtree)
    );
}

#[cfg(unix)]
#[test]
fn watcher_ignore_query_preserves_literal_posix_backslashes() {
    let _scope = TestTempRootDirectoryScope::repository_local();
    let (state, owner, _) = file_change_capture_fixture();
    let root = state.test_temp_root.as_ref().unwrap().path().to_path_buf();
    init_git_document_test_repo(&root);
    fs::write(root.join(".gitignore"), "cache/\n").unwrap();
    fs::create_dir(root.join("cache")).unwrap();
    let literal = root.join(r"cache\source.rs");
    let ignored = root.join("cache/source.rs");
    fs::write(&literal, "visible source\n").unwrap();
    fs::write(&ignored, "ignored source\n").unwrap();
    let publication = ignored_tree_delivery(&state, &[literal.clone(), ignored]);
    assert_eq!(publication.len(), 1);
    assert_eq!(publication[0].path, literal.to_string_lossy());
    let inner = state.inner.lock().unwrap();
    let record = inner
        .sessions
        .iter()
        .find(|r| r.session.id == owner)
        .unwrap();
    assert_eq!(record.active_turn_file_changes.len(), 1);
    assert!(
        record
            .active_turn_file_changes
            .contains_key(literal.to_str().unwrap())
    );
}

#[test]
fn watcher_repeated_file_notifications_keep_a_complete_summary_title() {
    let _scope = TestTempRootDirectoryScope::repository_local();
    let (state, _, path) = file_change_capture_fixture();
    fs::write(&path, "first\n").unwrap();
    ignored_tree_delivery(&state, &[PathBuf::from(&path)]);
    fs::write(&path, "second\n").unwrap();
    ignored_tree_delivery(&state, &[PathBuf::from(&path)]);
    let mut inner = state.inner.lock().unwrap();
    let record = &mut inner.sessions[0];
    assert!(push_active_turn_file_changes_on_record(
        record,
        "repeated-summary".to_owned()
    ));
    let Message::FileChanges { title, files, .. } = record.session.messages.last().unwrap() else {
        panic!("file summary")
    };
    assert_eq!(files.len(), 1);
    assert_eq!(title, "1 file changed during turn");
}

#[test]
fn watcher_late_summary_counts_only_its_own_notifications() {
    let _scope = TestTempRootDirectoryScope::repository_local();
    for late_count in [1, 40] {
        let (state, _, _) = file_change_capture_fixture();
        let root = state.test_temp_root.as_ref().unwrap().path().to_path_buf();
        let paths = (0..200)
            .map(|n| {
                let path = root.join(format!("source-{n}.rs"));
                fs::write(&path, "source\n").unwrap();
                path
            })
            .collect::<Vec<_>>();
        // Deliver already-converted batches to isolate turn-summary bounding
        // from the pending trie's independent child limit.
        let events = paths
            .iter()
            .map(|path| {
                file_change_capture_event(
                    "",
                    path.to_str().unwrap(),
                    WorkspaceFileChangeKind::Modified,
                )
            })
            .map(|mut event| {
                event.session_id = None;
                event
            })
            .collect::<Vec<_>>();
        state.record_active_turn_file_changes(&events);
        {
            let mut inner = state.inner.lock().unwrap();
            let record = &mut inner.sessions[0];
            assert!(push_active_turn_file_changes_on_record(
                record,
                "end-summary".to_owned()
            ));
            finish_active_turn_file_change_tracking(record);
        }
        state.record_active_turn_file_changes(&events[..late_count]);
        let inner = state.inner.lock().unwrap();
        let summaries = inner.sessions[0]
            .session
            .messages
            .iter()
            .filter_map(|message| match message {
                Message::FileChanges { title, files, .. } => Some((title, files)),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(summaries.len(), 2);
        assert!(
            summaries[0]
                .0
                .starts_with("200 workspace change notifications")
        );
        assert!(summaries.iter().all(|(_, files)| files.len() <= 32));
        if late_count == 1 {
            assert_eq!(summaries[1].0, "1 file changed during turn");
        } else {
            assert!(
                summaries[1]
                    .0
                    .starts_with("40 workspace change notifications"),
                "late card must exclude the first card's 200 notifications"
            );
        }
    }
}

#[test]
fn watcher_large_change_publication_is_bounded_before_transport_and_turn_summary() {
    let _scope = TestTempRootDirectoryScope::repository_local();
    let (state, owner, _) = file_change_capture_fixture();
    let root = state.test_temp_root.as_ref().unwrap().path().to_path_buf();
    init_git_document_test_repo(&root);
    let mut receiver = state.file_events.subscribe();
    let paths = (0..200)
        .map(|n| {
            let path = root.join(format!("src/d{}/f{}.rs", n / 20, n % 20));
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, "source fixture\n").unwrap();
            path
        })
        .collect::<Vec<_>>();
    ignored_tree_delivery(&state, &paths);
    let payload = receiver
        .try_recv()
        .expect("own source changes must reach transport");
    let event: Value = serde_json::from_str(&payload).unwrap();
    let changes = event["changes"].as_array().unwrap();
    assert!(
        changes.len() <= 32,
        "large change set must be bounded before SSE transport: {} entries",
        changes.len()
    );
    assert_eq!(event["summary"]["observedChanges"].as_u64(), Some(200));
    // A sample alone would hide refreshes for the other files. Covering
    // markers must preserve invalidation for every observed source path.
    for path in &paths {
        assert!(
            changes.iter().any(|change| {
                let candidate = change["path"].as_str().unwrap();
                path == FsPath::new(candidate)
                    || change["kind"] == "subtree"
                        && (candidate.is_empty() || path.starts_with(candidate))
            }),
            "source refresh must remain covered"
        );
    }
    let inner = state.inner.lock().unwrap();
    let record = inner
        .sessions
        .iter()
        .find(|r| r.session.id == owner)
        .unwrap();
    assert!(
        record.active_turn_file_changes.len() <= 32,
        "turn summary storage must also remain bounded"
    );
}

#[test]
fn watcher_subdirectory_session_uses_its_known_project_ignore_policy() {
    let _scope = TestTempRootDirectoryScope::repository_local();
    let (state, owner, _) = file_change_capture_fixture();
    let root = state.test_temp_root.as_ref().unwrap().path().to_path_buf();
    init_git_document_test_repo(&root);
    fs::write(root.join(".gitignore"), "src/cache/\n").unwrap();
    let workdir = root.join("src");
    fs::create_dir_all(workdir.join("cache")).unwrap();
    let project = state
        .create_project(CreateProjectRequest {
            name: None,
            root_path: root.to_string_lossy().into_owned(),
            remote_id: default_local_remote_id(),
        })
        .unwrap();
    {
        let mut inner = state.inner.lock().unwrap();
        let record = inner
            .sessions
            .iter_mut()
            .find(|record| record.session.id == owner)
            .unwrap();
        record.session.workdir = workdir.to_string_lossy().into_owned();
        record.session.project_id = Some(project.project_id);
    }
    let ignored = workdir.join("cache").join("generated.rs");
    let own = workdir.join("real.rs");
    fs::write(&ignored, "ignored checkout\n").unwrap();
    fs::write(&own, "visible source\n").unwrap();
    let publication = ignored_tree_delivery(&state, &[ignored.clone(), own.clone()]);
    assert_eq!(
        publication.len(),
        1,
        "the subdirectory policy must inherit Git discovery from its project"
    );
    assert_eq!(publication[0].path, own.to_string_lossy());
    // Attribution can also receive converted events directly, without the
    // publication filter. Its independent query must use the same boundary.
    state.record_active_turn_file_changes(&[file_change_capture_event(
        &owner,
        ignored.to_str().unwrap(),
        WorkspaceFileChangeKind::Created,
    )]);
    let inner = state.inner.lock().unwrap();
    let record = inner
        .sessions
        .iter()
        .find(|record| record.session.id == owner)
        .unwrap();
    assert_eq!(record.active_turn_file_changes.len(), 1);
    assert!(
        record
            .active_turn_file_changes
            .contains_key(own.to_str().unwrap())
    );
    assert!(
        !record
            .active_turn_file_changes
            .contains_key(ignored.to_str().unwrap())
    );
}

#[test]
fn watcher_expired_ignore_read_keeps_bounded_conservative_delivery() {
    let _scope = TestTempRootDirectoryScope::repository_local();
    let (state, owner, _) = file_change_capture_fixture();
    let root = state.test_temp_root.as_ref().unwrap().path().to_path_buf();
    let paths = (0..200)
        .map(|n| {
            let path = root
                .join("src")
                .join(format!("d{}", n / 20))
                .join(format!("f{}.rs", n % 20));
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, "source\n").unwrap();
            path
        })
        .collect::<Vec<_>>();
    let expired = std::time::Instant::now();
    let events = [file_change_capture_event(
        &owner,
        paths[0].to_str().unwrap(),
        WorkspaceFileChangeKind::Created,
    )];
    assert!(
        query_workspace_ignored_changes(root.to_str().unwrap(), &events, &[], expired)
            .unwrap_err()
            .to_string()
            .contains("deadline exceeded before launch")
    );
    struct ResetDeadline(Option<std::time::Instant>);
    impl Drop for ResetDeadline {
        fn drop(&mut self) {
            WORKSPACE_IGNORE_DEADLINE_TEST_OVERRIDE.with(|value| value.set(self.0));
        }
    }
    let _reset = ResetDeadline(
        WORKSPACE_IGNORE_DEADLINE_TEST_OVERRIDE.with(|value| value.replace(Some(expired))),
    );
    let mut receiver = state.file_events.subscribe();
    let publication = ignored_tree_delivery(&state, &paths);
    assert_eq!(
        publication.len(),
        paths.len(),
        "unknown ignore policy cannot hide real changes"
    );
    let event: Value = serde_json::from_str(&receiver.try_recv().unwrap()).unwrap();
    let changes = event["changes"].as_array().unwrap();
    assert!(changes.len() <= 32);
    assert_eq!(event["summary"]["observedChanges"].as_u64(), Some(200));
    for path in &paths {
        assert!(
            changes.iter().any(|change| {
                let candidate = change["path"].as_str().unwrap();
                path == FsPath::new(candidate)
                    || change["kind"] == "subtree"
                        && (candidate.is_empty() || path.starts_with(candidate))
            }),
            "classification failure must retain covering refreshes"
        );
    }
    let inner = state.inner.lock().unwrap();
    let record = inner
        .sessions
        .iter()
        .find(|record| record.session.id == owner)
        .unwrap();
    assert!(!record.active_turn_file_changes.is_empty());
    assert!(record.active_turn_file_changes.len() <= 32);
}

#[test]
fn file_change_capture_retains_original_evidence_across_owner_changes() {
    for change in [
        "stop",
        "successor",
        "workdir",
        "root-claim",
        "root-store",
        "root-seal",
        "naming",
        "binding",
        "delete-requested",
        "runtime",
        "missing-anchor",
    ] {
        let (state, owner, path) = file_change_capture_fixture();
        let _runtime_receiver = if change == "runtime" {
            let (handle, receiver) = test_codex_runtime_handle("original-runtime");
            state.inner.lock().unwrap().sessions[0].runtime = SessionRuntime::Codex(handle);
            Some(receiver)
        } else {
            None
        };
        let original_preview = state.inner.lock().unwrap().sessions[0]
            .session
            .preview
            .clone();
        let capture = block_file_change_capture(
            &state,
            vec![file_change_capture_event(
                &owner,
                &path,
                WorkspaceFileChangeKind::Deleted,
            )],
        );
        {
            let mut inner = state
                .inner
                .try_lock_now()
                .expect("capture must release state before I/O");
            let record = &mut inner.sessions[0];
            match change {
                "stop" => {
                    record.set_auto_dispatch_blocked(true);
                    record.runtime_stop_generation += 1;
                    finish_active_turn_file_change_tracking(record);
                }
                "successor" => {
                    clear_active_turn_file_change_tracking(record);
                    record.active_turn_generation += 1;
                    record.active_turn_start_message_count = Some(record.session.messages.len());
                    record.file_change_tracking =
                        Some(Arc::new(FileChangeTrackingLifetime::new(Some((
                            "successor-prompt".to_owned(),
                            global_message_index(record, record.session.messages.len()),
                        )))));
                }
                "workdir" => record.session.workdir.push_str("/successor"),
                // All keep the root generation and path unchanged. Neither is
                // enough to identify the captured naming authority.
                "root-claim" => {
                    record.engram.observed_source_root_mut().unwrap().claim_id =
                        "replacement-claim".to_owned()
                }
                "root-store" => {
                    record
                        .engram
                        .observed_source_root_mut()
                        .unwrap()
                        .common_dir_key = "replacement-store".to_owned()
                }
                "root-seal" => {
                    record
                        .engram
                        .observed_source_root_mut()
                        .unwrap()
                        .sealed_revision = Some("sealed".to_owned())
                }
                // The captured naming scope: the trace's store and its work.
                "naming" => {
                    record
                        .engram
                        .unadmitted_active_turn
                        .as_mut()
                        .and_then(|trace| trace.opening_root.as_mut())
                        .unwrap()
                        .store
                        .project_id = "replacement-project".to_owned()
                }
                "binding" => {
                    record
                        .engram
                        .unadmitted_active_turn
                        .as_mut()
                        .and_then(|trace| trace.opening_root.as_mut())
                        .unwrap()
                        .binding
                        .work_id = "replacement-work".to_owned()
                }
                "delete-requested" => record.engram.observation_delete_requested = true,
                "runtime" => {
                    let (handle, _receiver) = test_codex_runtime_handle("replacement-runtime");
                    record.runtime = SessionRuntime::Codex(handle);
                }
                "missing-anchor" => record
                    .session
                    .messages
                    .retain(|message| message.id() != "original-prompt"),
                _ => unreachable!(),
            }
        }
        capture.finish();
        let inner = state.inner.lock().unwrap();
        let record = &inner.sessions[0];
        assert!(
            record.active_turn_file_changes.is_empty(),
            "{change} must not borrow a successor accumulator"
        );
        let notes = record
            .session
            .messages
            .iter()
            .filter_map(|message| match message {
                Message::Markdown {
                    title, markdown, ..
                } if title == "Unresolved file changes" => Some(markdown),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(notes.len(), 1, "{change}");
        let evidence: serde_json::Value = serde_json::from_str(
            notes[0]
                .split("```json\n")
                .nth(1)
                .unwrap()
                .split("\n```")
                .next()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(evidence["turnGeneration"], 1, "{change}");
        assert!(evidence.get("promptId").is_none());
        assert!(evidence.get("trackingIncarnation").is_none());
        assert_eq!(record.session.preview, original_preview, "{change}");
        assert_eq!(evidence["files"][&path], "deleted", "{change}");
        assert!(!notes[0].contains("private-claim"));
        assert!(!notes[0].contains("private-run"));
        assert!(!notes[0].contains("private-root-execution"));
        assert!(!notes[0].contains("successor-prompt"));
        assert!(
            !record
                .session
                .messages
                .iter()
                .any(|message| matches!(message, Message::FileChanges { .. })),
            "{change} must not fabricate a completed summary"
        );
    }
}

#[test]
fn file_change_capture_preserves_deleted_junction_and_case_handling() {
    let (state, owner, _) = file_change_capture_fixture();
    let root = state.test_temp_root.as_ref().unwrap().path().to_path_buf();
    let target = root.join("workspace");
    fs::create_dir(&target).unwrap();
    fs::write(target.join("Existing.rs"), "fixture").unwrap();
    let link = root.join("junction");
    super::engram_child_temp::link_directory(&link, &target);
    let mut cases = vec![
        (target.clone(), target.join("missing.rs"), true),
        (target.clone(), link.join("Existing.rs"), true),
        (link.clone(), target.join("Existing.rs"), true),
        (target.clone(), root.join("outside.rs"), false),
    ];
    #[cfg(windows)]
    cases.push((
        target.clone(),
        PathBuf::from(target.join("Existing.rs").to_string_lossy().to_uppercase()),
        true,
    ));
    // A deleted alias cannot be canonicalized. Keep the existing lexical
    // fallback, even though an ancestor-based resolver could infer the target.
    cases.push((target.clone(), link.join("missing.rs"), false));
    for (workdir, candidate, expected) in cases {
        let workdir = workdir.to_string_lossy().into_owned();
        assert_eq!(path_contains(&workdir, &candidate), expected);
        let path = candidate.to_string_lossy().into_owned();
        {
            let mut inner = state.inner.lock().unwrap();
            inner.sessions[0].session.workdir = workdir;
            inner.sessions[0].active_turn_file_changes.clear();
        }
        state.record_active_turn_file_changes(&[file_change_capture_event(
            &owner,
            &path,
            WorkspaceFileChangeKind::Modified,
        )]);
        assert_eq!(
            state.inner.lock().unwrap().sessions[0]
                .active_turn_file_changes
                .contains_key(&path),
            expected
        );
    }
    #[cfg(windows)]
    fs::remove_dir(link).expect("the junction should be removed");
    #[cfg(unix)]
    fs::remove_file(link).expect("the symbolic link should be removed");
}

#[test]
fn file_change_capture_rollback_cannot_reuse_turn_generation() {
    let (state, owner, path) = file_change_capture_fixture();
    let snapshot = state.inner.lock().unwrap().sessions[0].capture_queue_promotion_snapshot();
    let capture = block_file_change_capture(
        &state,
        vec![file_change_capture_event(
            &owner,
            &path,
            WorkspaceFileChangeKind::Modified,
        )],
    );
    {
        let mut inner = state.inner.try_lock_now().unwrap();
        let record = &mut inner.sessions[0];
        let queued = QueuedPromptRecord {
            engram_ordinary_handoff: false,
            engram_waiting: false,
            promoted_message_index: None,
            promotion_disposition_known: true,
            engram_bind: None,
            engram_evaluate: None,
            engram_interrupted: false,
            source: QueuedPromptSource::User,
            attachments: Vec::new(),
            pending_prompt: PendingPrompt {
                engram_interrupted: false,
                is_engram_retained: false,
                attachments: Vec::new(),
                id: "retry-prompt".to_owned(),
                timestamp: stamp_now(),
                text: "retry".to_owned(),
                expanded_text: None,
                source: None,
            },
        };
        record.restore_queue_promotion(snapshot, queued, "rolled-back-prompt");
        assert_eq!(record.active_turn_generation, 1);
        assert!(record.active_turn_start_message_count.is_some());
        assert!(
            record.file_change_tracking.is_none(),
            "rollback invalidates even an identical generation/count"
        );
        record.file_change_tracking = Some(Arc::new(FileChangeTrackingLifetime::new(Some((
            "original-prompt".to_owned(),
            global_message_index(record, 0),
        )))));
    }
    capture.finish();
    let inner = state.inner.lock().unwrap();
    assert!(inner.sessions[0].active_turn_file_changes.is_empty());
    assert!(
        matches!(inner.sessions[0].session.messages.last(), Some(Message::Markdown { title, .. }) if title == "Unresolved file changes")
    );
}

#[test]
fn file_change_capture_completion_and_expired_grace_keep_original_events_once() {
    for capture_in_grace in [false, true] {
        let (state, owner, path) = file_change_capture_fixture();
        if capture_in_grace {
            finish_active_turn_file_change_tracking(&mut state.inner.lock().unwrap().sessions[0]);
        }
        let mut duplicate =
            file_change_capture_event(&owner, &path, WorkspaceFileChangeKind::Created);
        duplicate.session_id = None;
        let first = block_file_change_capture(
            &state,
            vec![
                file_change_capture_event(&owner, &path, WorkspaceFileChangeKind::Created),
                duplicate,
            ],
        );
        let second_path = path.replace("deleted.rs", "other.rs");
        let second = block_file_change_capture(
            &state,
            vec![
                file_change_capture_event(&owner, &path, WorkspaceFileChangeKind::Deleted),
                file_change_capture_event(&owner, &second_path, WorkspaceFileChangeKind::Modified),
            ],
        );
        {
            let mut inner = state.inner.try_lock_now().unwrap();
            let record = &mut inner.sessions[0];
            if !capture_in_grace {
                finish_active_turn_file_change_tracking(record);
            }
            // Advance the deadline rather than sleep: both captures were
            // already eligible. A new capture must be rejected now.
            record.active_turn_file_change_grace_deadline =
                Some(std::time::Instant::now() - Duration::from_secs(1));
        }
        state.record_active_turn_file_changes(&[file_change_capture_event(
            &owner,
            &path.replace("deleted.rs", "too-late.rs"),
            WorkspaceFileChangeKind::Created,
        )]);
        second.finish();
        first.finish();
        let inner = state.inner.lock().unwrap();
        let record = &inner.sessions[0];
        let summaries = record
            .session
            .messages
            .iter()
            .filter_map(|message| match message {
                Message::FileChanges { files, .. } => Some(files),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(
            summaries.len(),
            1,
            "concurrent pre-expiry captures share one publication"
        );
        assert_eq!(summaries[0].len(), 2);
        assert_eq!(
            summaries[0]
                .iter()
                .find(|entry| entry.path == path)
                .unwrap()
                .kind,
            WorkspaceFileChangeKind::Modified
        );
        assert!(record.active_turn_file_changes.is_empty());
        assert!(!record.session.messages.iter().any(|message| matches!(message, Message::Markdown { title, .. } if title == "Unresolved file changes")));
    }
}

#[test]
fn file_change_capture_tail_trim_preserves_late_summary() {
    for capture_in_grace in [false, true] {
        let (state, owner, path) = file_change_capture_fixture();
        {
            let mut inner = state.inner.lock().unwrap();
            let record = &mut inner.sessions[0];
            for index in 0..SESSION_IN_MEMORY_MESSAGE_LIMIT {
                push_session_markdown_note_on_record(
                    record,
                    format!("turn-output-{index}"),
                    "Turn output",
                    "fixture".to_owned(),
                );
            }
            if capture_in_grace {
                finish_active_turn_file_change_tracking(record);
            }
        }
        let first = block_file_change_capture(
            &state,
            vec![file_change_capture_event(
                &owner,
                &path,
                WorkspaceFileChangeKind::Created,
            )],
        );
        let second_path = path.replace("deleted.rs", "other.rs");
        let second = block_file_change_capture(
            &state,
            vec![file_change_capture_event(
                &owner,
                &second_path,
                WorkspaceFileChangeKind::Modified,
            )],
        );
        {
            let mut inner = state.inner.try_lock_now().unwrap();
            if !capture_in_grace {
                finish_active_turn_file_change_tracking(&mut inner.sessions[0]);
            }
            inner.sessions[0].session.status = SessionStatus::Idle;
            // This fixture has no persist worker: the disconnected channel
            // commits the complete transcript to SQLite synchronously.
            let (_, dispatch) = state
                .commit_locked_with_persist_dispatch(&mut inner)
                .unwrap();
            assert_eq!(dispatch, PersistDispatch::Synchronous);
            let watermark = inner.last_mutation_stamp;
            // Use the persist worker's real trimming path after completion,
            // while both already-eligible captures are still resolving.
            inner.trim_persisted_session_tails(watermark, std::slice::from_ref(&owner));
            let record = &inner.sessions[0];
            assert_eq!(
                record.session.messages.len(),
                SESSION_IN_MEMORY_MESSAGE_LIMIT
            );
            assert!(record.message_start_index > 0);
            assert!(
                !record
                    .session
                    .messages
                    .iter()
                    .any(|message| message.id() == "original-prompt")
            );
        }
        second.finish();
        first.finish();
        let inner = state.inner.lock().unwrap();
        let record = &inner.sessions[0];
        let summaries = record
            .session
            .messages
            .iter()
            .filter_map(|message| match message {
                Message::FileChanges { files, .. } => Some(files),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(
            summaries.len(),
            1,
            "resident tail trim must retain the original turn's late publication"
        );
        assert_eq!(
            summaries[0].len(),
            2,
            "both captures amend the same summary"
        );
        assert!(
            summaries[0]
                .iter()
                .any(|file| file.path == path && file.kind == WorkspaceFileChangeKind::Created)
        );
        assert!(
            summaries[0]
                .iter()
                .any(|file| file.path == second_path
                    && file.kind == WorkspaceFileChangeKind::Modified)
        );
        assert!(!record.session.messages.iter().any(|message| matches!(message, Message::Markdown { title, .. } if title == "Unresolved file changes")));
    }
}

#[test]
fn file_change_capture_deleted_owner_is_never_reassigned() {
    for hidden in [false, true] {
        let (state, owner, path) = file_change_capture_fixture();
        let capture = block_file_change_capture(
            &state,
            vec![file_change_capture_event(
                &owner,
                &path,
                WorkspaceFileChangeKind::Modified,
            )],
        );
        {
            let mut inner = state.inner.try_lock_now().unwrap();
            let workdir = inner.sessions[0].session.workdir.clone();
            if hidden {
                inner.sessions[0].hidden = true;
            } else {
                inner.remove_session_at(0);
            }
            inner.create_session(Agent::Codex, None, workdir, None, None);
            let successor = inner.sessions.last_mut().unwrap();
            successor.active_turn_start_message_count = Some(successor.session.messages.len());
        }
        assert_eq!(
            capture.finish(),
            1,
            "deleted owner has a counted, path-free discard"
        );
        let inner = state.inner.lock().unwrap();
        assert!(
            inner
                .sessions
                .iter()
                .all(|record| record.active_turn_file_changes.is_empty())
        );
        assert!(
            inner
                .sessions
                .iter()
                .all(
                    |record| !record.session.messages.iter().any(|message| match message {
                        Message::FileChanges { .. } => true,
                        Message::Markdown { title, .. } => title == "Unresolved file changes",
                        _ => false,
                    })
                )
        );
    }
}

#[test]
fn file_change_capture_missing_late_summary_is_retained_as_unresolved() {
    let (state, owner, path) = file_change_capture_fixture();
    finish_active_turn_file_change_tracking(&mut state.inner.lock().unwrap().sessions[0]);
    let capture = block_file_change_capture(
        &state,
        vec![file_change_capture_event(
            &owner,
            &path,
            WorkspaceFileChangeKind::Deleted,
        )],
    );
    let earlier_path = path.replace("deleted.rs", "earlier.rs");
    state.record_active_turn_file_changes(&[file_change_capture_event(
        &owner,
        &earlier_path,
        WorkspaceFileChangeKind::Created,
    )]);
    {
        let mut inner = state.inner.lock().unwrap();
        inner.sessions[0]
            .session
            .messages
            .retain(|message| !matches!(message, Message::FileChanges { .. }));
    }
    capture.finish();
    let inner = state.inner.lock().unwrap();
    assert!(inner.sessions[0].active_turn_file_changes.is_empty());
    assert!(
        matches!(inner.sessions[0].session.messages.last(), Some(Message::Markdown { title, markdown, .. }) if title == "Unresolved file changes" && markdown.contains("deleted.rs"))
    );
    assert!(
        !inner.sessions[0]
            .session
            .messages
            .iter()
            .any(|message| matches!(message, Message::FileChanges { .. }))
    );
}

#[test]
fn file_change_canonicalization_does_not_hold_global_state() {
    let state = Arc::new(test_app_state());
    let root = state.test_temp_root.as_ref().unwrap().path().to_path_buf();
    let owner = {
        let mut inner = state.inner.lock().unwrap();
        let owner = inner.create_session(
            Agent::Codex,
            None,
            root.to_string_lossy().into_owned(),
            None,
            None,
        );
        let record = inner.sessions.last_mut().unwrap();
        record.active_turn_start_message_count = Some(record.session.messages.len());
        owner.session.id
    };
    let path = root.join("changed.rs").to_string_lossy().into_owned();
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let watcher_state = Arc::clone(&state);
    let watcher_owner = owner.clone();
    let watcher_path = path.clone();
    let watcher = std::thread::spawn(move || {
        let first = std::cell::Cell::new(true);
        PATH_NORMALIZATION_TEST_HOOK.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move |_| {
                if first.replace(false) {
                    entered_tx.send(()).unwrap();
                    phase_sync::receive(&release_rx, "the test released canonicalization");
                }
            }));
        });
        watcher_state.record_active_turn_file_changes(&[WorkspaceFileChangeEvent {
            path: watcher_path,
            kind: WorkspaceFileChangeKind::Modified,
            root_path: None,
            session_id: Some(watcher_owner),
            mtime_ms: None,
            size_bytes: None,
        }]);
        PATH_NORMALIZATION_TEST_HOOK.with(|hook| *hook.borrow_mut() = None);
    });

    phase_sync::receive(&entered_rx, "canonicalization is in progress");
    // The barrier proves canonicalization is in progress. This non-waiting read
    // distinguishes lock ownership without a latency threshold or sleeps.
    let readable_session = state
        .inner
        .try_lock_now()
        .map(|inner| inner.sessions.last().unwrap().session.id.clone());
    // Release and join before asserting, so the expected RED leaves no worker.
    release_tx.send(()).unwrap();
    watcher.join().unwrap();
    assert_eq!(
        readable_session.as_deref(),
        Some(owner.as_str()),
        "ordinary state reads must proceed during watcher canonicalization"
    );
    let inner = state.inner.lock().unwrap();
    assert_eq!(
        inner
            .sessions
            .last()
            .unwrap()
            .active_turn_file_changes
            .get(&path),
        Some(&WorkspaceFileChangeKind::Modified)
    );
}

#[test]
fn watcher_noise_does_not_defer_idle_session_snapshots() {
    let state = test_app_state();
    let root = state.test_temp_root.as_ref().unwrap().path().to_path_buf();
    let (plan, watermark) = {
        let mut inner = state.inner.lock().unwrap();
        for _ in 0..1378 {
            inner.create_session(
                Agent::Codex,
                None,
                root.to_string_lossy().into_owned(),
                None,
                None,
            );
        }
        inner.sessions[0].active_turn_file_change_grace_deadline =
            Some(std::time::Instant::now() - Duration::from_secs(1));
        let plan = inner.collect_persist_delta_plan(0);
        let watermark = plan.watermark;
        (plan, watermark)
    };

    state.record_active_turn_file_changes(&[WorkspaceFileChangeEvent {
        path: root.join("changed.rs").to_string_lossy().into_owned(),
        kind: WorkspaceFileChangeKind::Modified,
        root_path: None,
        session_id: None,
        mtime_ms: None,
        size_bytes: None,
    }]);

    let mut inner = state.inner.lock().unwrap();
    let delta = inner.materialize_persist_delta(plan);
    assert_eq!(
        delta.changed_sessions.len(),
        1378,
        "every selected idle session must still materialize after a file event"
    );
    assert!(delta.deferred_session_ids.is_empty());
    assert_eq!(inner.last_mutation_stamp, watermark);
    assert!(
        inner.sessions[0]
            .active_turn_file_change_grace_deadline
            .is_none()
    );
    assert!(
        inner
            .collect_persist_delta(watermark)
            .changed_sessions
            .is_empty()
    );
}

#[test]
fn watcher_active_file_tracking_preserves_persisted_session_snapshots() {
    let state = test_app_state();
    let root = state.test_temp_root.as_ref().unwrap().path().to_path_buf();
    let (owner, before, watermark) = {
        let mut inner = state.inner.lock().unwrap();
        for _ in 0..2 {
            inner.create_session(
                Agent::Codex,
                None,
                root.to_string_lossy().into_owned(),
                None,
                None,
            );
        }
        for record in &mut inner.sessions {
            record.active_turn_start_message_count = Some(record.session.messages.len());
        }
        (
            inner.sessions[0].session.id.clone(),
            inner
                .sessions
                .iter()
                .map(|record| {
                    serde_json::to_value(PersistedSessionRecord::from_record(record)).unwrap()
                })
                .collect::<Vec<_>>(),
            inner.last_mutation_stamp,
        )
    };
    let path = root.join("changed.rs").to_string_lossy().into_owned();
    let event = WorkspaceFileChangeEvent {
        path: path.clone(),
        kind: WorkspaceFileChangeKind::Created,
        root_path: None,
        session_id: Some(owner),
        mtime_ms: None,
        size_bytes: None,
    };
    state.record_active_turn_file_changes(&[event.clone()]);
    state.record_active_turn_file_changes(&[event]);

    let mut inner = state.inner.lock().unwrap();
    assert_eq!(
        inner.sessions[0].active_turn_file_changes.get(&path),
        Some(&WorkspaceFileChangeKind::Created)
    );
    assert!(inner.sessions[1].active_turn_file_changes.is_empty());
    let after = inner
        .sessions
        .iter()
        .map(|record| serde_json::to_value(PersistedSessionRecord::from_record(record)).unwrap())
        .collect::<Vec<_>>();
    assert_eq!(
        after, before,
        "collecting runtime file hints leaves persisted content intact"
    );
    assert!(
        inner
            .collect_persist_delta(watermark)
            .changed_sessions
            .is_empty(),
        "runtime-only tracking must not enqueue transcript rewrites"
    );
}

#[test]
fn watcher_late_summary_persists_only_the_owning_session() {
    let mut state = test_app_state();
    let root = state.test_temp_root.as_ref().unwrap().path().to_path_buf();
    let (sender, _receiver) = mpsc::channel();
    state.persist_tx = sender;
    let (owner, watermark) = {
        let mut inner = state.inner.lock().unwrap();
        for _ in 0..3 {
            inner.create_session(
                Agent::Codex,
                None,
                root.to_string_lossy().into_owned(),
                None,
                None,
            );
        }
        inner.sessions[0].active_turn_file_change_grace_deadline =
            Some(std::time::Instant::now() + Duration::from_secs(3600));
        (
            inner.sessions[0].session.id.clone(),
            inner.last_mutation_stamp,
        )
    };
    let path = root.join("changed.rs").to_string_lossy().into_owned();
    state.record_active_turn_file_changes(&[WorkspaceFileChangeEvent {
        path: path.clone(),
        kind: WorkspaceFileChangeKind::Created,
        root_path: None,
        session_id: Some(owner.clone()),
        mtime_ms: None,
        size_bytes: None,
    }]);

    let delta = state.inner.lock().unwrap().collect_persist_delta(watermark);
    assert_eq!(
        delta.changed_sessions.len(),
        1,
        "the actual transcript summary must persist without rewriting idle sessions"
    );
    assert_eq!(delta.changed_sessions[0].session.id, owner);
    assert!(matches!(delta.changed_sessions[0].session.messages.last(),
        Some(Message::FileChanges { files, .. }) if files.len() == 1 && files[0].path == path));
}

#[test]
fn file_change_diagnostic_threshold_includes_preparation_wait_and_held_work() {
    let (sender, receiver) = mpsc::channel();
    let mutex = StateMutex::new_with_diagnostic_reporter(
        (),
        STATE_MUTEX_WARN_AFTER,
        Arc::new(move |diagnostic| sender.send(diagnostic).unwrap()),
    );
    for milliseconds in [249, 250, 251] {
        for stage in 0..3 {
            let mut diagnostic = FileChangeTrackingDiagnostic::default();
            let elapsed = Duration::from_millis(milliseconds);
            match stage {
                0 => diagnostic.preparation = elapsed,
                1 => diagnostic.waited = elapsed,
                _ => diagnostic.finish_held_work(elapsed),
            }
            mutex.report_file_change_tracking(diagnostic);
            assert_eq!(receiver.try_recv().is_ok(), milliseconds >= 250);
        }
    }
    mutex.report_file_change_tracking(FileChangeTrackingDiagnostic {
        preparation: Duration::from_millis(100),
        waited: Duration::from_millis(100),
        held_work: Duration::from_millis(50),
        ..Default::default()
    });
    assert!(matches!(
        receiver.try_recv().unwrap(),
        StateMutexDiagnostic::FileChangeTracking(_)
    ));
}

#[test]
fn file_change_diagnostic_remainder_does_not_double_count_path_checks() {
    let mut diagnostic = FileChangeTrackingDiagnostic {
        scan_inclusive: Duration::from_millis(100),
        path_checks_subset: Duration::from_millis(10),
        late_summaries: Duration::from_millis(20),
        commit: Duration::from_millis(30),
        ..Default::default()
    };
    diagnostic.finish_held_work(Duration::from_millis(1_000));
    assert_eq!(diagnostic.remainder, Duration::from_millis(850));
    // The data must expose time outside the suspect even when path work is tiny.
    assert_eq!(diagnostic.path_checks_subset, Duration::from_millis(10));
    diagnostic.finish_held_work(Duration::from_millis(1));
    assert_eq!(diagnostic.remainder, Duration::ZERO);
}

#[test]
fn file_change_diagnostic_log_labels_all_timings_and_counters() {
    let mut diagnostic = FileChangeTrackingDiagnostic {
        preparation: Duration::from_millis(1),
        waited: Duration::from_millis(2),
        scan_inclusive: Duration::from_millis(100),
        path_checks_subset: Duration::from_millis(10),
        path_check_max: Duration::from_millis(6),
        late_summaries: Duration::from_millis(20),
        commit: Duration::from_millis(30),
        input_changes: 4,
        visited_sessions: 5,
        eligible_sessions: 2,
        path_checks: 3,
        path_matches: 1,
        late_summary_count: 1,
        commit_attempted: true,
        commit_failed: false,
        ..Default::default()
    };
    diagnostic.finish_held_work(Duration::from_millis(1_000));
    assert_eq!(
        diagnostic.to_string(),
        concat!(
            "preparation_ms=1.000 waited_ms=2.000 held_work_ms=1000.000 ",
            "scan_inclusive_ms=100.000 path_checks_subset_ms=10.000 path_check_max_ms=6.000 ",
            "late_summaries_ms=20.000 commit_ms=30.000 remainder_ms=850.000 ",
            "input_changes=4 visited_sessions=5 eligible_sessions=2 path_checks=3 ",
            "path_matches=1 late_summary_count=1 commit_attempted=true commit_failed=false"
        )
    );
}

#[test]
fn file_change_diagnostic_queue_drops_full_and_disconnected_reports() {
    let (sender, receiver) = mpsc::sync_channel(STATE_MUTEX_DIAGNOSTIC_QUEUE_CAPACITY);
    let diagnostic =
        || StateMutexDiagnostic::FileChangeTracking(FileChangeTrackingDiagnostic::default());
    for _ in 0..STATE_MUTEX_DIAGNOSTIC_QUEUE_CAPACITY {
        assert!(try_queue_state_mutex_diagnostic(&sender, diagnostic()));
    }
    assert!(!try_queue_state_mutex_diagnostic(&sender, diagnostic()));
    drop(receiver);
    assert!(!try_queue_state_mutex_diagnostic(&sender, diagnostic()));
}

#[test]
fn file_change_diagnostics_report_active_scan_after_unlock_without_commit() {
    assert_file_change_diagnostics_after_unlock(false, false);
}

#[test]
fn file_change_diagnostics_report_grace_summary_and_commit_after_unlock() {
    assert_file_change_diagnostics_after_unlock(true, false);
}

#[test]
fn file_change_diagnostics_report_failed_commit_after_unlock() {
    assert_file_change_diagnostics_after_unlock(true, true);
}

fn assert_file_change_diagnostics_after_unlock(grace: bool, fail_commit: bool) {
    let mut state = test_app_state();
    let state_slot = Arc::new(Mutex::new(None::<std::sync::Weak<StateMutex<StateInner>>>));
    let reporter_slot = Arc::clone(&state_slot);
    let (sender, receiver) = mpsc::channel();
    state.inner = Arc::new(StateMutex::new_with_diagnostic_reporter(
        StateInner::new(),
        Duration::ZERO,
        Arc::new(move |diagnostic| {
            if let StateMutexDiagnostic::FileChangeTracking(diagnostic) = diagnostic {
                let mutex = reporter_slot
                    .lock()
                    .unwrap()
                    .as_ref()
                    .unwrap()
                    .upgrade()
                    .unwrap();
                assert!(mutex.is_not_held_by_current_thread_for_test());
                sender.send(diagnostic).unwrap();
            }
        }),
    ));
    *state_slot.lock().unwrap() = Some(Arc::downgrade(&state.inner));
    // Own every artifact through the AppState fixture's RAII root, including
    // the deliberately invalid persistence destination in the failure case.
    let fixture_root = state.test_temp_root.as_ref().unwrap().path().to_path_buf();
    let root = fixture_root.join("workspace");
    fs::create_dir(&root).unwrap();
    let (persist_sender, persist_receiver) = mpsc::channel();
    state.persist_tx = persist_sender;
    let _persist_receiver = if fail_commit {
        drop(persist_receiver);
        let blocker = fixture_root.join("not-a-directory");
        fs::write(&blocker, "block directory creation").unwrap();
        state.persistence_path = Arc::new(blocker.join("state.sqlite"));
        None
    } else {
        Some(persist_receiver)
    };
    let session_id = {
        let mut inner = state.inner.lock().unwrap();
        let mut first_id = String::new();
        for index in 0..4 {
            let created = inner.create_session(
                Agent::Codex,
                None,
                root.to_string_lossy().into_owned(),
                None,
                None,
            );
            if index == 0 {
                first_id = created.session.id.clone();
            }
            let record = inner.session_mut(&created.session.id).unwrap();
            if index == 0 && grace {
                record.active_turn_file_change_grace_deadline =
                    Some(std::time::Instant::now() + Duration::from_secs(3_600));
            } else if index != 2 {
                record.active_turn_start_message_count = Some(record.session.messages.len());
            }
            record.hidden = index == 3;
        }
        first_id
    };
    state.record_active_turn_file_changes(&[]);
    assert!(receiver.try_recv().is_err(), "empty input remains a no-op");
    let path = root.join("changed.rs").to_string_lossy().into_owned();
    let event = |path: String, session_id| WorkspaceFileChangeEvent {
        path,
        session_id,
        kind: WorkspaceFileChangeKind::Modified,
        root_path: None,
        mtime_ms: None,
        size_bytes: None,
    };
    state.record_active_turn_file_changes(&[
        event(path.clone(), Some(session_id.clone())),
        event(path.clone(), None),
        event(
            fixture_root
                .join("outside.rs")
                .to_string_lossy()
                .into_owned(),
            None,
        ),
        event("  ".to_owned(), None),
    ]);
    let diagnostic = receiver
        .try_recv()
        .expect("one report even without a commit");
    assert!(receiver.try_recv().is_err());
    assert_eq!(diagnostic.input_changes, 4);
    assert_eq!(diagnostic.visited_sessions, 4);
    assert_eq!(diagnostic.eligible_sessions, 2);
    assert_eq!(diagnostic.path_checks, 3);
    assert_eq!(diagnostic.path_matches, 1);
    assert_eq!(diagnostic.late_summary_count, usize::from(grace));
    assert_eq!(diagnostic.commit_attempted, grace);
    assert_eq!(diagnostic.commit_failed, fail_commit);
    assert!(diagnostic.path_check_max <= diagnostic.path_checks_subset);
    assert!(diagnostic.path_checks_subset <= diagnostic.scan_inclusive);
    assert_eq!(
        diagnostic.held_work,
        diagnostic.scan_inclusive
            + diagnostic.late_summaries
            + diagnostic.commit
            + diagnostic.remainder,
    );
    if !grace {
        assert_eq!(diagnostic.late_summaries, Duration::ZERO);
        assert_eq!(diagnostic.commit, Duration::ZERO);
    }
    let inner = state.inner.lock().unwrap();
    let index = inner.find_session_index(&session_id).unwrap();
    let record = &inner.sessions[index];
    if grace {
        assert!(record.active_turn_file_changes.is_empty());
        assert!(record.active_turn_file_change_grace_deadline.is_none());
        assert!(match record.session.messages.last() {
            Some(Message::FileChanges { files, .. }) => {
                files.len() == 1 && files[0].path == path
            }
            _ => false,
        });
    } else {
        assert_eq!(record.active_turn_file_changes.len(), 1);
        assert!(record.active_turn_file_changes.contains_key(&path));
    }
    assert!(inner.sessions[1].active_turn_file_changes.is_empty());
}

// pins: watcher events are aggregated into `active_turn_file_changes` for the
// currently active turn, but only for paths inside the session's workdir.
// a path outside the workdir must be dropped. once
// `push_active_turn_file_changes_on_record` is called, the map is drained
// and a `Message::FileChanges` entry with a singular
// "1 file changed during turn"
// title is appended.
// guards against: regressions where watcher noise from unrelated dirs
// leaks into the session transcript, or where the summary message title
// drifts from the expected pluralization.
#[test]
fn active_turn_file_changes_are_summarized_on_record() {
    let state = test_app_state();
    let root = test_temp_dir().join(format!(
        "termal-active-turn-file-changes-{}",
        Uuid::new_v4()
    ));
    let changed_file = root.join("src").join("main.rs");
    let ignored_file = test_temp_dir().join(format!(
        "termal-active-turn-file-changes-outside-{}.rs",
        Uuid::new_v4()
    ));

    fs::create_dir_all(changed_file.parent().unwrap()).unwrap();
    fs::write(&changed_file, "fn main() {}\n").unwrap();
    fs::write(&ignored_file, "pub fn outside() {}\n").unwrap();

    let session_id = {
        let mut inner = state.inner.lock().expect("state mutex poisoned");
        let record = inner.create_session(
            Agent::Codex,
            Some("Files".to_owned()),
            root.to_string_lossy().into_owned(),
            None,
            None,
        );
        let session_id = record.session.id.clone();
        let index = inner.find_session_index(&session_id).unwrap();
        inner.sessions[index].active_turn_start_message_count =
            Some(inner.sessions[index].session.messages.len());
        session_id
    };

    state.record_active_turn_file_changes(&[
        WorkspaceFileChangeEvent {
            path: changed_file.to_string_lossy().into_owned(),
            kind: WorkspaceFileChangeKind::Modified,
            root_path: None,
            session_id: None,
            mtime_ms: None,
            size_bytes: None,
        },
        WorkspaceFileChangeEvent {
            path: ignored_file.to_string_lossy().into_owned(),
            kind: WorkspaceFileChangeKind::Modified,
            root_path: None,
            session_id: None,
            mtime_ms: None,
            size_bytes: None,
        },
    ]);

    let mut inner = state.inner.lock().expect("state mutex poisoned");
    let index = inner.find_session_index(&session_id).unwrap();
    assert_eq!(
        inner.sessions[index].active_turn_file_changes.len(),
        1,
        "only files under the session workdir should be tracked",
    );

    let message_id = inner.next_message_id();
    assert!(push_active_turn_file_changes_on_record(
        &mut inner.sessions[index],
        message_id,
    ));
    assert!(inner.sessions[index].active_turn_file_changes.is_empty());
    match inner.sessions[index].session.messages.last() {
        Some(Message::FileChanges { title, files, .. }) => {
            assert_eq!(title, "1 file changed during turn");
            assert_eq!(files.len(), 1);
            assert_eq!(files[0].path, changed_file.to_string_lossy());
            assert_eq!(files[0].kind, WorkspaceFileChangeKind::Modified);
        }
        other => panic!("expected file changes message, got {other:?}"),
    }

    drop(inner);
    fs::remove_dir_all(root).unwrap();
    fs::remove_file(ignored_file).unwrap();
}

#[test]
fn workspace_watcher_observes_repositories_below_ignored_directory_names() {
    let _placement = TestTempRootDirectoryScope::repository_local();
    for ancestor in ["target", "dist", "node_modules"] {
        let state = test_app_state();
        let root = state
            .test_temp_root
            .as_ref()
            .unwrap()
            .path()
            .join(ancestor)
            .join("project");
        fs::create_dir_all(root.join("src")).unwrap();
        init_git_document_test_repo(&root);
        let root = normalize_user_facing_path(&fs::canonicalize(root).unwrap());
        let session_id = {
            let mut inner = state.inner.lock().unwrap();
            let session = inner.create_session(
                Agent::Codex,
                None,
                root.to_string_lossy().into_owned(),
                None,
                None,
            );
            let record = inner.sessions.last_mut().unwrap();
            record.active_turn_generation = 1;
            record.active_turn_start_message_count = Some(record.session.messages.len());
            session.session.id
        };
        let path = root.join("src").join("main.rs");
        fs::write(&path, "source fixture\n").unwrap();
        let event = NotifyEvent::new(NotifyEventKind::Create(notify::event::CreateKind::File))
            .add_path(path.clone());
        let scopes = collect_workspace_file_watch_scopes(&state);
        assert_eq!(
            workspace_file_changes_from_notify_event(&event, &scopes).len(),
            1,
            "a {ancestor} ancestor is outside the watched repository"
        );
        let mut pending = WorkspacePendingChanges::default();
        pending.ingest(Ok(event), std::time::Instant::now());
        let batch = pending.take();
        assert_eq!(
            batch.len(),
            1,
            "retain the source notification under {ancestor}"
        );
        assert_eq!(batch[0].0, path);
        let publication = state.process_workspace_dirty_batch(batch);
        assert_eq!(publication.len(), 1, "publish the source under {ancestor}");
        assert_eq!(publication[0].path, path.to_string_lossy());

        for child in ["target", "dist", "node_modules", ".git"] {
            let ignored = root.join(child).join("generated.txt");
            fs::create_dir_all(ignored.parent().unwrap()).unwrap();
            fs::write(&ignored, "build or metadata fixture\n").unwrap();
            let event = NotifyEvent::new(NotifyEventKind::Create(notify::event::CreateKind::File))
                .add_path(ignored);
            assert!(workspace_file_changes_from_notify_event(&event, &scopes).is_empty());
            let publication = state.process_workspace_watch_event(&event, &scopes);
            assert!(
                publication.is_empty(),
                "ignore {child} below the watched root"
            );
        }
        let inner = state.inner.lock().unwrap();
        let record = inner
            .sessions
            .iter()
            .find(|r| r.session.id == session_id)
            .unwrap();
        assert_eq!(record.active_turn_file_changes.len(), 1);
        assert!(
            record
                .active_turn_file_changes
                .contains_key(path.to_str().unwrap())
        );
    }
}

#[test]
fn workspace_watcher_keeps_queued_removal_of_a_selected_nested_root() {
    let _placement = TestTempRootDirectoryScope::repository_local();
    for rename in [false, true] {
        let state = test_app_state();
        let outer = normalize_user_facing_path(
            &fs::canonicalize(state.test_temp_root.as_ref().unwrap().path()).unwrap(),
        );
        let nested = outer.join("target").join("project");
        fs::create_dir_all(&nested).unwrap();
        init_git_document_test_repo(&outer);
        init_git_document_test_repo(&nested);
        {
            let mut inner = state.inner.lock().unwrap();
            for root in [&outer, &nested] {
                inner.create_session(
                    Agent::Codex,
                    None,
                    root.to_string_lossy().into_owned(),
                    None,
                    None,
                );
            }
        }
        let scopes = collect_workspace_file_watch_scopes(&state);
        assert!(scopes.iter().any(|scope| scope.root_path == nested));
        let kind = if rename {
            NotifyEventKind::Modify(notify::event::ModifyKind::Name(
                notify::event::RenameMode::From,
            ))
        } else {
            NotifyEventKind::Remove(notify::event::RemoveKind::Folder)
        };
        let mut pending = WorkspacePendingChanges::default();
        pending.watch_roots = scopes.iter().map(|scope| scope.root_path.clone()).collect();
        pending.ingest(
            Ok(NotifyEvent::new(kind).add_path(nested.clone())),
            std::time::Instant::now(),
        );
        // A later child fact is coalesced into the covering removal. It must
        // not erase the selected-root coverage retained by the earlier fact.
        pending.ingest(
            Ok(
                NotifyEvent::new(NotifyEventKind::Modify(notify::event::ModifyKind::Data(
                    notify::event::DataChange::Any,
                )))
                .add_path(nested.join("source.rs")),
            ),
            std::time::Instant::now(),
        );
        let batch = pending.take();
        assert_eq!(batch.len(), 1, "ingress retains the selected root");
        assert_eq!(batch[0].1.kind, WorkspaceFileChangeKind::Subtree);
        if rename {
            fs::rename(&nested, outer.join("moved-project")).unwrap();
        } else {
            fs::remove_dir_all(&nested).unwrap();
        }
        assert!(
            !nested.exists(),
            "the selected root disappears before drain"
        );
        let publication = state.process_workspace_dirty_batch(batch);
        assert!(
            publication.iter().any(|change| {
                change.path == nested.to_string_lossy()
                    && change.kind == WorkspaceFileChangeKind::Subtree
            }),
            "queued selected-root removal must survive drain (rename={rename})"
        );
    }
}

#[test]
fn workspace_watcher_drain_rechecks_paths_ingested_without_known_roots() {
    let _placement = TestTempRootDirectoryScope::repository_local();
    let state = test_app_state();
    let root = normalize_user_facing_path(
        &fs::canonicalize(state.test_temp_root.as_ref().unwrap().path()).unwrap(),
    );
    init_git_document_test_repo(&root);
    {
        let mut inner = state.inner.lock().unwrap();
        inner.create_session(
            Agent::Codex,
            None,
            root.to_string_lossy().into_owned(),
            None,
            None,
        );
        let record = inner.sessions.last_mut().unwrap();
        record.active_turn_generation = 1;
        record.active_turn_start_message_count = Some(record.session.messages.len());
    }
    let mut pending = WorkspacePendingChanges::default();
    for child in ["target", "node_modules", ".git"] {
        let path = root.join(child).join("generated.txt");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "ignored fixture\n").unwrap();
        pending.ingest(
            Ok(
                NotifyEvent::new(NotifyEventKind::Create(notify::event::CreateKind::File))
                    .add_path(path),
            ),
            std::time::Instant::now(),
        );
    }
    let batch = pending.take();
    assert_eq!(batch.len(), 3, "unknown ingress scopes retain every event");
    assert!(state.process_workspace_dirty_batch(batch).is_empty());
    assert!(
        state.inner.lock().unwrap().sessions[0]
            .active_turn_file_changes
            .is_empty()
    );

    let path = root.join("source.rs");
    fs::write(&path, "source fixture\n").unwrap();
    pending.ingest(
        Ok(
            NotifyEvent::new(NotifyEventKind::Create(notify::event::CreateKind::File))
                .add_path(path.clone()),
        ),
        std::time::Instant::now(),
    );
    let publication = state.process_workspace_dirty_batch(pending.take());
    assert_eq!(publication.len(), 1);
    assert_eq!(publication[0].path, path.to_string_lossy());
    assert_eq!(
        state.inner.lock().unwrap().sessions[0]
            .active_turn_file_changes
            .len(),
        1
    );
}

#[test]
fn workspace_watcher_ignores_internal_beads_and_collaboration_metadata() {
    let root = FsPath::new("/tmp/termal-workspace");
    for path in [
        root.join(".beads").join("embeddeddolt").join("journal.idx"),
        root.join(".collab").join("fable-outbox").join("verdict.md"),
        root.join(".BEADS").join("last-touched"),
    ] {
        assert!(
            is_ignored_workspace_file_event_path(&path, root),
            "internal coordination metadata should not be attributed to an agent turn: {}",
            path.display()
        );
    }
    assert!(
        !is_ignored_workspace_file_event_path(&root.join("src").join("main.rs"), root),
        "ordinary project source must remain visible to turn file tracking"
    );
}

// pins: when two sessions share the same workdir and a single watcher
// event is emitted twice — once without a `session_id` hint and once with
// a hint naming the first session — the hint wins and only the first
// session records the change. the second session's
// `active_turn_file_changes` map must stay empty.
// guards against: regressions in the de-duplication path in
// `record_active_turn_file_changes` where a missing `session_id` would
// broadcast the change to every session whose workdir contains the path,
// attributing one agent's writes to unrelated sessions.
#[test]
fn active_turn_file_changes_prefer_session_scoped_watcher_hints() {
    let state = test_app_state();
    let root = test_temp_dir().join(format!("termal-active-turn-file-scope-{}", Uuid::new_v4()));
    let changed_file = root.join("src").join("main.rs");
    fs::create_dir_all(changed_file.parent().unwrap()).unwrap();
    fs::write(&changed_file, "fn main() {}\n").unwrap();

    let (first_session_id, second_session_id) = {
        let mut inner = state.inner.lock().expect("state mutex poisoned");
        let first = inner.create_session(
            Agent::Codex,
            Some("First".to_owned()),
            root.to_string_lossy().into_owned(),
            None,
            None,
        );
        let first_session_id = first.session.id.clone();
        let second = inner.create_session(
            Agent::Codex,
            Some("Second".to_owned()),
            root.to_string_lossy().into_owned(),
            None,
            None,
        );
        let second_session_id = second.session.id.clone();
        for session_id in [&first_session_id, &second_session_id] {
            let index = inner.find_session_index(session_id).unwrap();
            inner.sessions[index].active_turn_start_message_count =
                Some(inner.sessions[index].session.messages.len());
        }
        (first_session_id, second_session_id)
    };

    state.record_active_turn_file_changes(&[
        WorkspaceFileChangeEvent {
            path: changed_file.to_string_lossy().into_owned(),
            kind: WorkspaceFileChangeKind::Modified,
            root_path: Some(root.to_string_lossy().into_owned()),
            session_id: None,
            mtime_ms: None,
            size_bytes: None,
        },
        WorkspaceFileChangeEvent {
            path: changed_file.to_string_lossy().into_owned(),
            kind: WorkspaceFileChangeKind::Modified,
            root_path: Some(root.to_string_lossy().into_owned()),
            session_id: Some(first_session_id.clone()),
            mtime_ms: None,
            size_bytes: None,
        },
    ]);

    let inner = state.inner.lock().expect("state mutex poisoned");
    let first = inner
        .sessions
        .iter()
        .find(|record| record.session.id == first_session_id)
        .expect("first session should exist");
    let second = inner
        .sessions
        .iter()
        .find(|record| record.session.id == second_session_id)
        .expect("second session should exist");
    assert_eq!(first.active_turn_file_changes.len(), 1);
    assert!(second.active_turn_file_changes.is_empty());
    drop(inner);
    fs::remove_dir_all(root).unwrap();
}

// pins: a watcher event that arrives after the turn has finished but
// before `active_turn_file_change_grace_deadline` elapses still produces a
// `Message::FileChanges` summary entry on the session transcript, even
// though `active_turn_start_message_count` is already `None`. the setup
// calls `finish_active_turn_file_change_tracking` to close the turn and
// open the grace window the way production does, then records the late
// event.
// guards against: regressions where debounced watcher events that land
// shortly after the agent reports completion are silently dropped,
// leaving the user without a record of files the agent just wrote.
#[test]
fn late_turn_file_changes_are_summarized_during_grace_window() {
    let state = test_app_state();
    let root = test_temp_dir().join(format!("termal-late-file-change-{}", Uuid::new_v4()));
    fs::create_dir_all(&root).unwrap();
    let changed_file = root.join("generated.rs");
    fs::write(&changed_file, "fn generated() {}\n").unwrap();

    let session_id = {
        let mut inner = state.inner.lock().expect("state mutex poisoned");
        let record = inner.create_session(
            Agent::Codex,
            Some("Files".to_owned()),
            root.to_string_lossy().into_owned(),
            None,
            None,
        );
        let session_id = record.session.id.clone();
        let index = inner.find_session_index(&session_id).unwrap();
        inner.sessions[index].active_turn_start_message_count =
            Some(inner.sessions[index].session.messages.len());
        finish_active_turn_file_change_tracking(&mut inner.sessions[index]);
        session_id
    };

    state.record_active_turn_file_changes(&[WorkspaceFileChangeEvent {
        path: changed_file.to_string_lossy().into_owned(),
        kind: WorkspaceFileChangeKind::Created,
        root_path: Some(root.to_string_lossy().into_owned()),
        session_id: Some(session_id.clone()),
        mtime_ms: None,
        size_bytes: None,
    }]);

    let snapshot = state.full_snapshot();
    let session = snapshot
        .sessions
        .iter()
        .find(|session| session.id == session_id)
        .expect("session should exist");
    let files = session
        .messages
        .iter()
        .find_map(|message| match message {
            Message::FileChanges { files, .. } => Some(files),
            _ => None,
        })
        .expect("late watcher event should create a file-change summary");
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].kind, WorkspaceFileChangeKind::Created);
    assert_eq!(files[0].path, changed_file.to_string_lossy());
    fs::remove_dir_all(root).unwrap();
}

// pins: once `active_turn_file_change_grace_deadline` is in the past,
// `record_active_turn_file_changes` must treat the session as fully idle:
// drop the incoming event, clear the deadline, and emit no
// `Message::FileChanges` entry. the deadline is forced into the past by
// assigning `Instant::now() - 1ms` directly (since `Instant` has no public
// constructor for arbitrary points in time, hand-rolling a past instant
// this way is the only reliable way to exercise the expiry branch
// synchronously without sleeping ~750 ms in the test).
// guards against: regressions where the expiry check is inverted, off by
// an equality, or not applied at all — any of which would let stale
// watcher events post an orphan summary long after the turn ended.
#[test]
fn expired_late_turn_file_change_grace_window_does_not_emit_summary() {
    let state = test_app_state();
    let root = test_temp_dir().join(format!(
        "termal-expired-late-file-change-{}",
        Uuid::new_v4()
    ));
    fs::create_dir_all(&root).unwrap();
    let changed_file = root.join("generated.rs");
    fs::write(&changed_file, "fn generated() {}\n").unwrap();

    let session_id = {
        let mut inner = state.inner.lock().expect("state mutex poisoned");
        let record = inner.create_session(
            Agent::Codex,
            Some("Expired Files".to_owned()),
            root.to_string_lossy().into_owned(),
            None,
            None,
        );
        let session_id = record.session.id.clone();
        let index = inner.find_session_index(&session_id).unwrap();
        inner.sessions[index].active_turn_file_change_grace_deadline =
            Some(std::time::Instant::now() - Duration::from_millis(1));
        session_id
    };

    state.record_active_turn_file_changes(&[WorkspaceFileChangeEvent {
        path: changed_file.to_string_lossy().into_owned(),
        kind: WorkspaceFileChangeKind::Created,
        root_path: Some(root.to_string_lossy().into_owned()),
        session_id: Some(session_id.clone()),
        mtime_ms: None,
        size_bytes: None,
    }]);

    let inner = state.inner.lock().expect("state mutex poisoned");
    let record = inner
        .sessions
        .iter()
        .find(|record| record.session.id == session_id)
        .expect("session should exist");
    assert!(record.active_turn_file_change_grace_deadline.is_none());
    assert!(record.active_turn_file_changes.is_empty());
    assert!(
        record
            .session
            .messages
            .iter()
            .all(|message| !matches!(message, Message::FileChanges { .. }))
    );
    drop(inner);
    fs::remove_dir_all(root).unwrap();
}

// pins: calling `finish_active_turn_file_change_tracking` on a session
// whose `active_turn_start_message_count` is already `None` (i.e. no turn
// was actually running) must clear any stray tracking state without
// opening a new grace window. any pre-existing entries in
// `active_turn_file_changes` are discarded.
// guards against: regressions where a spurious stop/finalize call on an
// idle session opens a 750 ms window during which arbitrary edits by the
// user (outside any agent turn) would get misattributed to the agent.
#[test]
fn idle_finish_active_turn_file_change_tracking_does_not_open_grace_window() {
    let mut inner = StateInner::new();
    let mut record = inner.create_session(
        Agent::Codex,
        Some("Idle Files".to_owned()),
        "/tmp".to_owned(),
        None,
        None,
    );
    record.active_turn_file_changes.insert(
        "/tmp/generated.rs".to_owned(),
        WorkspaceFileChangeKind::Created,
    );

    finish_active_turn_file_change_tracking(&mut record);

    assert!(record.active_turn_start_message_count.is_none());
    assert!(record.active_turn_file_change_grace_deadline.is_none());
    assert!(record.active_turn_file_changes.is_empty());
}

// pins: the first late watcher event that lands inside the grace window
// both emits a `Message::FileChanges` summary and clears the grace
// deadline, so a second late event arriving moments later (still within
// the original 750 ms window) must not produce a second summary. only one
// transcript entry attributable to the just-finished turn is expected.
// guards against: regressions where the deadline is not cleared after the
// late summary is pushed, which would let a noisy debounce burst spam the
// transcript with one `Message::FileChanges` per event instead of a
// single aggregated entry per turn.
#[test]
fn late_turn_file_change_grace_window_emits_only_once() {
    let state = test_app_state();
    let root = test_temp_dir().join(format!("termal-late-file-change-once-{}", Uuid::new_v4()));
    fs::create_dir_all(&root).unwrap();
    let first_file = root.join("first.rs");
    let second_file = root.join("second.rs");
    fs::write(&first_file, "fn first() {}\n").unwrap();
    fs::write(&second_file, "fn second() {}\n").unwrap();

    let session_id = {
        let mut inner = state.inner.lock().expect("state mutex poisoned");
        let record = inner.create_session(
            Agent::Codex,
            Some("Files".to_owned()),
            root.to_string_lossy().into_owned(),
            None,
            None,
        );
        let session_id = record.session.id.clone();
        let index = inner.find_session_index(&session_id).unwrap();
        inner.sessions[index].active_turn_start_message_count =
            Some(inner.sessions[index].session.messages.len());
        finish_active_turn_file_change_tracking(&mut inner.sessions[index]);
        session_id
    };

    state.record_active_turn_file_changes(&[WorkspaceFileChangeEvent {
        path: first_file.to_string_lossy().into_owned(),
        kind: WorkspaceFileChangeKind::Created,
        root_path: Some(root.to_string_lossy().into_owned()),
        session_id: Some(session_id.clone()),
        mtime_ms: None,
        size_bytes: None,
    }]);
    state.record_active_turn_file_changes(&[WorkspaceFileChangeEvent {
        path: second_file.to_string_lossy().into_owned(),
        kind: WorkspaceFileChangeKind::Created,
        root_path: Some(root.to_string_lossy().into_owned()),
        session_id: Some(session_id.clone()),
        mtime_ms: None,
        size_bytes: None,
    }]);

    let snapshot = state.full_snapshot();
    let session = snapshot
        .sessions
        .iter()
        .find(|session| session.id == session_id)
        .expect("session should exist");
    let file_change_messages = session
        .messages
        .iter()
        .filter(|message| matches!(message, Message::FileChanges { .. }))
        .count();
    assert_eq!(file_change_messages, 1);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn workspace_watcher_ignores_unowned_tmp_at_ingress_while_keeping_nested_watched_worktree() {
    let _placement = TestTempRootDirectoryScope::repository_local();
    let state = test_app_state();
    let outer = normalize_user_facing_path(
        &fs::canonicalize(state.test_temp_root.as_ref().unwrap().path()).unwrap(),
    );
    let nested = outer.join(".tmp").join("wt-active");
    fs::create_dir_all(nested.join("src")).unwrap();
    fs::create_dir_all(nested.join(".tmp")).unwrap();
    fs::create_dir_all(outer.join(".tmp").join("unowned-fixture")).unwrap();
    run_git_test_command_output(&outer, &["init"]);
    run_git_test_command_output(&nested, &["init"]);

    {
        let mut inner = state.inner.lock().unwrap();
        for root in [&outer, &nested] {
            inner.create_session(
                Agent::Codex,
                None,
                root.to_string_lossy().into_owned(),
                None,
                None,
            );
            let record = inner.sessions.last_mut().unwrap();
            record.active_turn_generation = 1;
            record.active_turn_start_message_count = Some(record.session.messages.len());
        }
    }

    let scopes = collect_workspace_file_watch_scopes(&state);
    let watch_roots = scopes
        .iter()
        .map(|scope| scope.root_path.clone())
        .collect::<Vec<_>>();
    assert!(watch_roots.contains(&outer));
    assert!(watch_roots.contains(&nested));

    // Unowned .tmp churn under the outer root and nested worktree's own .tmp
    // scratch are dropped right at ingress before entering the pending trie.
    let unowned_tmp_file = outer
        .join(".tmp")
        .join("unowned-fixture")
        .join("churn.json");
    let nested_own_tmp_file = nested.join(".tmp").join("scratch.log");
    fs::write(&unowned_tmp_file, "{}\n").unwrap();
    fs::write(&nested_own_tmp_file, "scratch\n").unwrap();

    let mut pending = WorkspacePendingChanges::default();
    pending.watch_roots = watch_roots.iter().cloned().collect();
    for ignored in [&unowned_tmp_file, &nested_own_tmp_file] {
        pending.ingest(
            Ok(
                NotifyEvent::new(NotifyEventKind::Create(notify::event::CreateKind::File))
                    .add_path(ignored.clone()),
            ),
            std::time::Instant::now(),
        );
    }
    assert!(
        pending.oldest.is_none(),
        "ignored .tmp writes should not enter the pending trie or wake drain"
    );
    assert!(pending.take().is_empty());

    // Even when ingested before watch roots were synced, drain still drops .tmp.
    let mut unsynced = WorkspacePendingChanges::default();
    unsynced.ingest(
        Ok(
            NotifyEvent::new(NotifyEventKind::Create(notify::event::CreateKind::File))
                .add_path(unowned_tmp_file.clone()),
        ),
        std::time::Instant::now(),
    );
    assert!(
        state
            .process_workspace_dirty_batch(unsynced.take())
            .is_empty()
    );

    // Source files inside the watched nested worktree under .tmp remain observable.
    let nested_source = nested.join("src").join("lib.rs");
    fs::write(&nested_source, "pub fn ok() {}\n").unwrap();
    pending.ingest(
        Ok(
            NotifyEvent::new(NotifyEventKind::Create(notify::event::CreateKind::File))
                .add_path(nested_source.clone()),
        ),
        std::time::Instant::now(),
    );
    let batch = pending.take();
    assert_eq!(batch.len(), 1);
    let publication = state.process_workspace_dirty_batch(batch);
    assert_eq!(publication.len(), 1);
    assert_eq!(publication[0].path, nested_source.to_string_lossy());

    // A covering removal of the enclosing .tmp folder still preserves coverage
    // for the separately watched nested worktree beneath it.
    pending.ingest(
        Ok(
            NotifyEvent::new(NotifyEventKind::Remove(notify::event::RemoveKind::Folder))
                .add_path(outer.join(".tmp")),
        ),
        std::time::Instant::now(),
    );
    let covering_batch = pending.take();
    assert_eq!(covering_batch.len(), 1);
    assert!(covering_batch[0].1.covers_watched_root);

    // Root-level exact `.tmp` is ignored, while nested `src/.tmp` and
    // uppercase `.TMP` remain observable on every platform.
    assert!(!is_ignored_workspace_file_event_path(
        &outer.join("src").join(".tmp").join("source.rs"),
        &outer
    ));
    assert!(!is_ignored_workspace_file_event_path(
        &outer.join(".TMP").join("source.rs"),
        &outer
    ));

    // Newly selected nested target under `.tmp` is protected at ingress
    // immediately via `workspace_watch_live_roots` even when `watch_roots`
    // only contains the stale outer snapshot (before periodic reconciliation).
    let fresh_nested = outer.join(".tmp").join("wt-fresh");
    fs::create_dir_all(fresh_nested.join("src")).unwrap();
    run_git_test_command_output(&fresh_nested, &["init"]);
    let fresh_nested = normalize_user_facing_path(&fs::canonicalize(&fresh_nested).unwrap());
    let fresh_source = fresh_nested.join("src").join("fresh.rs");
    fs::write(&fresh_source, "pub fn fresh() {}\n").unwrap();

    let live_roots = {
        let mut inner = state.inner.lock().unwrap();
        inner.create_session(
            Agent::Codex,
            None,
            fresh_nested.to_string_lossy().into_owned(),
            None,
            None,
        );
        Arc::clone(&inner.workspace_watch_live_roots)
    };
    let mut stale_snapshot_pending = WorkspacePendingChanges::default();
    stale_snapshot_pending.watch_roots.insert(outer.clone());
    stale_snapshot_pending.live_watch_roots = Some(live_roots);
    stale_snapshot_pending.ingest(
        Ok(
            NotifyEvent::new(NotifyEventKind::Create(notify::event::CreateKind::File))
                .add_path(unowned_tmp_file.clone()),
        ),
        std::time::Instant::now(),
    );
    assert!(
        stale_snapshot_pending.oldest.is_none(),
        "unowned .tmp must still be dropped at ingress"
    );
    stale_snapshot_pending.ingest(
        Ok(
            NotifyEvent::new(NotifyEventKind::Create(notify::event::CreateKind::File))
                .add_path(fresh_source.clone()),
        ),
        std::time::Instant::now(),
    );
    let fresh_batch = stale_snapshot_pending.take();
    assert_eq!(
        fresh_batch.len(),
        1,
        "newly selected nested .tmp worktree must not be dropped by a stale outer-only ingress snapshot"
    );
    let fresh_pub = state.process_workspace_dirty_batch(fresh_batch);
    assert_eq!(fresh_pub.len(), 1);
    assert_eq!(fresh_pub[0].path, fresh_source.to_string_lossy());

    // A session created under `.tmp/` and removed before reconciliation must
    // be pruned from `live_watch_roots` on reconcile instead of leaking forever.
    let ephemeral = outer.join(".tmp").join("wt-removed-before-reconcile");
    fs::create_dir_all(&ephemeral).unwrap();
    let ephemeral = normalize_user_facing_path(&fs::canonicalize(&ephemeral).unwrap());
    let ephemeral_session_id = {
        let mut inner = state.inner.lock().unwrap();
        let created = inner.create_session(
            Agent::Codex,
            None,
            ephemeral.to_string_lossy().into_owned(),
            None,
            None,
        );
        created.session.id
    };
    {
        let mut inner = state.inner.lock().unwrap();
        inner
            .sessions
            .retain(|record| record.session.id != ephemeral_session_id);
    }
    let reconciled_pending = Mutex::new(stale_snapshot_pending);
    reconcile_workspace_pending_watch_roots(&state, &reconciled_pending);
    {
        let pending = reconciled_pending.lock().unwrap();
        assert!(
            pending
                .live_watch_roots
                .as_ref()
                .unwrap()
                .lock()
                .unwrap()
                .roots_vec()
                .is_empty(),
            "reconcile must prune roots registered through the captured generation, including removed sessions"
        );
    }
    let mut pending = reconciled_pending.into_inner().unwrap();
    pending.ingest(
        Ok(
            NotifyEvent::new(NotifyEventKind::Create(notify::event::CreateKind::File))
                .add_path(ephemeral.join("stale.txt")),
        ),
        std::time::Instant::now(),
    );
    assert!(
        pending.oldest.is_none(),
        "removed .tmp session subtree must be ignored again after reconcile"
    );
}

#[test]
fn block_file_change_capture_early_worker_exit_disconnects_without_hanging() {
    let (state, _owner, _path) = file_change_capture_fixture();
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        block_file_change_capture(&state, Vec::new());
    }));
    assert!(
        result.is_err(),
        "empty event batch exits worker before hook and must fail fast on channel disconnect"
    );
}

#[test]
fn block_file_change_capture_drop_on_unwind_releases_and_joins_worker() {
    let (state, owner, path) = file_change_capture_fixture();
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _capture = block_file_change_capture(
            &state,
            vec![file_change_capture_event(
                &owner,
                &path,
                WorkspaceFileChangeKind::Created,
            )],
        );
        panic!("simulated failure while capture worker is parked");
    }));
    assert!(
        result.is_err(),
        "simulated unwind must propagate after releasing and joining the capture worker"
    );
    let inner = state.inner.lock().unwrap();
    assert_eq!(
        inner.sessions[0].active_turn_file_changes.get(&path),
        Some(&WorkspaceFileChangeKind::Created),
        "Drop during unwind must release the parked worker so it completes and joins"
    );
}

#[test]
fn watcher_metadata_directory_hint_omits_plain_dir_while_keeping_child_and_mixed_events() {
    use notify::event::{CreateKind, ModifyKind, RemoveKind, RenameMode};

    let _placement = TestTempRootDirectoryScope::repository_local();
    let state = test_app_state();
    let root = normalize_user_facing_path(
        &fs::canonicalize(state.test_temp_root.as_ref().unwrap().path()).unwrap(),
    );
    let directory = root.join("config");
    let commands = directory.join("commands");
    fs::create_dir_all(&commands).unwrap();
    let file = directory.join("settings.json");
    fs::write(&file, "{}\n").unwrap();

    // Plain directory Modify(Any) metadata hint is omitted from UI publication.
    let dir_hint =
        NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Any)).add_path(directory.clone());
    assert!(
        state
            .process_workspace_watch_event(&dir_hint, &[])
            .is_empty(),
        "plain directory Modify(Any) hint should not emit a spurious UI event"
    );

    // Mixed batch with directory hint + real child file keeps the child file event.
    let mixed = NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Any))
        .add_path(directory.clone())
        .add_path(file.clone());
    let published = state.process_workspace_watch_event(&mixed, &[]);
    assert_eq!(published.len(), 1);
    assert_eq!(published[0].path, file.to_string_lossy());

    // Parent directory hint + child create coalesce without fabricating a parent event.
    let child = commands.join("new.md");
    fs::write(&child, "new\n").unwrap();
    let mut pending = WorkspacePendingChanges::default();
    let now = std::time::Instant::now();
    pending.ingest(
        Ok(NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Any)).add_path(directory.clone())),
        now,
    );
    pending.ingest(
        Ok(NotifyEvent::new(NotifyEventKind::Create(CreateKind::File)).add_path(child.clone())),
        now,
    );
    let published = state.process_workspace_dirty_batch(pending.take());
    assert_eq!(published.len(), 1);
    assert_eq!(published[0].path, child.to_string_lossy());
    assert_eq!(published[0].kind, WorkspaceFileChangeKind::Created);

    // Child delete and rename remain observable in UI publication.
    fs::remove_file(&child).unwrap();
    let removed =
        NotifyEvent::new(NotifyEventKind::Remove(RemoveKind::File)).add_path(child.clone());
    let published = state.process_workspace_watch_event(&removed, &[]);
    assert_eq!(published.len(), 1);
    assert_eq!(published[0].path, child.to_string_lossy());

    let renamed = directory.join("renamed.json");
    fs::rename(&file, &renamed).unwrap();
    let rename_event =
        NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Name(RenameMode::Both)))
            .add_path(file)
            .add_path(renamed);
    let published = state.process_workspace_watch_event(&rename_event, &[]);
    assert_eq!(published.len(), 2);

    // Namespace events on an existing directory (e.g., replaced directory) stay observable.
    let saved = root.join("saved-config");
    fs::rename(&directory, &saved).unwrap();
    fs::create_dir(&directory).unwrap();
    let removed_dir =
        NotifyEvent::new(NotifyEventKind::Remove(RemoveKind::Folder)).add_path(directory.clone());
    let published = state.process_workspace_watch_event(&removed_dir, &[]);
    assert_eq!(published.len(), 1);
    assert_eq!(published[0].path, directory.to_string_lossy());
    let created_dir =
        NotifyEvent::new(NotifyEventKind::Create(CreateKind::Folder)).add_path(directory.clone());
    let published = state.process_workspace_watch_event(&created_dir, &[]);
    assert_eq!(published.len(), 1);
    assert_eq!(published[0].path, directory.to_string_lossy());

    // Same-batch directory namespace event + Modify(Any) on that directory must
    // bypass plain-dir caching and keep the directory event published.
    let mut batch_pending = WorkspacePendingChanges::default();
    let now = std::time::Instant::now();
    batch_pending.ingest(
        Ok(
            NotifyEvent::new(NotifyEventKind::Create(CreateKind::Folder))
                .add_path(directory.clone()),
        ),
        now,
    );
    batch_pending.ingest(
        Ok(NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Any)).add_path(directory.clone())),
        now,
    );
    let published = state.process_workspace_dirty_batch(batch_pending.take());
    assert_eq!(published.len(), 1);
    assert_eq!(published[0].path, directory.to_string_lossy());

    // Modify(Any) on a symlink/junction directory or a directory under a linked
    // ancestor is NOT omitted as a plain-dir metadata hint.
    let target = root.join("link-target");
    fs::create_dir_all(target.join("child")).unwrap();
    let link = directory.join("linked");
    #[cfg(windows)]
    {
        let output = Command::new("cmd")
            .args(["/d", "/c", "mklink", "/J"])
            .arg(&link)
            .arg(&target)
            .output()
            .expect("create fixture junction");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    #[cfg(unix)]
    std::os::unix::fs::symlink(&target, &link).unwrap();

    for linked_path in [link.clone(), link.join("child")] {
        let linked_hint = NotifyEvent::new(NotifyEventKind::Modify(ModifyKind::Any))
            .add_path(linked_path.clone());
        let published = state.process_workspace_watch_event(&linked_hint, &[]);
        assert_eq!(
            published.len(),
            1,
            "link or linked-ancestor Modify(Any) must stay published: {}",
            linked_path.display()
        );
        assert_eq!(published[0].path, linked_path.to_string_lossy());
    }
    #[cfg(windows)]
    fs::remove_dir(&link).unwrap();
    #[cfg(unix)]
    fs::remove_file(&link).unwrap();
}

#[test]
fn workspace_watcher_indexes_paths_and_reuses_the_idle_scope_snapshot_through_publication() {
    let _placement = TestTempRootDirectoryScope::repository_local();
    let state = test_app_state();
    let outer = normalize_user_facing_path(
        &fs::canonicalize(state.test_temp_root.as_ref().unwrap().path()).unwrap(),
    );
    run_git_test_command_output(&outer, &["init"]);
    let source = outer.join("src").join("main.rs");
    fs::create_dir_all(source.parent().unwrap()).unwrap();
    fs::write(&source, "fn main() {}").unwrap();
    let live = {
        let mut inner = state.inner.lock().unwrap();
        inner.projects.clear();
        inner.sessions.clear();
        inner.create_session(
            Agent::Codex,
            None,
            outer.to_string_lossy().into_owned(),
            None,
            None,
        );
        Arc::clone(&inner.workspace_watch_live_roots)
    };
    let mut changes = WorkspacePendingChanges::default();
    changes.live_watch_roots = Some(Arc::clone(&live));
    let pending = Mutex::new(changes);
    let mut snapshot = WorkspaceWatchSnapshot::default();
    let now = std::time::Instant::now();
    let (wake, receiver) = mpsc::sync_channel(1);
    live.lock().unwrap().bind_wake(wake);
    let mut baseline = None;
    for count in [1, 3] {
        if count == 3 {
            let mut inner = state.inner.lock().unwrap();
            for name in ["a", "z"] {
                let nested = outer.join(name);
                fs::create_dir_all(&nested).unwrap();
                inner.create_session(
                    Agent::Codex,
                    None,
                    nested.to_string_lossy().into_owned(),
                    None,
                    None,
                );
            }
            receiver.try_recv().expect("new sessions wake the watcher");
        }
        assert!(snapshot.refresh(&state, &pending, now));
        assert_eq!(snapshot.roots.len(), count);
        TEST_WATCH_SCOPE_VISITS.set(0);
        TEST_WORKSPACE_WATCH_CANONICALIZE_CALLS.set(0);
        TEST_WATCH_IGNORE_VISITS.set(0);
        TEST_WATCH_ATTRIBUTION_VISITS.set(0);
        let mut probes = Vec::new();
        for (path, visible) in [(outer.join("target/lib"), false), (source.clone(), true)] {
            let event = NotifyEvent::new(NotifyEventKind::Create(notify::event::CreateKind::File))
                .add_path(path);
            TEST_ROOT_LOOKUPS.set(0);
            let (_, woke) = ingest_workspace_notify_event(&pending, Ok(event), now);
            assert_eq!(woke, visible);
            let ingress = TEST_ROOT_LOOKUPS.get();
            let batch = pending.lock().unwrap().take();
            assert!(!snapshot.refresh_for_batch(&state, &pending, now, &batch));
            TEST_ROOT_LOOKUPS.set(0);
            let publication =
                state.process_workspace_dirty_batch_with_roots(batch, &snapshot.roots);
            probes.push((ingress, TEST_ROOT_LOOKUPS.get()));
            assert_eq!(TEST_WATCH_SCOPE_VISITS.get(), 0);
            assert_eq!(TEST_WORKSPACE_WATCH_CANONICALIZE_CALLS.get(), 0);
            if visible {
                assert_eq!(publication.len(), 1);
                assert_eq!(publication[0].path, source.to_string_lossy());
                // Publication still checks current visibility, then active and grace owners.
                assert_eq!(TEST_WATCH_IGNORE_VISITS.get(), count);
                assert_eq!(TEST_WATCH_ATTRIBUTION_VISITS.get(), 2 * count);
            } else {
                assert!(publication.is_empty());
                assert_eq!(TEST_ROOT_LOOKUPS.get(), 0);
                assert_eq!(TEST_WATCH_IGNORE_VISITS.get(), 0);
                assert_eq!(TEST_WATCH_ATTRIBUTION_VISITS.get(), 0);
            }
        }
        // Adding sibling roots must not add probes for the same paths.
        if let Some(previous) = &baseline {
            assert_eq!(&probes, previous);
        } else {
            baseline = Some(probes);
        }
    }
    let removed = state.inner.lock().unwrap().remove_session_at(1).unwrap();
    receiver.try_recv().expect("removal wakes the watcher");
    assert!(snapshot.refresh(&state, &pending, now));
    assert!(
        !snapshot
            .roots
            .contains(FsPath::new(&removed.session.workdir))
    );
    assert_eq!(snapshot.roots.len(), 2);

    // The remaining nested session shares its parent's recursive watch.
    // Both loss and return must be detected even without a namespace event.
    let nested = snapshot
        .roots
        .iter()
        .find(|p| *p != &outer)
        .unwrap()
        .clone();
    let backstop = std::time::Duration::from_secs(61);
    TEST_WATCH_SCOPE_VISITS.set(0);
    TEST_WORKSPACE_WATCH_CANONICALIZE_CALLS.set(0);
    snapshot.refresh(&state, &pending, now + backstop);
    assert_eq!(TEST_WORKSPACE_WATCH_CANONICALIZE_CALLS.get(), 0);
    assert_eq!(TEST_WATCH_SCOPE_VISITS.get(), 0);
    let moved = outer.join("moved");
    fs::rename(&nested, &moved).unwrap();
    assert!(snapshot.refresh(&state, &pending, now + backstop * 2));
    assert!(!snapshot.roots.contains(&nested));
    fs::rename(&moved, &nested).unwrap();
    assert!(snapshot.refresh(&state, &pending, now + backstop * 3));
    assert!(snapshot.roots.contains(&nested));

    // A new local project must take effect without waiting for another tick.
    fs::create_dir(&moved).unwrap();
    state.inner.lock().unwrap().create_project(
        None,
        moved.to_string_lossy().into_owned(),
        default_local_remote_id(),
    );
    assert!(snapshot.refresh(&state, &pending, now + backstop * 3));
    assert!(snapshot.roots.contains(&moved));
}

#[test]
fn workspace_watcher_checks_the_missing_child_before_widening_to_a_shared_ancestor() {
    let _placement = TestTempRootDirectoryScope::repository_local();
    let state = test_app_state();
    let outer = normalize_user_facing_path(
        &fs::canonicalize(state.test_temp_root.as_ref().unwrap().path()).unwrap(),
    );
    run_git_test_command_output(&outer, &["init"]);
    let mut shared = outer.join(".tmp");
    while shared.components().count() < WORKSPACE_PENDING_DEPTH {
        shared.push("d");
    }
    let healthy = shared.join("healthy");
    let returning = shared.join("returning");
    fs::create_dir_all(&healthy).unwrap();
    let mut changes = WorkspacePendingChanges::default();
    {
        let mut inner = state.inner.lock().unwrap();
        for dir in [&outer, &healthy, &returning] {
            inner.create_session(
                Agent::Codex,
                None,
                dir.to_string_lossy().into_owned(),
                None,
                None,
            );
        }
        changes.live_watch_roots = Some(Arc::clone(&inner.workspace_watch_live_roots));
    }
    let pending = Mutex::new(changes);
    let mut snapshot = WorkspaceWatchSnapshot::default();
    let now = std::time::Instant::now();
    assert!(snapshot.refresh(&state, &pending, now));
    assert!(snapshot.roots.contains(&healthy));
    assert!(!snapshot.roots.contains(&returning));
    let write = |dir: &FsPath| {
        let path = dir.join("first.rs");
        fs::write(&path, "fn first() {}").unwrap();
        let event = NotifyEvent::new(NotifyEventKind::Modify(notify::event::ModifyKind::Data(
            notify::event::DataChange::Any,
        )))
        .add_path(path);
        assert!(ingest_workspace_notify_event(&pending, Ok(event), now).1);
    };
    let mut drain = || {
        let batch = pending.lock().unwrap().take();
        snapshot.refresh_for_batch(&state, &pending, now, &batch);
        state.process_workspace_dirty_batch_with_roots(batch, &snapshot.roots)
    };
    fs::create_dir(&returning).unwrap();
    write(&returning);
    let parked = outer.join("parked");
    fs::rename(&returning, &parked).unwrap();
    TEST_WATCH_ATTRIBUTION_VISITS.set(0);
    assert!(drain().is_empty());
    assert_eq!(TEST_WATCH_ATTRIBUTION_VISITS.get(), 0);

    // Both a healthy sibling and the first write after a real return
    // independently justify the existing bounded subtree notification.
    for dir in [&healthy, &returning] {
        if dir == &returning {
            fs::rename(&parked, &returning).unwrap();
        }
        write(dir);
        let publication = drain();
        assert_eq!(publication.len(), 1);
        assert_eq!(publication[0].path, shared.to_string_lossy());
        assert_eq!(publication[0].kind, WorkspaceFileChangeKind::Subtree);
    }
}

#[test]
fn workspace_watcher_rechecks_a_missing_nested_workdir_before_draining_its_first_writes() {
    let _placement = TestTempRootDirectoryScope::repository_local();
    let state = test_app_state();
    let outer = normalize_user_facing_path(
        &fs::canonicalize(state.test_temp_root.as_ref().unwrap().path()).unwrap(),
    );
    let nested = outer.join(".tmp").join("returning");
    let shallow = outer.join(".tmp").join("shallow");
    let deeper = shallow.join("deeper");
    let mut changes = WorkspacePendingChanges::default();
    {
        let mut inner = state.inner.lock().unwrap();
        for root in [&outer, &nested, &shallow, &deeper] {
            inner.create_session(
                Agent::Codex,
                None,
                root.to_string_lossy().into_owned(),
                None,
                None,
            );
        }
        changes.live_watch_roots = Some(Arc::clone(&inner.workspace_watch_live_roots));
    }
    let pending = Mutex::new(changes);
    let mut snapshot = WorkspaceWatchSnapshot::default();
    let now = std::time::Instant::now();
    assert!(snapshot.refresh(&state, &pending, now));
    assert!(!snapshot.roots.contains(&nested));
    // A notification can outlive its path. On folding platforms an
    // unrelated case-sensitive sibling also nominates this missing root.
    #[cfg(any(windows, target_os = "macos"))]
    let hint = nested.with_file_name("Returning");
    #[cfg(not(any(windows, target_os = "macos")))]
    let hint = nested.clone();
    TEST_WATCH_SCOPE_VISITS.set(0);
    TEST_WORKSPACE_WATCH_CANONICALIZE_CALLS.set(0);
    for name in ["one", "two"] {
        let event = NotifyEvent::new(NotifyEventKind::Create(notify::event::CreateKind::File))
            .add_path(hint.join(name));
        assert!(ingest_workspace_notify_event(&pending, Ok(event), now).1);
        let batch = pending.lock().unwrap().take();
        assert!(!snapshot.refresh_for_batch(&state, &pending, now, &batch));
        assert!(
            state
                .process_workspace_dirty_batch_with_roots(batch, &snapshot.roots)
                .is_empty()
        );
    }
    assert_eq!(TEST_WATCH_SCOPE_VISITS.get(), 0);
    assert_eq!(TEST_WORKSPACE_WATCH_CANONICALIZE_CALLS.get(), 0);

    // Both missing ancestors nominate this data write. The deeper owner
    // still admits it if the shallower session retires before drain.
    fs::create_dir_all(&deeper).unwrap();
    run_git_test_command_output(&deeper, &["init"]);
    let first = deeper.join("first.rs");
    fs::write(&first, "fn first() {}").unwrap();
    let data = NotifyEvent::new(NotifyEventKind::Modify(notify::event::ModifyKind::Data(
        notify::event::DataChange::Any,
    )))
    .add_path(first.clone());
    assert!(ingest_workspace_notify_event(&pending, Ok(data), now).1);
    state
        .inner
        .lock()
        .unwrap()
        .retain_sessions(|record| record.session.workdir != shallow.to_string_lossy());
    let batch = pending.lock().unwrap().take();
    assert!(snapshot.refresh_for_batch(&state, &pending, now, &batch));
    assert!(!snapshot.roots.contains(&shallow));
    assert!(snapshot.roots.contains(&deeper));
    let publication = state.process_workspace_dirty_batch_with_roots(batch, &snapshot.roots);
    assert_eq!(publication.len(), 1);
    assert_eq!(publication[0].path, first.to_string_lossy());

    // Retiring the outer session must not turn a buffered, ignored
    // removal into a change outside every current root.
    for path in [nested.join("gone").join("child"), nested.join("gone")] {
        let removal = NotifyEvent::new(NotifyEventKind::Remove(notify::event::RemoveKind::Any))
            .add_path(path);
        assert!(ingest_workspace_notify_event(&pending, Ok(removal), now).1);
    }
    let batch = pending.lock().unwrap().take();
    assert!(batch.iter().any(|(path, _)| path == &nested.join("gone")));
    state
        .inner
        .lock()
        .unwrap()
        .retain_sessions(|record| record.session.workdir != outer.to_string_lossy());
    assert!(snapshot.refresh_for_batch(&state, &pending, now, &batch));
    assert!(!snapshot.roots.contains(&outer));
    assert!(
        state
            .process_workspace_dirty_batch_with_roots(batch, &snapshot.roots)
            .is_empty()
    );
    state.inner.lock().unwrap().create_session(
        Agent::Codex,
        None,
        outer.to_string_lossy().into_owned(),
        None,
        None,
    );
    assert!(snapshot.refresh(&state, &pending, now));
    // On a case-insensitive volume the backend reports the new spelling,
    // even though the session retained its original workdir.
    #[cfg(windows)]
    let nested = {
        let replacement = nested.with_file_name("Returning");
        fs::create_dir_all(&replacement).unwrap();
        if nested.is_dir() { replacement } else { nested }
    };
    fs::create_dir_all(&nested).unwrap();
    run_git_test_command_output(&nested, &["init"]);
    let source = nested.join("first.rs");
    fs::write(&source, "fn first() {}").unwrap();
    for path in [&nested, &source] {
        let event = NotifyEvent::new(NotifyEventKind::Create(notify::event::CreateKind::Any))
            .add_path(path.clone());
        assert!(ingest_workspace_notify_event(&pending, Ok(event), now).1);
    }
    // A refresh can resolve the root before the batch is due. The first
    // removal must not be replayed after the later removal and creation.
    let recreated = nested.join("recreated.rs");
    let notify_recreated = |kind| {
        let event = NotifyEvent::new(kind).add_path(recreated.clone());
        assert!(ingest_workspace_notify_event(&pending, Ok(event), now).1);
    };
    let remove = NotifyEventKind::Remove(notify::event::RemoveKind::File);
    notify_recreated(remove);
    assert!(snapshot.refresh(&state, &pending, now));
    assert!(snapshot.roots.contains(&nested));
    notify_recreated(remove);
    fs::write(&recreated, "fn recreated() {}").unwrap();
    notify_recreated(NotifyEventKind::Create(notify::event::CreateKind::File));
    let batch = pending.lock().unwrap().take();
    snapshot.refresh_for_batch(&state, &pending, now, &batch);
    let publication = state.process_workspace_dirty_batch_with_roots(batch, &snapshot.roots);
    assert!(
        publication
            .iter()
            .any(|change| change.path == source.to_string_lossy())
    );
    let kinds = publication
        .iter()
        .filter(|change| change.path == recreated.to_string_lossy())
        .map(|change| change.kind)
        .collect::<Vec<_>>();
    assert_eq!(kinds, [WorkspaceFileChangeKind::Modified]);
}

#[test]
fn collect_workspace_file_watch_scopes_deduplicates_canonicalization_across_shared_workdirs() {
    let temp = TestTempRoot::create("watch-scope-canonicalize-dedup");
    let root_a = temp.path().join("repo-a");
    let root_b = temp.path().join("repo-b");
    fs::create_dir_all(&root_a).unwrap();
    fs::create_dir_all(&root_b).unwrap();
    let canonical_a = normalize_user_facing_path(&fs::canonicalize(&root_a).unwrap());
    let canonical_b = normalize_user_facing_path(&fs::canonicalize(&root_b).unwrap());

    let state = test_app_state();
    {
        let mut inner = state.inner.lock().unwrap();
        inner.projects.clear();
        inner.sessions.clear();
    }
    let project = state
        .create_project(CreateProjectRequest {
            name: Some("Repo A".to_owned()),
            root_path: root_a.to_string_lossy().into_owned(),
            remote_id: default_local_remote_id(),
        })
        .unwrap();
    {
        let mut inner = state.inner.lock().unwrap();
        for i in 0..8 {
            let workdir = if i % 2 == 0 {
                root_a.to_string_lossy().into_owned()
            } else {
                format!("  {}  ", root_a.display())
            };
            inner.create_session(
                Agent::Codex,
                None,
                workdir,
                Some(project.project_id.clone()),
                None,
            );
        }
        for _ in 0..4 {
            inner.create_session(
                Agent::Codex,
                None,
                root_b.to_string_lossy().into_owned(),
                None,
                None,
            );
        }
    }

    TEST_WORKSPACE_WATCH_CANONICALIZE_CALLS.with(|count| count.set(0));
    let scopes = collect_workspace_file_watch_scopes(&state);
    let canonicalize_calls = TEST_WORKSPACE_WATCH_CANONICALIZE_CALLS.with(|count| count.get());

    assert_eq!(
        canonicalize_calls, 2,
        "13 project/session entries across 2 distinct roots must canonicalize each unique root only once"
    );
    assert_eq!(
        scopes.len(),
        13,
        "deduplicating canonicalization must preserve all per-project and per-session scopes"
    );
    assert_eq!(
        scopes
            .iter()
            .filter(|scope| scope.root_path == canonical_a)
            .count(),
        9
    );
    assert_eq!(
        scopes
            .iter()
            .filter(|scope| scope.root_path == canonical_b)
            .count(),
        4
    );
}
