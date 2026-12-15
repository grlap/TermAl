//! `PersistedState` load/serialize round-trip tests.
//!
//! `PersistedState` is the on-disk schema for TermAl's entire backend
//! state: preferences, projects, remotes, sessions, orchestrators, and
//! workspace layouts. Runtime persistence uses the SQLite-backed store in
//! `src/persist/mod.rs`, while schema-shape tests deserialize in memory when they
//! need to corrupt individual fields deliberately.
//!
//! Schema validation on load is deliberately strict: any missing
//! required field produces an error rather than a silent default, so a
//! corrupted or partially-migrated file cannot resurrect sessions with
//! quietly-broken state. Path normalization additionally folds Windows
//! `\\?\` extended-length prefixes and legacy backslash forms to a
//! canonical form, so a file saved on one machine reloads cleanly on
//! another.
//!
//! The `persisted_state_load_error_after_mutation` helper takes a mutation
//! closure, deserializes the mutated value through the persisted-state schema,
//! and returns the error string. Each required-field test stays focused on a
//! single missing-field assertion without reviving the removed JSON file path.

use super::*;

// A guarded root under the product test directory: removal failures are
// reported and the leftover is traced to its test, never swallowed.
struct PersistTestRoot(TestTempRoot);

impl PersistTestRoot {
    fn new(label: &str) -> Self {
        Self(TestTempRoot::create(&format!("termal-persist-{label}")))
    }

    fn path(&self) -> &FsPath {
        self.0.path()
    }
}

fn persisted_state_load_error_after_mutation<F>(inner: StateInner, mutate: F) -> String
where
    F: FnOnce(&mut Value),
{
    let mut encoded = persisted_state_value(&inner);
    mutate(&mut encoded);

    let err = match state_inner_from_persisted_value(encoded) {
        Ok(_) => panic!("mutated persisted state should fail to load"),
        Err(err) => err,
    };
    format!("{err:#}")
}

fn persisted_state_value(inner: &StateInner) -> Value {
    serde_json::to_value(PersistedState::from_inner(inner))
        .expect("persisted state should serialize")
}

fn state_inner_from_persisted_value(encoded: Value) -> Result<StateInner> {
    let persisted: PersistedState =
        serde_json::from_value(encoded).context("failed to deserialize persisted state")?;
    persisted
        .into_inner()
        .context("failed to validate state from in-memory persisted state")
}

#[test]
fn app_state_boot_ignores_legacy_coordination_tables_and_initializes_current_store() {
    let state_root = PersistTestRoot::new("boot-current-coordination");
    let persistence_path = state_root.path().join("termal.sqlite");
    let coordination_path = resolve_coordination_persistence_path(&persistence_path);
    let templates_path = state_root.path().join("orchestrators.json");
    persist_state(&persistence_path, &StateInner::new())
        .expect("empty application state should persist");
    {
        let connection = rusqlite::Connection::open(&persistence_path)
            .expect("primary state database should reopen");
        connection
            .execute_batch(
                "
                CREATE TABLE mailboxes (
                  id TEXT PRIMARY KEY,
                  participant_key TEXT NOT NULL UNIQUE,
                  created_at TEXT NOT NULL,
                  next_sequence INTEGER NOT NULL
                );
                INSERT INTO mailboxes(id, participant_key, created_at, next_sequence)
                VALUES(
                  'mailbox-obsolete-boot',
                  'session-old-a\\nsession-old-b',
                  '2026-07-26T00:00:00Z',
                  2
                );
                ",
            )
            .expect("obsolete embedded coordination fixture should initialize");
    }

    let state = AppState::new_with_paths(
        state_root.path().to_string_lossy().into_owned(),
        persistence_path.clone(),
        templates_path,
    )
    .expect("AppState boot should ignore coordination tables in the primary database");
    assert!(
        coordination_path.exists(),
        "boot should create the sibling coordination database"
    );
    assert!(
        state
            .mailbox_store
            .list_for_session("session-old-b")
            .expect("current mailbox store should list")
            .is_empty(),
        "obsolete primary-database coordination rows must not be imported"
    );
    let primary_connection = rusqlite::Connection::open(&persistence_path)
        .expect("primary state database should remain readable during boot");
    let obsolete_mailbox_id: String = primary_connection
        .query_row(
            "SELECT id FROM mailboxes WHERE id = 'mailbox-obsolete-boot'",
            [],
            |row| row.get(0),
        )
        .expect("obsolete primary-database mailbox row should remain untouched");
    assert_eq!(obsolete_mailbox_id, "mailbox-obsolete-boot");
    drop(primary_connection);

    let connection = state
        .mailbox_store
        .connection()
        .expect("current mailbox connection should be available");
    let mailbox_count: u32 = connection
        .query_row("SELECT COUNT(*) FROM mailboxes", [], |row| row.get(0))
        .expect("current mailbox count should read");
    assert_eq!(
        mailbox_count, 0,
        "the independent current coordination database must start empty"
    );
    let mut metadata_statement = connection
        .prepare("SELECT key, value FROM meta ORDER BY key")
        .expect("metadata query should prepare");
    let metadata = metadata_statement
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .expect("metadata query should run")
        .collect::<rusqlite::Result<Vec<_>>>()
        .expect("metadata should decode");
    assert_eq!(
        metadata,
        vec![(
            "coordination_schema_version".to_owned(),
            COORDINATION_SQLITE_SCHEMA_VERSION.to_owned()
        )],
        "boot must create only current coordination metadata"
    );
    drop(metadata_statement);
    drop(connection);

    let first = state
        .mailbox_store
        .append(&MailboxAppendInput {
            sender_session_id: "session-current-sender".to_owned(),
            sender_name: "Sender".to_owned(),
            target_session_id: "session-current-target".to_owned(),
            target_name: "Target".to_owned(),
            body: "First current-schema message".to_owned(),
            idempotency_key: "current-boot-1".to_owned(),
            topic: Some("boot-order".to_owned()),
            state_stamp: None,
        })
        .expect("current mailbox append should succeed");
    assert_eq!(
        first.sequence, 1,
        "fresh coordination history starts independently of obsolete embedded rows"
    );
    drop(first);
    state.shutdown_persist_blocking();
}

#[test]
fn app_state_boot_rejects_obsolete_coordination_schema_without_rewrite() {
    let state_root = PersistTestRoot::new("boot-reject-obsolete-coordination");
    let persistence_path = state_root.path().join("termal.sqlite");
    let coordination_path = resolve_coordination_persistence_path(&persistence_path);
    let templates_path = state_root.path().join("orchestrators.json");
    persist_state(&persistence_path, &StateInner::new())
        .expect("empty application state should persist");
    {
        let connection = rusqlite::Connection::open(&coordination_path)
            .expect("obsolete coordination fixture should open");
        connection
            .execute_batch(
                "
                CREATE TABLE mailboxes (
                  id TEXT PRIMARY KEY,
                  participant_key TEXT NOT NULL UNIQUE,
                  created_at TEXT NOT NULL,
                  next_sequence INTEGER NOT NULL
                );
                INSERT INTO mailboxes(id, participant_key, created_at, next_sequence)
                VALUES(
                  'mailbox-obsolete-coordination',
                  'session-old-a\\nsession-old-b',
                  '2026-09-03T00:00:00Z',
                  2
                );
                ",
            )
            .expect("obsolete coordination fixture should initialize");
    }
    let before =
        fs::read(&coordination_path).expect("obsolete coordination bytes should read before boot");

    let error = match AppState::new_with_paths(
        state_root.path().to_string_lossy().into_owned(),
        persistence_path,
        templates_path,
    ) {
        Ok(state) => {
            state.shutdown_persist_blocking();
            panic!("AppState boot must reject an obsolete coordination schema");
        }
        Err(error) => error,
    };
    let rendered = format!("{error:#}");
    assert!(
        rendered.contains("unsupported coordination database schema"),
        "{rendered}"
    );
    assert!(
        rendered.contains("Move or delete that coordination database"),
        "{rendered}"
    );
    assert!(
        rendered.contains(&coordination_path.display().to_string()),
        "boot error must name the actual coordination database path: {rendered}"
    );
    assert_eq!(
        fs::read(&coordination_path)
            .expect("obsolete coordination bytes should remain readable after rejection"),
        before,
        "boot validation must reject obsolete coordination state without rewriting it"
    );
}

#[test]
fn app_state_boot_hands_durable_project_board_cleanup_to_the_dedicated_worker() {
    let state_root = PersistTestRoot::new("board-cleanup-replay");
    let persistence_path = state_root.path().join("termal.sqlite");
    let coordination_path = resolve_coordination_persistence_path(&persistence_path);
    let templates_path = state_root.path().join("orchestrators.json");
    let scope_project_id = "project-deleted-before-crash";
    let mut inner = StateInner::new();
    inner
        .pending_coordination_scope_deletions
        .insert(scope_project_id.to_owned());
    persist_state(&persistence_path, &inner).expect("pending cleanup outbox should persist");
    bootstrap_coordination_database(&coordination_path)
        .expect("coordination database should initialize before writes");
    {
        let board_store =
            CoordinationBoardStore::open(&coordination_path).expect("board store should open");
        let mut input = CoordinationBoardSetInput {
            scope_project_id: scope_project_id.to_owned(),
            key: "status.before-crash".to_owned(),
            value: Some(json!("present")),
            expected_revision: 0,
            author_session_id: "session-before-crash".to_owned(),
            author_name: "Before Crash".to_owned(),
            idempotency_key: "before-crash-write".to_owned(),
            state_stamp: None,
        };
        board_store
            .set(&input)
            .expect("pre-crash board row should persist");
        input.key = "status.second".to_owned();
        input.idempotency_key = "before-crash-write-2".to_owned();
        board_store
            .set(&input)
            .expect("second pre-crash board row should persist");
    }

    let state = AppState::new_with_paths(
        state_root.path().to_string_lossy().into_owned(),
        persistence_path.clone(),
        templates_path,
    )
    .expect("boot should schedule the durable cleanup outbox");
    // Stop both background workers before asserting the cleanup result. If the
    // dedicated worker already won the race this pass is an idempotent no-op;
    // otherwise it deterministically completes the same durable work without
    // any wall-clock polling.
    state.shutdown_persist_blocking();
    let pass = process_pending_coordination_scope_deletions(&state.inner, |scope_project_id| {
        state
            .coordination_board_store
            .delete_scope_for_project_lifecycle(scope_project_id)
    });
    assert!(!pass.pending);
    {
        let inner = state.inner.lock().expect("state mutex poisoned");
        state
            .persist_internal_locked(&inner)
            .expect("completed cleanup should clear the durable outbox");
    }
    let error = state
        .coordination_board_store
        .set(&CoordinationBoardSetInput {
            scope_project_id: scope_project_id.to_owned(),
            key: "status.stale-writer".to_owned(),
            value: Some(json!("must-not-reappear")),
            expected_revision: 0,
            author_session_id: "session-stale".to_owned(),
            author_name: "Stale".to_owned(),
            idempotency_key: "stale-after-restart".to_owned(),
            state_stamp: None,
        })
        .expect_err("dedicated cleanup must install a durable deletion fence");
    assert_eq!(
        error
            .downcast_ref::<CoordinationBoardStoreError>()
            .expect("stale write should return a typed board error")
            .kind,
        CoordinationBoardStoreErrorKind::NotFound
    );
    assert!(
        state
            .inner
            .lock()
            .expect("state mutex poisoned")
            .pending_coordination_scope_deletions
            .is_empty(),
        "cleanup should clear the in-memory outbox only after board cleanup"
    );
    drop(state);

    let reloaded = load_state(&persistence_path)
        .expect("primary state should reload")
        .expect("primary state should exist");
    assert!(
        reloaded.pending_coordination_scope_deletions.is_empty(),
        "cleanup persist should durably clear the completed cleanup outbox"
    );
}

#[test]
fn coordination_cleanup_pass_completes_available_scopes_and_retains_retryable_failures() {
    let retryable_scope = "project-retryable-cleanup";
    let completed_scope = "project-completed-cleanup";
    let mut inner = StateInner::new();
    inner
        .pending_coordination_scope_deletions
        .insert(retryable_scope.to_owned());
    inner
        .pending_coordination_scope_deletions
        .insert(completed_scope.to_owned());
    let inner = Arc::new(StateMutex::new(inner));

    let pass = process_pending_coordination_scope_deletions(&inner, |scope_project_id| {
        if scope_project_id == retryable_scope {
            Err(coordination_board_store_error(
                CoordinationBoardStoreErrorKind::Retryable,
                "coordination storage is temporarily busy; no write was committed",
            ))
        } else {
            Ok(true)
        }
    });

    assert_eq!(pass.completed, 1);
    assert!(pass.pending);
    let inner = inner.lock().expect("state mutex poisoned");
    assert!(
        inner
            .pending_coordination_scope_deletions
            .contains(retryable_scope),
        "retryable cleanup must remain durably queued for the cleanup worker"
    );
    assert!(
        !inner
            .pending_coordination_scope_deletions
            .contains(completed_scope),
        "completed cleanup should leave the outbox"
    );
}

#[test]
fn coordination_cleanup_pass_retains_non_retryable_failures_without_blocking_primary_work() {
    let scope_project_id = "project-permanent-cleanup-failure";
    let mut inner = StateInner::new();
    inner
        .pending_coordination_scope_deletions
        .insert(scope_project_id.to_owned());
    let inner = Arc::new(StateMutex::new(inner));

    let pass = process_pending_coordination_scope_deletions(&inner, |_| {
        Err(anyhow!("coordination database is corrupt"))
    });

    assert_eq!(pass.completed, 0);
    assert!(pass.pending);
    assert!(
        inner
            .lock()
            .expect("state mutex poisoned")
            .pending_coordination_scope_deletions
            .contains(scope_project_id),
        "a failed cleanup must never be removed from the durable outbox"
    );
}

#[test]
fn response_board_detachment_pass_retains_failures_and_retries_with_the_last_name() {
    let project_id = "project-response-board-detach-retry";
    let last_project_name = "Renamed before deletion";
    let mut inner = StateInner::new();
    inner
        .pending_response_board_project_detachments
        .insert(project_id.to_owned(), last_project_name.to_owned());
    let inner = Arc::new(StateMutex::new(inner));

    let failed = process_pending_response_board_project_detachments(
        &inner,
        |observed_project_id, observed_project_name| {
            assert_eq!(observed_project_id, project_id);
            assert_eq!(observed_project_name, last_project_name);
            Err("response-board database is temporarily unavailable".to_owned())
        },
    );
    assert_eq!(failed.completed, 0);
    assert!(failed.pending);
    assert_eq!(
        inner
            .lock()
            .expect("state mutex poisoned")
            .pending_response_board_project_detachments
            .get(project_id)
            .map(String::as_str),
        Some(last_project_name),
        "failed conversion must retain both the durable intent and final name"
    );

    let retried = process_pending_response_board_project_detachments(
        &inner,
        |observed_project_id, observed_project_name| {
            assert_eq!(observed_project_id, project_id);
            assert_eq!(observed_project_name, last_project_name);
            Ok(())
        },
    );
    assert_eq!(retried.completed, 1);
    assert!(!retried.pending);
    assert!(
        inner
            .lock()
            .expect("state mutex poisoned")
            .pending_response_board_project_detachments
            .is_empty()
    );
}

#[test]
fn coordination_cleanup_pass_handles_multiple_scopes_and_a_large_cascade_outside_primary_worker() {
    let state_root = PersistTestRoot::new("coordination-cleanup-large-cascade");
    let coordination_path = state_root.path().join("coordination.sqlite");
    let store = CoordinationBoardStore::open(&coordination_path).expect("board store should open");
    {
        let connection = store
            .connection()
            .expect("test should access the board connection");
        connection
            .execute_batch(
                "
                INSERT INTO coordination_board_scopes(scope_id, generation)
                VALUES('project-large-cleanup', 5000),
                      ('project-second-cleanup', 0);
                WITH RECURSIVE revisions(value) AS (
                  VALUES(1)
                  UNION ALL
                  SELECT value + 1 FROM revisions WHERE value < 5000
                )
                INSERT INTO coordination_board_history(
                  scope_id, key, revision, generation, value_json,
                  author_session_id, author_name, updated_at, state_stamp
                )
                SELECT
                  'project-large-cleanup', 'history.large', value, value, '\"retained\"',
                  'session-history', 'History', '2026-07-27T00:00:00.000Z', NULL
                FROM revisions;
                ",
            )
            .expect("large retained-history fixture should persist");
    }
    let mut inner = StateInner::new();
    inner
        .pending_coordination_scope_deletions
        .insert("project-large-cleanup".to_owned());
    inner
        .pending_coordination_scope_deletions
        .insert("project-second-cleanup".to_owned());
    let inner = Arc::new(StateMutex::new(inner));

    let pass = process_pending_coordination_scope_deletions(&inner, |scope_project_id| {
        store.delete_scope_for_project_lifecycle(scope_project_id)
    });

    assert_eq!(pass.completed, 2);
    assert!(!pass.pending);
    assert!(
        inner
            .lock()
            .expect("state mutex poisoned")
            .pending_coordination_scope_deletions
            .is_empty()
    );
    let connection = store
        .connection()
        .expect("test should access the board connection");
    let retained_rows: u64 = connection
        .query_row(
            "SELECT COUNT(*) FROM coordination_board_history",
            [],
            |row| row.get(0),
        )
        .expect("history count should query");
    assert_eq!(retained_rows, 0, "large scope cascade should be complete");
}

#[test]
fn project_deletion_outbox_survives_deferred_worker_cleanup_and_fences_across_restart() {
    let state_root = PersistTestRoot::new("board-cleanup-worker");
    let persistence_path = state_root.path().join("termal.sqlite");
    let templates_path = state_root.path().join("orchestrators.json");
    let project_id;
    {
        let state = AppState::new_with_paths(
            state_root.path().to_string_lossy().into_owned(),
            persistence_path.clone(),
            templates_path.clone(),
        )
        .expect("initial AppState should boot");
        project_id = create_test_project(&state, state_root.path(), "Durable Delete Project");
        state
            .coordination_board_store
            .set(&CoordinationBoardSetInput {
                scope_project_id: project_id.clone(),
                key: "status.before-delete".to_owned(),
                value: Some(json!("present")),
                expected_revision: 0,
                author_session_id: "session-before-delete".to_owned(),
                author_name: "Before Delete".to_owned(),
                idempotency_key: "worker-delete-seed".to_owned(),
                state_stamp: None,
            })
            .expect("board fixture should persist");
        let connection_blocker = state
            .coordination_board_store
            .connection()
            .expect("test should hold cleanup behind the private connection");

        state
            .delete_project(&project_id)
            .expect("project deletion should enqueue durable cleanup");
        state.shutdown_persist_blocking();

        let inner = state.inner.lock().expect("state mutex poisoned");
        assert!(
            inner
                .projects
                .iter()
                .all(|project| project.id != project_id),
            "the deleted project must remain absent after the persist drain"
        );
        assert!(
            inner
                .pending_coordination_scope_deletions
                .contains(&project_id),
            "shutdown must leave blocked cleanup durable for a later worker"
        );
        drop(inner);
        drop(connection_blocker);

        let durable = load_state(&persistence_path)
            .expect("primary state should reload")
            .expect("primary state should exist");
        assert!(
            durable
                .pending_coordination_scope_deletions
                .contains(&project_id),
            "the outbox must reach termal.sqlite before deferred cleanup"
        );
        let pass = process_pending_coordination_scope_deletions(&state.inner, |scope_project_id| {
            state
                .coordination_board_store
                .delete_scope_for_project_lifecycle(scope_project_id)
        });
        assert_eq!(pass.completed, 1);
        assert!(!pass.pending);
        {
            let inner = state.inner.lock().expect("state mutex poisoned");
            state
                .persist_internal_locked(&inner)
                .expect("completed cleanup should durably clear the outbox");
        }
        let error = state
            .coordination_board_store
            .get(&project_id, "status.before-delete")
            .expect_err("cleanup must fence and delete the board scope");
        assert_eq!(
            error
                .downcast_ref::<CoordinationBoardStoreError>()
                .expect("deleted scope should return a typed board error")
                .kind,
            CoordinationBoardStoreErrorKind::NotFound
        );
    }

    let restarted = AppState::new_with_paths(
        state_root.path().to_string_lossy().into_owned(),
        persistence_path,
        templates_path,
    )
    .expect("restarted AppState should boot");
    let inner = restarted.inner.lock().expect("state mutex poisoned");
    assert!(
        inner
            .projects
            .iter()
            .all(|project| project.id != project_id),
        "the primary project deletion must survive restart"
    );
    assert!(
        inner.pending_coordination_scope_deletions.is_empty(),
        "completed cleanup must not reappear in the durable outbox"
    );
    drop(inner);
    let stale_write = restarted
        .coordination_board_store
        .set(&CoordinationBoardSetInput {
            scope_project_id: project_id,
            key: "status.after-restart".to_owned(),
            value: Some(json!("must-not-reappear")),
            expected_revision: 0,
            author_session_id: "session-stale-after-restart".to_owned(),
            author_name: "Stale".to_owned(),
            idempotency_key: "worker-delete-stale".to_owned(),
            state_stamp: None,
        })
        .expect_err("the coordination-side fence must survive restart");
    assert_eq!(
        stale_write
            .downcast_ref::<CoordinationBoardStoreError>()
            .expect("stale write should return a typed board error")
            .kind,
        CoordinationBoardStoreErrorKind::NotFound
    );
    restarted.shutdown_persist_blocking();
}

#[test]
fn explicit_state_paths_isolate_telegram_data_dir_from_process_home() {
    let state_root = PersistTestRoot::new("telegram-data-dir");
    let state = AppState::new_with_paths(
        state_root.path().to_string_lossy().into_owned(),
        state_root.path().join("termal.sqlite"),
        state_root.path().join("orchestrators.json"),
    )
    .expect("AppState should boot from explicit test paths");

    assert_eq!(
        state.telegram_data_dir(),
        state_root.path().join(".termal"),
        "an explicitly rooted test state must not depend on process-global HOME"
    );
    state.shutdown_persist_blocking();
}

#[test]
fn project_deletion_does_not_cleanup_board_before_a_queued_persist_is_durable() {
    let state_root = PersistTestRoot::new("board-cleanup-queued");
    let (base, persist_rx) = test_app_state_with_live_persist_channel();
    let board_store = Arc::new(
        CoordinationBoardStore::open(&state_root.path().join("coordination.sqlite"))
            .expect("board cleanup test store should open"),
    );
    let state = AppState {
        persistence_path: Arc::new(state_root.path().join("termal.sqlite")),
        coordination_board_store: board_store.clone(),
        ..base
    };

    let project_id = create_test_project(&state, state_root.path(), "Queued Delete Project");
    board_store
        .set(&CoordinationBoardSetInput {
            scope_project_id: project_id.clone(),
            key: "status.before-delete".to_owned(),
            value: Some(json!("present")),
            expected_revision: 0,
            author_session_id: "session-before-delete".to_owned(),
            author_name: "Before Delete".to_owned(),
            idempotency_key: "queued-delete-seed".to_owned(),
            state_stamp: None,
        })
        .expect("board fixture should persist");

    state
        .delete_project(&project_id)
        .expect("project deletion should queue primary persistence");

    assert_eq!(
        persist_rx.try_iter().count(),
        2,
        "project creation and deletion should each queue one persist wake"
    );
    assert!(
        state
            .inner
            .lock()
            .expect("state mutex poisoned")
            .pending_coordination_scope_deletions
            .contains(&project_id),
        "cleanup must stay queued until the primary persist worker makes deletion durable"
    );
    assert_eq!(
        board_store
            .get(&project_id, "status.before-delete")
            .expect("board data must survive until queued primary persistence completes")
            .value,
        json!("present")
    );
}

// Pins that legacy Windows `\\?\` verbatim prefixes on a project
// `rootPath` and a session `workdir` are stripped back to their
// canonical form on load. Guards against stale files from older
// TermAl builds resurrecting duplicate or mismatched projects.
#[cfg(windows)]
#[test]
fn persisted_state_normalizes_legacy_local_verbatim_paths() {
    let project_root = TestTempRoot::create("termal-legacy-verbatim-path");
    let normalized_root = normalize_user_facing_path(&fs::canonicalize(&project_root).unwrap())
        .to_string_lossy()
        .into_owned();
    let legacy_root = format!(r"\\?\{normalized_root}");
    let mut inner = StateInner::new();
    let project = inner.create_project(None, normalized_root.clone(), default_local_remote_id());
    inner.create_session(
        Agent::Claude,
        Some("Claude".to_owned()),
        normalized_root.clone(),
        Some(project.id),
        None,
    );
    let mut encoded = persisted_state_value(&inner);
    encoded["projects"][0]["rootPath"] = Value::String(legacy_root.clone());
    encoded["sessions"][0]["session"]["workdir"] = Value::String(legacy_root);

    let loaded = state_inner_from_persisted_value(encoded).expect("persisted state should load");
    assert_eq!(loaded.projects[0].root_path, normalized_root);
    assert_eq!(loaded.sessions[0].session.workdir, normalized_root);
}

// A retired field in stored metadata is inert: loading keeps current layout
// settings intact, and the next save serializes only the current contract.
#[tokio::test]
async fn sqlite_stored_workspace_theme_id_is_ignored_on_load_and_dropped_on_save() {
    let state = test_app_state();
    let path = state.persistence_path.as_path();
    {
        let inner = state.inner.lock().expect("state mutex poisoned");
        persist_state(path, &inner).expect("current SQLite fixture should persist");
    }
    let mut metadata = sqlite_metadata_state_value(path);
    let mut layout = json!({
        "id": "workspace-stored",
        "revision": 7,
        "updatedAt": "2026-04-01 12:00:00",
        "controlPanelSide": "right",
        "themeId": "retired-stored-theme",
        "lightThemeId": "warm-light",
        "darkThemeId": "terminal",
        "themeMode": "dark",
        "styleId": "style-terminal",
        "fontSizePx": 14,
        "editorFontSizePx": 15,
        "densityPercent": 90,
        "workspace": {
            "root": { "type": "pane", "paneId": "pane-a" },
            "panes": [{
                "id": "pane-a",
                "tabs": [],
                "activeTabId": null,
                "activeSessionId": null,
                "viewMode": "session",
                "lastSessionViewMode": "session"
            }],
            "activePaneId": "pane-a",
            "lastContentPaneId": "pane-a",
            "lastViewerPaneId": null
        }
    });
    metadata["workspaceLayouts"] = json!({ "workspace-stored": layout.clone() });
    {
        // Seed the stored field directly: a current typed serializer omits it.
        let connection = rusqlite::Connection::open(path).expect("fixture database should open");
        replace_metadata_units_for_test(&connection, metadata.clone());
    }

    let loaded = load_state(path)
        .expect("stored inert theme field must not prevent real SQLite loading")
        .expect("fixture state should exist");
    assert_eq!(loaded.workspace_layouts.len(), 1);
    assert_eq!(
        sqlite_metadata_state_value(path),
        metadata,
        "loading must not rewrite the stored workspace metadata"
    );
    layout.as_object_mut().unwrap().remove("themeId");
    assert_eq!(
        serde_json::to_value(&loaded.workspace_layouts["workspace-stored"]).unwrap(),
        layout,
        "the current appearance fields and pane arrangement must survive loading"
    );
    *state.inner.lock().expect("state mutex poisoned") = loaded;
    let app = app_router(state.clone());
    let (status, response): (StatusCode, Value) = request_json(
        &app,
        Request::builder()
            .uri("/api/workspaces/workspace-stored")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(response["layout"], layout);

    {
        let inner = state.inner.lock().expect("state mutex poisoned");
        persist_state(path, &inner).expect("loaded workspace should save through SQLite");
    }
    let saved = sqlite_metadata_state_value(path);
    assert_eq!(saved["workspaceLayouts"]["workspace-stored"], layout);
    assert!(
        saved["workspaceLayouts"]["workspace-stored"]
            .get("themeId")
            .is_none()
    );
    let reloaded = load_state(path)
        .expect("saved current layout should reload")
        .expect("saved state should exist");
    assert_eq!(
        serde_json::to_value(&reloaded.workspace_layouts["workspace-stored"]).unwrap(),
        layout
    );
}

// Pins that legacy `\\?\` verbatim prefixes inside workspace layout
// tabs (filesystem `rootPath`, git/debug `workdir`, source `path`,
// diff `filePath`, pane `sourcePath`) are all normalized on load.
// Guards against tab paths drifting out of sync with canonical roots.
#[cfg(windows)]
#[test]
fn persisted_state_normalizes_legacy_workspace_layout_paths() {
    let project_root = TestTempRoot::create("termal-layout-verbatim-path");
    let normalized_root = normalize_user_facing_path(&fs::canonicalize(&project_root).unwrap())
        .to_string_lossy()
        .into_owned();
    let legacy_root = format!(r"\\?\{normalized_root}");
    let normalized_file = format!(r"{normalized_root}\src\main.rs");
    let legacy_file = format!(r"\\?\{normalized_file}");
    let mut inner = StateInner::new();
    inner.workspace_layouts.insert(
        "workspace-1".to_owned(),
        WorkspaceLayoutDocument {
            id: "workspace-1".to_owned(),
            label: None,
            revision: 1,
            updated_at: "2026-04-01 12:00:00".to_owned(),
            control_panel_side: WorkspaceControlPanelSide::Left,
            light_theme_id: None,
            dark_theme_id: None,
            theme_mode: None,
            style_id: None,
            font_size_px: None,
            editor_font_size_px: None,
            density_percent: None,
            workspace: json!({
                "root": {
                    "type": "pane",
                    "paneId": "pane-a"
                },
                "panes": [{
                    "id": "pane-a",
                    "tabs": [
                        {
                            "id": "tab-files",
                            "kind": "filesystem",
                            "rootPath": legacy_root,
                            "originSessionId": serde_json::Value::Null
                        },
                        {
                            "id": "tab-git",
                            "kind": "gitStatus",
                            "workdir": format!(r"\\?\{normalized_root}"),
                            "originSessionId": serde_json::Value::Null
                        },
                        {
                            "id": "tab-debug",
                            "kind": "instructionDebugger",
                            "workdir": format!(r"\\?\{normalized_root}"),
                            "originSessionId": serde_json::Value::Null
                        },
                        {
                            "id": "tab-source",
                            "kind": "source",
                            "path": legacy_file,
                            "originSessionId": serde_json::Value::Null
                        },
                        {
                            "id": "tab-diff",
                            "kind": "diffPreview",
                            "changeType": "edit",
                            "diff": "-before\n+after",
                            "diffMessageId": "message-1",
                            "filePath": format!(r"\\?\{normalized_file}"),
                            "originSessionId": serde_json::Value::Null,
                            "summary": "Updated file"
                        }
                    ],
                    "activeTabId": "tab-files",
                    "activeSessionId": serde_json::Value::Null,
                    "viewMode": "filesystem",
                    "lastSessionViewMode": "session",
                    "sourcePath": format!(r"\\?\{normalized_file}")
                }],
                "activePaneId": "pane-a"
            }),
        },
    );
    let loaded = state_inner_from_persisted_value(persisted_state_value(&inner))
        .expect("persisted state should load");
    let layout = loaded
        .workspace_layouts
        .get("workspace-1")
        .expect("workspace layout should load");
    assert_eq!(
        layout
            .workspace
            .pointer("/panes/0/sourcePath")
            .and_then(Value::as_str),
        Some(normalized_file.as_str())
    );
    assert_eq!(
        layout
            .workspace
            .pointer("/panes/0/tabs/0/rootPath")
            .and_then(Value::as_str),
        Some(normalized_root.as_str())
    );
    assert_eq!(
        layout
            .workspace
            .pointer("/panes/0/tabs/1/workdir")
            .and_then(Value::as_str),
        Some(normalized_root.as_str())
    );
    assert_eq!(
        layout
            .workspace
            .pointer("/panes/0/tabs/2/workdir")
            .and_then(Value::as_str),
        Some(normalized_root.as_str())
    );
    assert_eq!(
        layout
            .workspace
            .pointer("/panes/0/tabs/3/path")
            .and_then(Value::as_str),
        Some(normalized_file.as_str())
    );
    assert_eq!(
        layout
            .workspace
            .pointer("/panes/0/tabs/4/filePath")
            .and_then(Value::as_str),
        Some(normalized_file.as_str())
    );
}

#[cfg(windows)]
#[test]
fn app_state_new_with_paths_normalizes_verbatim_bootstrap_workdirs() {
    home_fixture::run(
        "tests::persist::app_state_new_with_paths_normalizes_verbatim_bootstrap_workdirs",
        |state_root| {
            let project_root = TestTempRoot::create("termal-bootstrap-verbatim");
            let normalized_root =
                normalize_user_facing_path(&fs::canonicalize(&project_root).unwrap())
                    .to_string_lossy()
                    .into_owned();
            let verbatim_root = format!(r"\\?\{normalized_root}");
            let persistence_path = state_root.join("termal.sqlite");
            let orchestrator_templates_path = state_root.join("orchestrators.json");

            let state = AppState::new_with_paths(
                verbatim_root,
                persistence_path,
                orchestrator_templates_path,
            )
            .expect("app state should bootstrap from verbatim default workdir");
            let state = home_fixture::BootState::new(state);

            assert_eq!(state.default_workdir, normalized_root);
            let inner = state.inner.lock().expect("state mutex poisoned");
            assert_eq!(inner.projects.len(), 1);
            assert_eq!(inner.projects[0].root_path, normalized_root);
            for agent in [Agent::Codex, Agent::Claude] {
                let session = inner
                    .sessions
                    .iter()
                    .find(|record| record.session.agent == agent)
                    .expect("bootstrapped live session should exist");
                assert_eq!(session.session.workdir, normalized_root);
                assert_eq!(
                    session.session.project_id.as_deref(),
                    Some(inner.projects[0].id.as_str())
                );
            }
            drop(inner);
            state.shutdown_persist_blocking();
        },
    );
}

#[cfg(windows)]
fn create_windows_file_symlink_or_skip(target: &FsPath, link: &FsPath) -> bool {
    match std::os::windows::fs::symlink_file(target, link) {
        Ok(()) => true,
        Err(err) if err.kind() == std::io::ErrorKind::PermissionDenied => {
            eprintln!("skipping Windows symlink assertion without symlink privilege: {err}");
            false
        }
        Err(err) => panic!("Windows file symlink should be created: {err}"),
    }
}

#[cfg(windows)]
fn create_windows_dir_reparse_point_or_skip(target: &FsPath, link: &FsPath) -> bool {
    match std::os::windows::fs::symlink_dir(target, link) {
        Ok(()) => true,
        Err(err) if err.kind() == std::io::ErrorKind::PermissionDenied => {
            eprintln!(
                "skipping Windows directory reparse-point assertion without symlink privilege: {err}"
            );
            false
        }
        Err(err) => panic!("Windows directory reparse point should be created: {err}"),
    }
}

#[cfg(windows)]
fn assert_windows_state_redirection_rejected(error: anyhow::Error) {
    assert!(
        format!("{error:#}").contains("refusing to follow redirected state path"),
        "{error:#}"
    );
}

#[cfg(windows)]
struct WindowsStatePathMetadataFailures;

#[cfg(windows)]
impl WindowsStatePathMetadataFailures {
    fn install(path: &FsPath, codes: &[i32]) -> Self {
        WINDOWS_STATE_PATH_METADATA_FAILURES.with(|slot| {
            let mut failures = slot.borrow_mut();
            assert!(failures.is_empty());
            failures.extend(codes.iter().map(|code| (path.to_owned(), *code)));
        });
        WINDOWS_STATE_PATH_METADATA_PAUSES.with(|slot| slot.borrow_mut().clear());
        Self
    }
}

#[cfg(windows)]
impl Drop for WindowsStatePathMetadataFailures {
    fn drop(&mut self) {
        WINDOWS_STATE_PATH_METADATA_FAILURES.with(|slot| slot.borrow_mut().clear());
        WINDOWS_STATE_PATH_METADATA_PAUSES.with(|slot| slot.borrow_mut().clear());
    }
}

#[cfg(windows)]
#[test]
fn windows_sqlite_state_redirection_rechecks_transient_sidecar_inspection_denial() {
    let _scope = TestTempRootDirectoryScope::repository_local();
    let root = TestTempRoot::create("termal-windows-sidecar-inspection-denial");
    let db = root.join("termal.sqlite");
    for suffix in ["-wal", "-shm", "-journal"] {
        let sidecar = sqlite_sidecar_path(&db, suffix);
        fs::write(&sidecar, b"sidecar").unwrap();
        // Reproduce the reported metadata error, not an assumed OS cause.
        // A later attempt must inspect the actual remaining file safely.
        for codes in [vec![5], vec![32], vec![5, 32, 5, 32]] {
            let _fault = WindowsStatePathMetadataFailures::install(&sidecar, &codes);
            let result = reject_existing_sqlite_state_path_redirection(&db);
            assert!(
                result.is_ok(),
                "transient {suffix} denial must be reinspected: {result:?}"
            );
            assert_eq!(fs::read(&sidecar).unwrap(), b"sidecar");
            WINDOWS_STATE_PATH_METADATA_FAILURES.with(|slot| assert!(slot.borrow().is_empty()));
        }
    }
}

#[cfg(windows)]
#[test]
fn windows_sqlite_state_redirection_bounds_sidecar_reinspection_and_preserves_typed_error() {
    let _scope = TestTempRootDirectoryScope::repository_local();
    let root = TestTempRoot::create("termal-windows-sidecar-denial-bound");
    let db = root.join("termal.sqlite");
    let sidecar = sqlite_sidecar_path(&db, "-wal");
    let _fault = WindowsStatePathMetadataFailures::install(&sidecar, &[5, 32, 5, 32, 32, 5]);
    let error = reject_existing_sqlite_state_path_redirection(&db).unwrap_err();
    assert_eq!(
        error.downcast_ref::<io::Error>().unwrap().raw_os_error(),
        Some(5)
    );
    assert!(format!("{error:#}").contains(sidecar.to_str().unwrap()));
    WINDOWS_STATE_PATH_METADATA_FAILURES.with(|slot| {
        assert_eq!(slot.borrow().len(), 1, "exactly five metadata attempts");
    });
    WINDOWS_STATE_PATH_METADATA_PAUSES.with(|slot| {
        assert_eq!(
            *slot.borrow(),
            [1, 4, 16, 64].map(Duration::from_millis),
            "fixed bounded backoff, independent of wall-clock scheduling"
        );
    });
}

#[cfg(windows)]
#[test]
fn windows_sqlite_state_redirection_does_not_retry_other_errors_or_non_sidecars() {
    let _scope = TestTempRootDirectoryScope::repository_local();
    let root = TestTempRoot::create("termal-windows-sidecar-denial-scope");
    let db = root.join("termal.sqlite");
    let sidecar = sqlite_sidecar_path(&db, "-wal");
    for (path, codes, expected) in [
        (sidecar.as_path(), vec![87, 5], 87),
        (sidecar.as_path(), vec![5, 87, 5], 87),
        (db.as_path(), vec![5, 5], 5),
        (root.as_ref(), vec![5, 5], 5),
    ] {
        let _fault = WindowsStatePathMetadataFailures::install(path, &codes);
        let error = reject_existing_sqlite_state_path_redirection(&db).unwrap_err();
        assert_eq!(
            error.downcast_ref::<io::Error>().unwrap().raw_os_error(),
            Some(expected)
        );
        WINDOWS_STATE_PATH_METADATA_FAILURES.with(|slot| assert_eq!(slot.borrow().len(), 1));
    }
}

#[cfg(windows)]
#[test]
fn windows_sqlite_state_redirection_reinspects_missing_or_redirected_sidecar_after_denial() {
    let _scope = TestTempRootDirectoryScope::repository_local();
    let root = TestTempRoot::create("termal-windows-sidecar-reinspection");
    let db = root.join("termal.sqlite");
    let sidecar = sqlite_sidecar_path(&db, "-wal");
    {
        let _fault = WindowsStatePathMetadataFailures::install(&sidecar, &[5]);
        reject_existing_sqlite_state_path_redirection(&db).unwrap();
        WINDOWS_STATE_PATH_METADATA_FAILURES.with(|slot| assert!(slot.borrow().is_empty()));
    }
    let target = root.join("target");
    fs::write(&target, b"must not be changed").unwrap();
    if create_windows_file_symlink_or_skip(&target, &sidecar) {
        let _fault = WindowsStatePathMetadataFailures::install(&sidecar, &[5]);
        let error = reject_existing_sqlite_state_path_redirection(&db).unwrap_err();
        assert_windows_state_redirection_rejected(error);
        assert_eq!(fs::read(&target).unwrap(), b"must not be changed");
    }
}

#[cfg(windows)]
#[test]
fn windows_sqlite_state_redirection_rejects_main_database_link() {
    let state_root = TestTempRoot::create("termal-windows-main-redirection");
    let db = state_root.join("termal.sqlite");
    let main_target = state_root.join("main-target.sqlite");

    fs::write(&main_target, b"target").expect("main target should write");
    if create_windows_file_symlink_or_skip(&main_target, &db) {
        let main_error = reject_existing_sqlite_state_path_redirection(&db)
            .expect_err("main sqlite symlink should be rejected");
        assert_windows_state_redirection_rejected(main_error);
    }
}

#[cfg(windows)]
#[test]
fn windows_sqlite_state_redirection_rejects_directory_junction() {
    let _scope = TestTempRootDirectoryScope::repository_local();
    let root = TestTempRoot::create("termal-windows-dir-junction");
    let target_dir = root.join("real-state-dir");
    let junction_dir = root.join("redirected-state-dir");
    fs::create_dir_all(&target_dir).unwrap();

    // Regular directory and database file pass without redirection error.
    let regular_db = target_dir.join("termal.sqlite");
    fs::write(&regular_db, b"sqlite-placeholder").unwrap();
    reject_existing_sqlite_state_path_redirection(&regular_db).unwrap();

    // NTFS directory junctions (`mklink /J`) work without administrator rights
    // and must be rejected via `FILE_ATTRIBUTE_REPARSE_POINT`.
    let status = std::process::Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .arg(&junction_dir)
        .arg(&target_dir)
        .output()
        .expect("mklink /J should run");
    assert!(
        status.status.success(),
        "mklink /J failed: {}",
        String::from_utf8_lossy(&status.stderr)
    );
    let redirected_db = junction_dir.join("termal.sqlite");
    let error = reject_existing_sqlite_state_path_redirection(&redirected_db)
        .expect_err("junction state directory must be rejected");
    assert_windows_state_redirection_rejected(error);
    fs::remove_dir(&junction_dir).expect("remove test junction before temp root cleanup");
}

#[cfg(windows)]
#[test]
fn windows_sqlite_state_redirection_rejects_sidecar_link_independently() {
    let state_root = TestTempRoot::create("termal-windows-sidecar-redirection");
    let db = state_root.join("termal.sqlite");
    let wal_target = state_root.join("wal-target");

    fs::write(&wal_target, b"wal").expect("wal target should write");
    let wal_link = sqlite_sidecar_path(&db, "-wal");
    if create_windows_file_symlink_or_skip(&wal_target, &wal_link) {
        let wal_error = reject_existing_sqlite_state_path_redirection(&db)
            .expect_err("sqlite sidecar symlink should be rejected");
        assert_windows_state_redirection_rejected(wal_error);
    }
}

#[cfg(windows)]
#[test]
fn windows_sqlite_state_redirection_rejects_termal_directory_reparse_point_independently() {
    let state_root = TestTempRoot::create("termal-windows-dir-redirection");
    let redirected_target = state_root.join("redirected-termal-target");
    let termal_dir = state_root.join(".termal");

    fs::create_dir_all(&redirected_target).expect("redirected target should exist");
    if create_windows_dir_reparse_point_or_skip(&redirected_target, &termal_dir) {
        let directory_error =
            reject_existing_sqlite_state_path_redirection(&termal_dir.join("termal.sqlite"))
                .expect_err(".termal directory reparse point should be rejected");
        assert_windows_state_redirection_rejected(directory_error);
    }
}

// Tests that persisted state preserves significant local path spaces.
#[cfg(not(windows))]
#[test]
fn persisted_state_preserves_significant_local_path_spaces() {
    // The trailing space is the point of this root, so it is named here and
    // only its removal is guarded; a simple prefix cannot carry the space.
    let project_root = TestTempRoot::own(
        test_temp_dir().join(format!("termal-significant-path-space-{} ", Uuid::new_v4())),
    );
    fs::create_dir_all(&project_root).expect("project root should exist");
    let normalized_root = normalize_user_facing_path(&fs::canonicalize(&project_root).unwrap())
        .to_string_lossy()
        .into_owned();
    let state_root = TestTempRoot::create("termal-significant-path-space-state");
    let path = state_root.join("termal.sqlite");

    assert!(normalized_root.ends_with(' '));

    let mut inner = StateInner::new();
    let project = inner.create_project(None, normalized_root.clone(), default_local_remote_id());
    inner.create_session(
        Agent::Claude,
        Some("Claude".to_owned()),
        normalized_root.clone(),
        Some(project.id),
        None,
    );
    persist_state(&path, &inner).expect("persisted state should be written");

    let loaded = load_state(&path)
        .expect("persisted state should load")
        .expect("persisted state should exist");
    assert_eq!(loaded.projects[0].root_path, normalized_root);
    assert_eq!(loaded.sessions[0].session.workdir, normalized_root);
}

// Pins that stripping the top-level `projects` field causes
// `load_state` to fail with `missing field `projects``. Guards
// against sessions reloading against an empty project list and
// silently losing their project associations.
#[test]
fn persisted_state_requires_projects() {
    let mut inner = StateInner::new();
    inner.create_session(
        Agent::Codex,
        Some("Migrated".to_owned()),
        "/tmp".to_owned(),
        None,
        None,
    );

    let err_text = persisted_state_load_error_after_mutation(inner, |encoded| {
        encoded
            .as_object_mut()
            .expect("persisted state should be an object")
            .remove("projects");
    });

    assert!(
        err_text.contains("missing field `projects`"),
        "unexpected load_state error: {err_text}"
    );
}

// Pins that stripping `remoteId` from a project entry causes
// `load_state` to fail with `missing field `remoteId``. Guards
// against projects reloading without a remote binding and being
// silently re-homed onto the default local remote.
#[test]
fn persisted_state_requires_project_remote_id() {
    let mut inner = StateInner::new();
    inner.create_project(None, "/tmp".to_owned(), default_local_remote_id());

    let err_text = persisted_state_load_error_after_mutation(inner, |encoded| {
        encoded["projects"]
            .as_array_mut()
            .expect("persisted projects should be an array")[0]
            .as_object_mut()
            .expect("persisted project should be an object")
            .remove("remoteId");
    });

    assert!(
        err_text.contains("missing field `remoteId`"),
        "unexpected load_state error: {err_text}"
    );
}

#[test]
fn persisted_state_rejects_duplicate_project_ids() {
    let mut inner = StateInner::new();
    let project = inner.create_project(
        None,
        "/tmp/first-project".to_owned(),
        default_local_remote_id(),
    );
    let err_text = persisted_state_load_error_after_mutation(inner, |encoded| {
        let projects = encoded["projects"]
            .as_array_mut()
            .expect("projects should be an array");
        let mut duplicate = projects[0].clone();
        duplicate["name"] = json!("Different project with the same id");
        duplicate["rootPath"] = json!("/tmp/second-project");
        projects.push(duplicate);
    });
    assert!(
        err_text.contains(&format!("duplicate persisted project id `{}`", project.id)),
        "{err_text}"
    );
}

#[test]
fn sqlite_load_rejects_duplicate_project_ids_even_without_sessions() {
    let root = TestTempRoot::create("termal-duplicate-project-ids");
    let path = root.database_path();
    let mut inner = StateInner::new();
    let project = inner.create_project(
        None,
        root.path().to_string_lossy().into_owned(),
        default_local_remote_id(),
    );
    inner.projects.push(project.clone());
    persist_state(&path, &inner).expect("seed duplicate ids in the metadata row");
    let error = match load_state(&path) {
        Ok(_) => panic!("duplicate ids must abort boot before project lookup can be ambiguous"),
        Err(error) => error,
    };
    assert!(
        format!("{error:#}").contains(&format!("duplicate persisted project id `{}`", project.id))
    );
}

// Pins that injecting two remotes sharing the same `id` fails load
// with a `duplicate remote id` validation error. Guards against the
// remote registry accepting ambiguous ids that would let sessions
// silently resolve to the wrong transport.
#[test]
fn persisted_state_requires_valid_remotes() {
    let inner = StateInner::new();

    let err_text = persisted_state_load_error_after_mutation(inner, |encoded| {
        encoded["preferences"]["remotes"] = json!([
            {
                "id": "local",
                "name": "Local",
                "transport": "local",
                "enabled": true
            },
            {
                "id": "ssh-1",
                "name": "pop-os",
                "transport": "ssh",
                "enabled": true,
                "host": "pop-os.local",
                "port": 22,
                "user": "greg"
            },
            {
                "id": "ssh-1",
                "name": "backup",
                "transport": "ssh",
                "enabled": true,
                "host": "backup.local",
                "port": 22,
                "user": "greg"
            }
        ]);
    });

    assert!(
        err_text.contains("failed to validate state from")
            && err_text.contains("duplicate remote id `ssh-1`"),
        "unexpected load_state error: {err_text}"
    );
}

// Pins that stripping `cursorMode` from a Cursor session fails load
// with a `missing cursorMode` validation error. Guards against
// Cursor sessions reloading with an ambiguous tool mode and
// executing under the wrong approval posture.
#[test]
fn persisted_state_requires_cursor_mode() {
    let mut inner = StateInner::new();
    inner.create_session(
        Agent::Cursor,
        Some("Cursor".to_owned()),
        "/tmp".to_owned(),
        None,
        None,
    );

    let err_text = persisted_state_load_error_after_mutation(inner, |encoded| {
        let session = encoded["sessions"]
            .as_array_mut()
            .expect("persisted sessions should be an array")[0]["session"]
            .as_object_mut()
            .expect("persisted session should be an object");
        session.remove("cursorMode");
    });

    assert!(
        err_text.contains("failed to validate state from")
            && err_text.contains("missing cursorMode"),
        "unexpected load_state error: {err_text}"
    );
}

// Pins that stripping `claudeApprovalMode` and `claudeEffort` from
// a Claude session fails load with `missing claudeApprovalMode`.
// Guards against Claude sessions losing their approval posture and
// silently reloading with default permissiveness.
#[test]
fn persisted_state_requires_claude_settings() {
    let mut inner = StateInner::new();
    inner.create_session(
        Agent::Claude,
        Some("Claude".to_owned()),
        "/tmp".to_owned(),
        None,
        None,
    );

    let err_text = persisted_state_load_error_after_mutation(inner, |encoded| {
        let session = encoded["sessions"]
            .as_array_mut()
            .expect("persisted sessions should be an array")[0]["session"]
            .as_object_mut()
            .expect("persisted session should be an object");
        session.remove("claudeApprovalMode");
        session.remove("claudeEffort");
    });

    assert!(
        err_text.contains("failed to validate state from")
            && err_text.contains("missing claudeApprovalMode"),
        "unexpected load_state error: {err_text}"
    );
}

// Pins that stripping `geminiApprovalMode` from a Gemini session
// fails load with `missing geminiApprovalMode`. Guards against
// Gemini sessions reloading with an unspecified approval mode and
// running with a different tool posture than the user configured.
#[test]
fn persisted_state_requires_gemini_approval_mode() {
    let mut inner = StateInner::new();
    inner.create_session(
        Agent::Gemini,
        Some("Gemini".to_owned()),
        "/tmp".to_owned(),
        None,
        None,
    );

    let err_text = persisted_state_load_error_after_mutation(inner, |encoded| {
        let session = encoded["sessions"]
            .as_array_mut()
            .expect("persisted sessions should be an array")[0]["session"]
            .as_object_mut()
            .expect("persisted session should be an object");
        session.remove("geminiApprovalMode");
    });

    assert!(
        err_text.contains("failed to validate state from")
            && err_text.contains("missing geminiApprovalMode"),
        "unexpected load_state error: {err_text}"
    );
}

// Pins that stripping the explicit OpenCode model/mode authority from an
// OpenCode session fails load. Guards against a persisted explicit choice
// silently reloading as agent-authoritative Auto after restart.
#[test]
fn persisted_state_requires_opencode_settings() {
    let mut inner = StateInner::new();
    inner.create_session(
        Agent::OpenCode,
        Some("OpenCode".to_owned()),
        "/tmp".to_owned(),
        None,
        None,
    );

    let err_text = persisted_state_load_error_after_mutation(inner, |encoded| {
        let session = encoded["sessions"]
            .as_array_mut()
            .expect("persisted sessions should be an array")[0]["session"]
            .as_object_mut()
            .expect("persisted session should be an object");
        session.remove("opencodeModel");
        session.remove("opencodeMode");
    });

    assert!(
        err_text.contains("failed to validate state from")
            && err_text.contains("missing opencodeModel"),
        "unexpected load_state error: {err_text}"
    );
}

#[test]
fn sqlite_optional_opencode_effort_stays_absent_while_consumer_uses_auto() {
    let state_root = PersistTestRoot::new("opencode-optional-effort");
    let path = state_root.path().join("termal.sqlite");
    let mut inner = StateInner::new();
    let session_id = inner
        .create_session(
            Agent::OpenCode,
            Some("OpenCode".to_owned()),
            "/tmp".to_owned(),
            None,
            None,
        )
        .session
        .id;
    let index = inner.find_session_index(&session_id).unwrap();
    inner.sessions[index].session.opencode_effort = None;
    persist_state(&path, &inner).expect("OpenCode fixture should persist");
    let before = sqlite_row_json(&path, "sessions", &session_id).unwrap();
    let encoded: Value = serde_json::from_str(&before).unwrap();
    assert!(encoded["session"].get("opencodeEffort").is_none());

    let loaded = load_state(&path)
        .expect("current optional effort should load")
        .expect("state should exist");
    let loaded_index = loaded.find_session_index(&session_id).unwrap();
    assert_eq!(loaded.sessions[loaded_index].session.opencode_effort, None);
    assert_eq!(
        sqlite_row_json(&path, "sessions", &session_id).unwrap(),
        before
    );

    // Exercise the actual runtime-config consumer, not a test-side default.
    let state = test_app_state();
    *state.inner.lock().expect("state mutex poisoned") = loaded;
    assert_eq!(
        state
            .opencode_config_snapshot(&session_id)
            .unwrap()
            .effort_selection,
        OPENCODE_CONFIG_AUTO
    );
    let loaded = state.inner.lock().expect("state mutex poisoned");
    assert_eq!(loaded.sessions[loaded_index].session.opencode_effort, None);
    persist_state(&path, &loaded).expect("unchanged optional selection should persist");
    let saved: Value =
        serde_json::from_str(&sqlite_row_json(&path, "sessions", &session_id).unwrap()).unwrap();
    assert!(saved["session"].get("opencodeEffort").is_none());
}

#[test]
fn persisted_state_rejects_unbounded_opencode_effective_values() {
    let mut inner = StateInner::new();
    inner.create_session(
        Agent::OpenCode,
        Some("OpenCode".to_owned()),
        "/tmp".to_owned(),
        None,
        None,
    );
    let invalid_model = persisted_state_load_error_after_mutation(inner, |encoded| {
        encoded["sessions"]
            .as_array_mut()
            .expect("persisted sessions should be an array")[0]["session"]["model"] =
            json!("malicious\nmodel");
    });
    assert!(
        invalid_model.contains("OpenCode model cannot contain control characters"),
        "unexpected load_state error: {invalid_model}"
    );

    let mut inner = StateInner::new();
    inner.create_session(
        Agent::OpenCode,
        Some("OpenCode".to_owned()),
        "/tmp".to_owned(),
        None,
        None,
    );
    let invalid_effort = persisted_state_load_error_after_mutation(inner, |encoded| {
        encoded["sessions"]
            .as_array_mut()
            .expect("persisted sessions should be an array")[0]["session"]["opencodeCurrentEffort"] =
            json!("high\u{7}");
    });
    assert!(
        invalid_effort.contains("OpenCode reasoning variant cannot contain control characters"),
        "unexpected load_state error: {invalid_effort}"
    );

    let mut inner = StateInner::new();
    inner.create_session(
        Agent::OpenCode,
        Some("OpenCode".to_owned()),
        "/tmp".to_owned(),
        None,
        None,
    );
    let invalid_mode = persisted_state_load_error_after_mutation(inner, |encoded| {
        encoded["sessions"]
            .as_array_mut()
            .expect("persisted sessions should be an array")[0]["session"]["opencodeCurrentMode"] =
            json!("build\u{7}");
    });
    assert!(
        invalid_mode.contains("OpenCode mode cannot contain control characters"),
        "unexpected load_state error: {invalid_mode}"
    );
}

// Pins that stripping `approvalPolicy`, `reasoningEffort`, and
// `sandboxMode` from a Codex session fails load with `missing
// approvalPolicy`. Guards against Codex sessions reloading without
// the prompt-control triplet that gates each new turn.
#[test]
fn persisted_state_requires_codex_prompt_fields() {
    let mut inner = StateInner::new();
    inner.create_session(
        Agent::Codex,
        Some("Codex".to_owned()),
        "/tmp".to_owned(),
        None,
        None,
    );

    let err_text = persisted_state_load_error_after_mutation(inner, |encoded| {
        let session = encoded["sessions"]
            .as_array_mut()
            .expect("persisted sessions should be an array")[0]["session"]
            .as_object_mut()
            .expect("persisted session should be an object");
        session.remove("approvalPolicy");
        session.remove("reasoningEffort");
        session.remove("sandboxMode");
    });

    assert!(
        err_text.contains("failed to validate state from")
            && err_text.contains("missing approvalPolicy"),
        "unexpected load_state error: {err_text}"
    );
}

#[test]
fn persisted_state_round_trips_codex_fast_mode_and_compact_false() {
    let mut inner = StateInner::new();
    let record = inner.create_session(
        Agent::Codex,
        Some("Fast Codex".to_owned()),
        "/tmp".to_owned(),
        None,
        Some("gpt-5.5".to_owned()),
    );
    let session_id = record.session.id;
    let index = inner
        .find_session_index(&session_id)
        .expect("Codex session should exist");
    inner.sessions[index].session.codex_fast_mode = true;

    let encoded = persisted_state_value(&inner);
    assert_eq!(encoded["sessions"][0]["session"]["codexFastMode"], true);
    let loaded = state_inner_from_persisted_value(encoded.clone())
        .expect("Fast-mode state should round trip");
    assert!(loaded.sessions[0].session.codex_fast_mode);

    // False is omitted by the current serializer, not an older row shape.
    inner.sessions[index].session.codex_fast_mode = false;
    let compact = persisted_state_value(&inner);
    assert!(
        compact["sessions"][0]["session"]
            .get("codexFastMode")
            .is_none()
    );
    let loaded =
        state_inner_from_persisted_value(compact).expect("compact false should round trip");
    assert!(!loaded.sessions[0].session.codex_fast_mode);
}

// Pins that a Codex session carrying an `externalSessionId` (a live
// thread) fails load when `codexThreadState` is stripped, with
// `missing codexThreadState`. Guards against a live thread coming
// back attached but with no resume state for the orchestrator.
#[test]
fn persisted_state_requires_codex_thread_state_for_live_threads() {
    let mut inner = StateInner::new();
    inner.create_session(
        Agent::Codex,
        Some("Codex".to_owned()),
        "/tmp".to_owned(),
        None,
        None,
    );

    let err_text = persisted_state_load_error_after_mutation(inner, |encoded| {
        let entry = encoded["sessions"]
            .as_array_mut()
            .expect("persisted sessions should be an array")[0]
            .as_object_mut()
            .expect("persisted session record should be an object");
        entry.insert(
            "externalSessionId".to_owned(),
            Value::String("thread-live".to_owned()),
        );
        let session = entry["session"]
            .as_object_mut()
            .expect("persisted session should be an object");
        session.insert(
            "externalSessionId".to_owned(),
            Value::String("thread-live".to_owned()),
        );
        session.remove("codexThreadState");
    });

    assert!(
        err_text.contains("failed to validate state from")
            && err_text.contains("missing codexThreadState"),
        "unexpected load_state error: {err_text}"
    );
}

// Pins that stripping `source` from a persisted queued prompt fails
// load with `missing field `source``. Guards against queued prompts
// reloading with an unknown origin (user vs orchestrator) and being
// routed or billed against the wrong caller on resume.
#[test]
fn persisted_state_requires_queued_prompt_source() {
    let mut inner = StateInner::new();
    let record = inner.create_session(
        Agent::Codex,
        Some("Queued".to_owned()),
        "/tmp".to_owned(),
        None,
        None,
    );
    let session_id = record.session.id.clone();
    let index = inner
        .find_session_index(&session_id)
        .expect("session should exist");
    queue_prompt_on_record(
        &mut inner.sessions[index],
        PendingPrompt {
            engram_interrupted: false,
            is_engram_retained: false,
            attachments: Vec::new(),
            id: "queued-prompt-1".to_owned(),
            timestamp: stamp_now(),
            text: "queued prompt".to_owned(),
            expanded_text: None,
            source: None,
        },
        Vec::new(),
    );
    let mut encoded = persisted_state_value(&inner);
    let sessions = encoded["sessions"]
        .as_array_mut()
        .expect("persisted sessions should be an array");
    let queued_prompts = sessions[0]["queuedPrompts"]
        .as_array_mut()
        .expect("persisted queued prompts should be an array");
    queued_prompts[0]
        .as_object_mut()
        .expect("queued prompt should be an object")
        .remove("source");

    let err = match state_inner_from_persisted_value(encoded) {
        Ok(_) => panic!("persisted state without queued prompt source should fail"),
        Err(err) => err,
    };
    let err_text = format!("{err:#}");
    assert!(
        err_text.contains("missing field `source`"),
        "unexpected load_state error: {err_text}"
    );
}

#[test]
fn persisted_state_omits_runtime_session_mutation_stamp_on_save() {
    let mut inner = StateInner::new();
    let record = inner.create_session(
        Agent::Claude,
        Some("Stamped".to_owned()),
        "/tmp".to_owned(),
        None,
        None,
    );
    let session_id = record.session.id.clone();
    let index = inner
        .find_session_index(&session_id)
        .expect("session should exist");
    inner.sessions[index].mutation_stamp = 99;
    inner.sessions[index].session.session_mutation_stamp = Some(99);

    let encoded = persisted_state_value(&inner);
    {
        let persisted_session = encoded["sessions"][0]["session"]
            .as_object()
            .expect("persisted session should be an object");
        assert!(
            !persisted_session.contains_key("sessionMutationStamp"),
            "runtime mutation stamps must not be serialized into persisted sessions"
        );
    }
}

#[test]
fn persisted_state_clears_runtime_session_mutation_stamp_on_load() {
    let mut inner = StateInner::new();
    inner.create_session(
        Agent::Claude,
        Some("Stamped".to_owned()),
        "/tmp".to_owned(),
        None,
        None,
    );
    let mut encoded = persisted_state_value(&inner);
    encoded["sessions"][0]["session"]
        .as_object_mut()
        .expect("persisted session should be an object")
        .insert("sessionMutationStamp".to_owned(), Value::from(99));

    let loaded = state_inner_from_persisted_value(encoded).expect("persisted state should load");
    assert_eq!(loaded.sessions[0].session.session_mutation_stamp, None);
}

#[test]
fn persisted_state_round_trips_conversation_markers() {
    let mut inner = StateInner::new();
    let record = inner.create_session(
        Agent::Codex,
        Some("Marked".to_owned()),
        "/tmp".to_owned(),
        None,
        None,
    );
    let session_id = record.session.id.clone();
    let index = inner
        .find_session_index(&session_id)
        .expect("session should exist");
    inner.sessions[index]
        .session
        .markers
        .push(ConversationMarker {
            id: "marker-1".to_owned(),
            session_id: session_id.clone(),
            kind: ConversationMarkerKind::Decision,
            name: "Use the overview rail".to_owned(),
            body: Some("User accepted the overview-map direction.".to_owned()),
            color: "#3b82f6".to_owned(),
            message_id: "message-1".to_owned(),
            message_index_hint: 0,
            end_message_id: Some("message-3".to_owned()),
            end_message_index_hint: Some(2),
            created_at: "2026-05-01 10:00:00".to_owned(),
            updated_at: "2026-05-01 10:05:00".to_owned(),
            created_by: ConversationMarkerAuthor::User,
        });

    let encoded = persisted_state_value(&inner);
    assert_eq!(
        encoded["sessions"][0]["session"]["markers"][0]["name"],
        Value::String("Use the overview rail".to_owned())
    );

    let loaded = state_inner_from_persisted_value(encoded).expect("persisted state should load");
    let markers = &loaded.sessions[0].session.markers;
    assert_eq!(markers.len(), 1);
    assert_eq!(markers[0].id, "marker-1");
    assert_eq!(markers[0].session_id, session_id);
    assert_eq!(markers[0].kind, ConversationMarkerKind::Decision);
    assert_eq!(markers[0].created_by, ConversationMarkerAuthor::User);
    assert_eq!(markers[0].end_message_id.as_deref(), Some("message-3"));
}

#[test]
fn persisted_state_defaults_missing_conversation_markers() {
    let mut inner = StateInner::new();
    inner.create_session(
        Agent::Claude,
        Some("No Markers".to_owned()),
        "/tmp".to_owned(),
        None,
        None,
    );
    let mut encoded = persisted_state_value(&inner);
    encoded["sessions"][0]["session"]
        .as_object_mut()
        .expect("persisted session should be an object")
        .remove("markers");

    let loaded = state_inner_from_persisted_value(encoded).expect("persisted state should load");
    assert!(loaded.sessions[0].session.markers.is_empty());
}

#[test]
fn persisted_state_maps_unknown_conversation_marker_kind_to_custom() {
    let mut inner = StateInner::new();
    let record = inner.create_session(
        Agent::Codex,
        Some("Marked".to_owned()),
        "/tmp".to_owned(),
        None,
        None,
    );
    let session_id = record.session.id.clone();
    let index = inner
        .find_session_index(&session_id)
        .expect("session should exist");
    inner.sessions[index]
        .session
        .markers
        .push(ConversationMarker {
            id: "marker-legacy".to_owned(),
            session_id,
            kind: ConversationMarkerKind::Custom,
            name: "Legacy marker".to_owned(),
            body: None,
            color: "#94a3b8".to_owned(),
            message_id: "message-1".to_owned(),
            message_index_hint: 0,
            end_message_id: None,
            end_message_index_hint: None,
            created_at: "2026-05-01 10:00:00".to_owned(),
            updated_at: "2026-05-01 10:00:00".to_owned(),
            created_by: ConversationMarkerAuthor::System,
        });
    let mut encoded = persisted_state_value(&inner);
    encoded["sessions"][0]["session"]["markers"][0]["kind"] =
        Value::String("obsoleteKind".to_owned());

    let loaded = state_inner_from_persisted_value(encoded).expect("persisted state should load");
    assert_eq!(
        loaded.sessions[0].session.markers[0].kind,
        ConversationMarkerKind::Custom
    );
}

// Builds an `AppState` like `test_app_state` but with a LIVE
// persist channel receiver so the caller can observe
// `PersistRequest` signals. The default `test_app_state` drops
// the receiver on construction so every `persist_tx.send(...)`
// returns `Err(Disconnected)` and tests automatically take the
// synchronous SQLite fallback path, which hides whether a code path
// correctly routes async.
fn test_app_state_with_live_persist_channel() -> (AppState, mpsc::Receiver<PersistRequest>) {
    let (persist_tx, persist_rx) = mpsc::channel::<PersistRequest>();
    let test_temp_root = Arc::new(TestTempRoot::create("termal-test-state"));
    let default_workdir = test_temp_root.path().to_string_lossy().into_owned();
    let persistence_path = test_temp_root.path().join("termal.sqlite");
    let mailbox_store = Arc::new(MailboxStore::disabled_for_tests());
    // Same fd-cascade rule as the mailbox store: retained test AppStates must
    // not hold real SQLite connections.
    let coordination_board_store = Arc::new(CoordinationBoardStore::disabled_for_tests());
    let persist_observer = Arc::new(PersistObserver::default());
    let mut inner = StateInner::new();
    persist_observer.attach_state_inner(&mut inner);
    let delegation_inventory_ready = Arc::new(std::sync::atomic::AtomicBool::new(
        inner.delegation_inventory_complete(),
    ));
    let state = AppState {
        server_instance_id: Uuid::new_v4().to_string(),
        federation_peer_handles: FederationPeerHandles::default(),
        host_utilization: Arc::new(host::utilization::Cache::default()),
        federation_executor_wake_signal: Arc::new(FederationExecutorWakeSignal::default()),
        test_run_phase_traces: TestRunPhaseTraces::default(),
        default_workdir: default_workdir.clone(),
        local_http_base_url: Arc::new(Mutex::new(None)),
        persistence_path: Arc::new(persistence_path),
        mailbox_store,
        coordination_board_store,
        orchestrator_templates_path: Arc::new(test_temp_root.path().join("orchestrators.json")),
        orchestrator_templates_lock: Arc::new(Mutex::new(())),
        engram_carried_poll_lock: Arc::new(Mutex::new(())),
        runtime_retry_slots: RuntimeRetrySlots::default(),
        state_broadcast_senders: StateBroadcastSenders {
            stream_events: broadcast::channel(16).0,
            native_stream_events: broadcast::channel(16).0,
            legacy_state_subscribers: Arc::default(),
            native_only_subscribers: Arc::default(),
            full_state_request_generation: Arc::default(),
            diff_counters: Arc::default(),
            state_events: broadcast::channel(16).0,
            delta_events: broadcast::channel(16).0,
            state_diff_events: broadcast::channel(16).0,
        },
        file_events: broadcast::channel(16).0,
        file_events_revision: Arc::new(AtomicU64::new(0)),
        persist_tx,
        persist_observer,
        // Live persist channel for the test; the worker thread is not
        // spawned by this constructor, so there's no JoinHandle to track.
        persist_thread_handle: Arc::new(Mutex::new(None)),
        persist_worker_alive: Arc::new(std::sync::atomic::AtomicBool::new(true)),
        shutdown_signal_tx: Arc::new(tokio::sync::watch::channel(false).0),
        runtime_observation_lifetime: Arc::new(EngramRuntimeObservationLifetime::default()),
        persist_settlement_lifetime: Arc::new(PersistSettlementLifetime::default()),
        capture_lifetime: Arc::new(CaptureLifetime::with_test_root(Some(
            test_temp_root.clone(),
        ))),
        state_broadcast_mailbox: None,
        state_broadcast_worker: None,
        telegram_relay_runtime: Arc::new(Mutex::new(TelegramRelayRuntime::default())),
        shared_codex_runtime: Arc::new(Mutex::new(None)),
        shared_codex_read_only_runtime: Arc::new(Mutex::new(None)),
        shared_codex_workspace_write_runtime: Arc::new(Mutex::new(None)),
        owned_codex_servers: OwnedCodexServerRegistry::default(),
        codex_account: Arc::default(),
        codex_token_usage: Arc::default(),
        shared_codex_exit_claims: Arc::new(Mutex::new(HashSet::new())),
        agent_runtime_spawning_enabled: false,
        test_acp_runtime_overrides: Arc::new(Mutex::new(Vec::new())),
        test_agent_setup_failures: Arc::new(Mutex::new(Vec::new())),
        test_federation_durability_clock: EngramBudgetClock::Real,
        agent_readiness_cache: Arc::new(RwLock::new(fresh_agent_readiness_cache(&default_workdir))),
        agent_readiness_refresh_lock: Arc::new(Mutex::new(())),
        remote_registry: test_remote_registry(),
        remote_sse_fallback_resynced_revision: Arc::new(Mutex::new(HashMap::new())),
        remote_delta_replay_cache: Arc::new(Mutex::new(RemoteDeltaReplayCache::default())),
        remote_delta_hydrations_in_flight: Arc::new(Mutex::new(HashSet::new())),
        remote_lifecycle_actions_in_flight: Arc::new(Mutex::new(HashSet::new())),
        terminal_local_command_semaphore: Arc::new(tokio::sync::Semaphore::new(
            TERMINAL_LOCAL_COMMAND_CONCURRENCY_LIMIT,
        )),
        terminal_remote_command_semaphore: Arc::new(tokio::sync::Semaphore::new(
            TERMINAL_REMOTE_COMMAND_CONCURRENCY_LIMIT,
        )),
        acceptance_evaluation_submit_permits: Arc::new(tokio::sync::Semaphore::new(
            ACCEPTANCE_EVALUATION_SUBMIT_CONCURRENCY,
        )),
        stopping_orchestrator_ids: Arc::new(Mutex::new(HashSet::new())),
        stopping_orchestrator_session_ids: Arc::new(Mutex::new(HashMap::new())),
        delegation_inventory_ready,
        inner: Arc::new(StateMutex::new(inner)),
        test_temp_root: Some(test_temp_root),
    };
    (state, persist_rx)
}

#[test]
fn persist_worker_retry_state_doubles_and_resets_backoff() {
    let mut retry_state = PersistWorkerRetryState::default();

    let failure: Result<()> = Err(anyhow!("injected persist failure"));
    retry_state.record_result(&failure);
    assert!(retry_state.retry_after_failure);
    assert_eq!(
        retry_state.retry_delay,
        PERSIST_RETRY_SEED_DELAY * 2,
        "first failure should arm the first retry wait"
    );

    retry_state.record_result(&Ok(()));
    assert!(!retry_state.retry_after_failure);
    assert_eq!(
        retry_state.retry_delay, PERSIST_RETRY_SEED_DELAY,
        "successful retry should reset the next failure to the baseline backoff"
    );
}

#[test]
fn persist_worker_shutdown_waits_for_primary_durability_but_can_defer_cleanup() {
    let mut retry_state = PersistWorkerRetryState::default();

    let failure: Result<()> = Err(anyhow!("injected shutdown persist failure"));
    retry_state.record_result(&failure);
    assert!(
        !retry_state.should_exit_after_tick(true),
        "shutdown should keep retrying after a failed final persist tick"
    );
    assert!(
        !retry_state.should_exit_after_tick(false),
        "non-shutdown ticks should never exit the worker"
    );

    retry_state.record_result(&Ok(()));
    assert!(
        retry_state.should_exit_after_tick(true),
        "shutdown should exit once durability is confirmed"
    );
}

#[test]
fn persist_worker_shutdown_intent_survives_failed_write_until_retry_succeeds() {
    let mut retry_state = PersistWorkerRetryState::default();
    let mut fences = PersistFenceBatch::default();

    let failure: Result<()> = Err(anyhow!("injected transient shutdown persist failure"));
    assert!(
        !retry_state.finish_fenced_tick(&failure, true, &mut fences),
        "failed write on shutdown tick must keep the worker alive for durability retry"
    );
    assert!(
        !retry_state.finish_fenced_tick(&failure, false, &mut fences),
        "a second failed retry must still keep the worker alive"
    );
    assert!(
        retry_state.finish_fenced_tick(&Ok(()), false, &mut fences),
        "once the retry write succeeds, latched shutdown intent must exit without a second Shutdown signal"
    );
}

#[test]
fn graceful_shutdown_retries_failed_primary_write_and_exits_after_retry_succeeds() {
    let project_root = TestTempRoot::create("termal-shutdown-retry-root");
    let state_root = TestTempRoot::create("termal-shutdown-retry-state");
    let persistence_path = state_root.join("termal.sqlite");
    let orchestrator_templates_path = state_root.join("orchestrators.json");
    let setup_preview = "setup-committed-before-shutdown";
    let target_preview = "final-mutation-across-shutdown-retry";

    let fail_once = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let (setup_tx, setup_rx) = mpsc::channel();
    let (failed_tx, failed_rx) = mpsc::channel();
    let (retried_tx, retried_rx) = mpsc::channel();
    let fail_once_for_hook = Arc::clone(&fail_once);
    TEST_BOOT_PERSIST_WRITE_HOOK.with(|slot| {
        *slot.borrow_mut() = Some(Box::new(move |delta, shutdown_requested| {
            if delta
                .changed_sessions
                .iter()
                .any(|record| record.session.preview == setup_preview)
            {
                let _ = setup_tx.send(());
            }
            let carries_final_mutation = delta
                .changed_sessions
                .iter()
                .any(|record| record.session.preview == target_preview);
            if carries_final_mutation {
                assert!(
                    shutdown_requested,
                    "first failure and retry must execute only after PersistRequest::Shutdown is observed"
                );
                if fail_once_for_hook.swap(false, Ordering::AcqRel) {
                    let _ = failed_tx.send(());
                    return Err(anyhow!(
                        "injected transient primary write failure during shutdown"
                    ));
                }
                let _ = retried_tx.send(());
            }
            Ok(())
        }));
    });

    let state = AppState::new_with_paths(
        project_root.to_string_lossy().into_owned(),
        persistence_path.clone(),
        orchestrator_templates_path.clone(),
    )
    .expect("state should boot");
    let project_id = create_test_project(&state, &project_root, "Shutdown Retry Durability");
    let session_id = create_test_project_session(&state, Agent::Claude, &project_id, &project_root);

    // Flush setup writes through the background worker before staging the
    // shutdown-only mutation, so no pending setup `Delta` can collect
    // `target_preview` before `PersistRequest::Shutdown` is sent.
    let setup_stamp = {
        let mut inner = state.inner.lock().expect("state mutex poisoned");
        let index = inner
            .find_session_index(&session_id)
            .expect("created session should exist");
        let record = inner
            .session_mut_by_index(index)
            .expect("session index should be valid");
        record.session.preview = setup_preview.to_owned();
        let stamp = PersistSessionWriteStamp::capture(record);
        state
            .commit_locked(&mut inner)
            .expect("setup commit_locked should succeed");
        stamp
    };
    let setup_clock = EngramBudgetClock::scripted();
    let (setup_fence, setup_waiter) = PersistFence::new_with_clock(
        PersistFenceTarget::HumanPromptRow {
            session_id: session_id.clone(),
            minimum: setup_stamp,
        },
        setup_clock.now() + Duration::from_secs(30),
        setup_clock,
    );
    state
        .persist_tx
        .send(PersistRequest::Fence(Box::new(setup_fence)))
        .expect("setup fence should send");
    setup_waiter
        .wait()
        .expect("setup fence must settle cleanly before staging final mutation");
    phase_sync::receive(&setup_rx, "setup mutation passed through persist worker");

    // Stage the final mutation via `commit_delta_locked` (which sends no
    // `PersistRequest::Delta`), so the `PersistRequest::Shutdown` tick is the
    // exact tick that first collects it and encounters the injected failure.
    {
        let mut inner = state.inner.lock().expect("state mutex poisoned");
        let index = inner
            .find_session_index(&session_id)
            .expect("created session should exist");
        inner
            .session_mut_by_index(index)
            .expect("session index should be valid")
            .session
            .preview = target_preview.to_owned();
        state
            .commit_delta_locked(&mut inner)
            .expect("commit_delta_locked should succeed");
    }

    let (shutdown_tx, shutdown_rx) = mpsc::channel();
    let state_for_shutdown = state.clone();
    let shutdown_thread = std::thread::spawn(move || {
        let _ = shutdown_tx.send(state_for_shutdown.shutdown_persist_checked());
    });

    phase_sync::receive(
        &failed_rx,
        "shutdown tick failed its primary write and kept worker alive for retry",
    );
    // Best-effort immediate retry wake so the test does not wait on backoff;
    // ignore `Err(Disconnected)` if the worker's own retry already succeeded
    // and exited before this send ran.
    let _ = state.persist_tx.send(PersistRequest::Delta);
    phase_sync::receive(&retried_rx, "retry tick ran with the final mutation");
    let shutdown_result = phase_sync::receive(
        &shutdown_rx,
        "shutdown_persist_checked returns once retry write succeeds",
    );
    shutdown_thread
        .join()
        .expect("shutdown helper thread should join");
    shutdown_result.expect("graceful shutdown should succeed after retry write succeeds");
    drop(state);

    let restarted = AppState::new_with_paths(
        project_root.to_string_lossy().into_owned(),
        persistence_path,
        orchestrator_templates_path,
    )
    .expect("restarted state should load");
    let reloaded_preview = {
        let inner = restarted.inner.lock().expect("state mutex poisoned");
        let index = inner
            .find_session_index(&session_id)
            .expect("session should reload after shutdown retry");
        inner.sessions[index].session.preview.clone()
    };
    restarted
        .shutdown_persist_checked()
        .expect("restarted state should shut down cleanly");
    assert_eq!(reloaded_preview, target_preview);
}

#[test]
fn persist_settlement_lifetime_joins_inflight_and_keeps_admission_closed_until_reopened() {
    let lifetime = Arc::new(PersistSettlementLifetime::default());
    let events = Arc::new(Mutex::new(Vec::<&'static str>::new()));
    let (entered_tx, entered_rx) = mpsc::channel();
    let (joining_tx, joining_rx) = mpsc::channel();
    let release_gate = Arc::new((Mutex::new(false), Condvar::new()));
    struct ReleaseOnDrop(Arc<(Mutex<bool>, Condvar)>);
    impl Drop for ReleaseOnDrop {
        fn drop(&mut self) {
            phase_sync::set_gate(&self.0, true);
        }
    }
    let _release_guard = ReleaseOnDrop(Arc::clone(&release_gate));

    let events_for_worker = Arc::clone(&events);
    let gate_for_worker = Arc::clone(&release_gate);
    let spawned = lifetime
        .spawn("test-settlement-worker", move || {
            events_for_worker.lock().unwrap().push("worker_entered");
            let _ = entered_tx.send(());
            phase_sync::wait_for_gate(&gate_for_worker, true);
            events_for_worker.lock().unwrap().push("worker_finished");
        })
        .expect("settlement worker should spawn before retirement");
    assert!(spawned);
    phase_sync::receive(&entered_rx, "settlement worker is running");

    let events_for_join_hook = Arc::clone(&events);
    *lifetime.before_join.lock().unwrap() = Some(Arc::new(move || {
        events_for_join_hook
            .lock()
            .unwrap()
            .push("stop_joining_worker");
        let _ = joining_tx.send(());
    }));

    let (stopped_tx, stopped_rx) = mpsc::channel();
    let lifetime_for_stop = Arc::clone(&lifetime);
    let events_for_stop = Arc::clone(&events);
    let stop_thread = std::thread::spawn(move || {
        lifetime_for_stop.stop_and_join();
        events_for_stop.lock().unwrap().push("stop_returned");
        let _ = stopped_tx.send(());
    });

    phase_sync::receive(
        &joining_rx,
        "stop_and_join is waiting on the in-flight settlement worker",
    );
    let suppressed_during = lifetime
        .spawn("test-settlement-suppressed-during", || {
            panic!("settlement thread must never run during retirement");
        })
        .expect("suppressed spawn should not return an OS error");
    assert!(
        !suppressed_during,
        "spawns during active stop_and_join must be suppressed"
    );

    phase_sync::set_gate(&release_gate, true);
    phase_sync::receive(&stopped_rx, "stop_and_join returns after worker exits");
    stop_thread.join().unwrap();
    *lifetime.before_join.lock().unwrap() = None;

    // Admission must stay closed after `stop_and_join` returns (covering the
    // final synchronous cut and any post-shutdown fence drops).
    assert!(lifetime.is_stopped());
    let suppressed_after = lifetime
        .spawn("test-settlement-suppressed-after", || {
            panic!("settlement thread must stay suppressed after retirement");
        })
        .expect("post-retirement suppression should not return an OS error");
    assert!(
        !suppressed_after,
        "spawns after stop_and_join must remain suppressed until explicit reopen"
    );

    // Test writer-swap fixtures explicitly reopen settlement admission when
    // installing a replacement `persist_tx`.
    lifetime.reopen();
    assert!(!lifetime.is_stopped());
    let (resumed_tx, resumed_rx) = mpsc::channel();
    let resumed_spawn = lifetime
        .spawn("test-settlement-after-reopen", move || {
            let _ = resumed_tx.send(());
        })
        .expect("spawn after explicit reopen should succeed");
    assert!(resumed_spawn);
    phase_sync::receive(&resumed_rx, "post-reopen settlement runs normally");
    lifetime.stop_and_join();

    assert_eq!(
        *events.lock().unwrap(),
        vec![
            "worker_entered",
            "stop_joining_worker",
            "worker_finished",
            "stop_returned",
        ]
    );
}

#[test]
fn shutdown_joining_durability_settlement_keeps_idle_receipted_head_pending() {
    let project_root = TestTempRoot::create("termal-shutdown-receipted-head-root");
    let state_root = TestTempRoot::create("termal-shutdown-receipted-head-state");
    let persistence_path = state_root.join("termal.sqlite");
    let orchestrator_templates_path = state_root.join("orchestrators.json");

    let mut state = AppState::new_with_paths(
        project_root.to_string_lossy().into_owned(),
        persistence_path.clone(),
        orchestrator_templates_path.clone(),
    )
    .expect("state should boot");
    state.agent_runtime_spawning_enabled = false;
    let project_id = create_test_project(&state, &project_root, "Shutdown Receipted Head");
    let session_id = create_test_project_session(&state, Agent::Cursor, &project_id, &project_root);
    let (runtime, prompts) =
        test_acp_runtime_handle(AcpAgent::Cursor, "shutdown-idle-receipted-head");
    state.install_test_acp_runtime_override(AcpAgent::Cursor, runtime);

    // Pause the durability settlement thread on entry so we can initiate
    // writer retirement (`shutdown_persist_checked`) before the settlement
    // releases an idle, unpaused receipted head.
    let (entered_tx, entered_rx) = mpsc::channel();
    let (joining_tx, joining_rx) = mpsc::channel();
    let settlement_phases = Arc::new(Mutex::new(Vec::<String>::new()));
    let release_gate = Arc::new((Mutex::new(false), Condvar::new()));
    struct ReleaseOnDrop(Arc<(Mutex<bool>, Condvar)>);
    impl Drop for ReleaseOnDrop {
        fn drop(&mut self) {
            phase_sync::set_gate(&self.0, true);
            TEST_QUEUED_PROMPT_FENCE_CLOCK.with(|slot| *slot.borrow_mut() = None);
            TEST_QUEUED_PROMPT_SETTLEMENT.with(|slot| *slot.borrow_mut() = None);
            TEST_QUEUED_PROMPT_SETTLEMENT_ENTRY.with(|slot| *slot.borrow_mut() = None);
        }
    }
    let _release_guard = ReleaseOnDrop(Arc::clone(&release_gate));
    let gate_for_entry = Arc::clone(&release_gate);
    TEST_QUEUED_PROMPT_FENCE_CLOCK.with(|slot| {
        *slot.borrow_mut() = Some(EngramBudgetClock::scripted());
    });
    TEST_QUEUED_PROMPT_SETTLEMENT_ENTRY.with(|slot| {
        *slot.borrow_mut() = Some(Arc::new(move || {
            let _ = entered_tx.send(());
            phase_sync::wait_for_gate(&gate_for_entry, true);
        }));
    });
    let phases_for_settlement = Arc::clone(&settlement_phases);
    TEST_QUEUED_PROMPT_SETTLEMENT.with(|slot| {
        *slot.borrow_mut() = Some(Arc::new(move |phase| {
            phases_for_settlement
                .lock()
                .expect("settlement phases mutex poisoned")
                .push(phase.to_owned());
        }));
    });

    let prompt_id = "receipted-head-during-shutdown".to_owned();
    {
        let mut inner = state.inner.lock().expect("state mutex poisoned");
        let index = inner
            .find_session_index(&session_id)
            .expect("created session should exist");
        let record = inner
            .session_mut_by_index(index)
            .expect("session index should be valid");
        record.session.status = SessionStatus::Idle;
        queue_receipted_orchestrator_prompt_on_record(
            record,
            PendingPrompt {
                id: prompt_id.clone(),
                timestamp: stamp_now(),
                text: "Unsent receipted prompt released during writer shutdown".to_owned(),
                expanded_text: None,
                source: None,
                attachments: Vec::new(),
                engram_interrupted: false,
                is_engram_retained: false,
            },
            Vec::new(),
        );
        sync_pending_prompts(record);
        sync_prompt_delivery_view(record);
        state
            .commit_locked(&mut inner)
            .expect("queued receipted prompt should commit");
    }
    assert!(state.request_queued_prompt_durability(&session_id, &prompt_id));
    phase_sync::receive(
        &entered_rx,
        "durability settlement thread is in flight for idle receipted head",
    );

    *state
        .persist_settlement_lifetime
        .before_join
        .lock()
        .unwrap() = Some(Arc::new(move || {
        let _ = joining_tx.send(());
    }));

    let (shutdown_tx, shutdown_rx) = mpsc::channel();
    let state_for_shutdown = state.clone();
    let shutdown_thread = std::thread::spawn(move || {
        let _ = shutdown_tx.send(state_for_shutdown.shutdown_persist_checked());
    });

    phase_sync::receive(
        &joining_rx,
        "shutdown_persist_checked retired writer and is joining durability settlement",
    );
    phase_sync::set_gate(&release_gate, true);
    let shutdown_result = phase_sync::receive(
        &shutdown_rx,
        "shutdown_persist_checked completes after joining settlement",
    );
    shutdown_thread.join().expect("shutdown thread should join");
    shutdown_result.expect("shutdown_persist_checked should succeed");
    assert_eq!(
        *settlement_phases
            .lock()
            .expect("settlement phases mutex poisoned"),
        vec!["acknowledged".to_owned(), "released".to_owned()],
        "durability hold must acknowledge and attempt release before retirement completes"
    );
    assert!(
        prompts.try_recv().is_err(),
        "no prompt may be sent to runtime once writer retirement has begun"
    );
    drop(state);

    // Reloading on the next boot must preserve the unsent prompt as `Pending`
    // in the queue — never stranded in `HandingOff` and converted to
    // `Ambiguous` on restart.
    let restarted = AppState::new_before_listen_with_paths(
        project_root.to_string_lossy().into_owned(),
        persistence_path,
        orchestrator_templates_path,
    )
    .expect("restarted state should load");
    {
        let inner = restarted.inner.lock().expect("state mutex poisoned");
        let index = inner
            .find_session_index(&session_id)
            .expect("session should reload");
        let record = &inner.sessions[index];
        assert_eq!(
            record.queued_prompts.len(),
            1,
            "unsent receipted prompt must stay queued across restart"
        );
        assert_eq!(record.queued_prompts[0].pending_prompt.id, prompt_id);
        let hold = record
            .queued_prompt_durability_holds
            .get(&prompt_id)
            .expect("acknowledged durability hold marker must survive restart");
        assert!(
            hold.acknowledged && hold.failure.is_none(),
            "durability hold must persist acknowledged without a failure reason"
        );
        let delivery = record
            .prompt_deliveries
            .get(&prompt_id)
            .expect("receipt must survive restart");
        assert_eq!(
            delivery.disposition,
            PromptDeliveryDisposition::Pending,
            "unsent receipt must remain Pending, never HandingOff or Ambiguous"
        );
    }
    restarted
        .shutdown_persist_checked()
        .expect("restarted state should shut down cleanly");
}

#[test]
fn write_ahead_rolls_back_inline_when_shutdown_races_disconnected_send() {
    let project_root = TestTempRoot::create("termal-write-ahead-inline-rollback-root");
    let state_root = TestTempRoot::create("termal-write-ahead-inline-rollback-state");
    let persistence_path = state_root.join("termal.sqlite");
    let orchestrator_templates_path = state_root.join("orchestrators.json");

    let mut state = AppState::new_with_paths(
        project_root.to_string_lossy().into_owned(),
        persistence_path.clone(),
        orchestrator_templates_path.clone(),
    )
    .expect("state should boot");
    let project_id = create_test_project(&state, &project_root, "Write-Ahead Inline Rollback");
    let session_id = create_test_project_session(&state, Agent::Cursor, &project_id, &project_root);
    let prompt_id = "receipted-inline-rollback".to_owned();

    // Retire the real persist worker so `persist_tx` is disconnected, then
    // reopen settlement admission so `begin_prompt_delivery_write_ahead_locked`
    // passes its initial `is_stopped()` check and enters the race window.
    state.shutdown_persist_blocking();
    let (disconnected_tx, disconnected_rx) = mpsc::channel::<PersistRequest>();
    drop(disconnected_rx);
    state.persist_tx = disconnected_tx;
    state.persist_settlement_lifetime.reopen();

    // First verify disconnected send while settlement admission is STILL OPEN:
    // rollback must happen inline under the existing `StateInner` lock without
    // spawning any settlement thread.
    let before_join_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let calls_for_hook = Arc::clone(&before_join_calls);
    *state
        .persist_settlement_lifetime
        .before_join
        .lock()
        .unwrap() = Some(Arc::new(move || {
        calls_for_hook.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }));

    {
        let mut inner = state.inner.lock().expect("state mutex poisoned");
        let index = inner
            .find_session_index(&session_id)
            .expect("created session should exist");
        let record = inner
            .session_mut_by_index(index)
            .expect("session index should be valid");
        record.session.status = SessionStatus::Idle;
        queue_receipted_orchestrator_prompt_on_record(
            record,
            PendingPrompt {
                id: prompt_id.clone(),
                timestamp: stamp_now(),
                text: "Unsent prompt whose send races writer retirement".to_owned(),
                expanded_text: None,
                source: None,
                attachments: Vec::new(),
                engram_interrupted: false,
                is_engram_retained: false,
            },
            Vec::new(),
        );
        sync_pending_prompts(record);
        sync_prompt_delivery_view(record);

        assert!(
            !state.persist_settlement_lifetime.is_stopped(),
            "settlement admission is still open for the first disconnected-send check"
        );
        let started_open = state
            .begin_prompt_delivery_write_ahead_locked(&mut inner, index, &prompt_id, false, None);
        assert!(
            !started_open,
            "disconnected write-ahead send must roll back inline even before stop_and_join"
        );
        let delivery = inner.sessions[index]
            .prompt_deliveries
            .get(&prompt_id)
            .expect("receipt should remain on session");
        assert_eq!(delivery.disposition, PromptDeliveryDisposition::Pending);
        assert!(
            delivery
                .reason
                .as_deref()
                .is_some_and(|reason| reason.contains("WorkerStopped")),
            "inline rollback must preserve the WorkerStopped reason when admission is open"
        );

        // Now also verify the mid-send `stop_and_join` race leaves no spawned
        // settlement thread (`before_join_calls` stays 0) and persists Pending.
        let settlement_lifetime = Arc::clone(&state.persist_settlement_lifetime);
        TEST_PROMPT_DELIVERY_BEFORE_WRITE_AHEAD_SEND.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move || {
                settlement_lifetime.stop_and_join();
            }));
        });
        let started = state
            .begin_prompt_delivery_write_ahead_locked(&mut inner, index, &prompt_id, false, None);
        assert!(
            !started,
            "write-ahead whose disconnected send races stop_and_join must roll back inline"
        );
        let delivery = inner.sessions[index]
            .prompt_deliveries
            .get(&prompt_id)
            .expect("receipt should remain on session");
        assert_eq!(delivery.disposition, PromptDeliveryDisposition::Pending);
        assert!(
            delivery
                .reason
                .as_deref()
                .is_some_and(|reason| reason.contains("WorkerStopped")),
            "inline rollback must preserve the WorkerStopped reason"
        );
    }
    assert_eq!(
        before_join_calls.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "disconnected write-ahead sends must never spawn a settlement thread"
    );
    state
        .shutdown_persist_checked()
        .expect("final cut should succeed after inline rollback");
    drop(state);

    let restarted = AppState::new_before_listen_with_paths(
        project_root.to_string_lossy().into_owned(),
        persistence_path,
        orchestrator_templates_path,
    )
    .expect("restarted state should load");
    {
        let inner = restarted.inner.lock().expect("state mutex poisoned");
        let index = inner
            .find_session_index(&session_id)
            .expect("session should reload");
        let record = &inner.sessions[index];
        assert_eq!(record.queued_prompts.len(), 1);
        assert_eq!(record.queued_prompts[0].pending_prompt.id, prompt_id);
        assert_eq!(
            record
                .prompt_deliveries
                .get(&prompt_id)
                .expect("receipt must survive restart")
                .disposition,
            PromptDeliveryDisposition::Pending,
            "restarted state must keep the prompt Pending, never Ambiguous"
        );
    }
    restarted
        .shutdown_persist_checked()
        .expect("restarted state should shut down cleanly");
}

#[test]
fn persist_worker_retry_wait_times_out_without_new_delta() {
    let (_persist_tx, persist_rx) = mpsc::channel::<PersistRequest>();
    let retry_state = PersistWorkerRetryState {
        retry_after_failure: true,
        retry_delay: Duration::from_millis(1),
        ..PersistWorkerRetryState::default()
    };

    assert_eq!(
        retry_state.wait_for_next_tick(&persist_rx, &mut PersistFenceBatch::default()),
        PersistWorkerWaitOutcome::Process,
        "timeout while the channel is still connected should trigger a retry tick"
    );
}

#[test]
fn persist_worker_retry_wait_accepts_new_delta_during_backoff() {
    let (persist_tx, persist_rx) = mpsc::channel::<PersistRequest>();
    let retry_state = PersistWorkerRetryState {
        retry_after_failure: true,
        retry_delay: Duration::from_secs(30),
        ..PersistWorkerRetryState::default()
    };
    persist_tx
        .send(PersistRequest::Delta)
        .expect("test persist signal should send");

    assert_eq!(
        retry_state.wait_for_next_tick(&persist_rx, &mut PersistFenceBatch::default()),
        PersistWorkerWaitOutcome::Process,
        "new persist signals during backoff should wake the worker immediately"
    );
}

#[test]
fn persist_worker_retry_wait_observes_shutdown_during_backoff() {
    let (persist_tx, persist_rx) = mpsc::channel::<PersistRequest>();
    drop(persist_tx);
    let retry_state = PersistWorkerRetryState {
        retry_after_failure: true,
        retry_delay: Duration::from_secs(30),
        ..PersistWorkerRetryState::default()
    };

    assert_eq!(
        retry_state.wait_for_next_tick(&persist_rx, &mut PersistFenceBatch::default()),
        PersistWorkerWaitOutcome::Exit,
        "disconnected retry wait should stop the worker instead of spinning"
    );
}

#[test]
fn persist_worker_wait_observes_explicit_shutdown_signal() {
    let (persist_tx, persist_rx) = mpsc::channel::<PersistRequest>();
    persist_tx
        .send(PersistRequest::Shutdown)
        .expect("explicit shutdown signal should send");
    let retry_state = PersistWorkerRetryState::default();

    // The wait must distinguish a graceful shutdown signal from a
    // disconnected channel: shutdown still wants one final drain pass
    // (so the in-flight commit reaches SQLite) before the loop exits,
    // while disconnect aborts immediately. See `state/app_boot.rs`'s persist
    // loop for the corresponding `should_exit_after_tick` handling.
    assert_eq!(
        retry_state.wait_for_next_tick(&persist_rx, &mut PersistFenceBatch::default()),
        PersistWorkerWaitOutcome::Shutdown,
        "explicit shutdown signal must be reported as Shutdown, not Exit",
    );
}

#[test]
fn persist_worker_wait_observes_shutdown_during_retry_backoff() {
    let (persist_tx, persist_rx) = mpsc::channel::<PersistRequest>();
    persist_tx
        .send(PersistRequest::Shutdown)
        .expect("explicit shutdown signal should send");
    let retry_state = PersistWorkerRetryState {
        retry_after_failure: true,
        retry_delay: Duration::from_secs(30),
        ..PersistWorkerRetryState::default()
    };

    assert_eq!(
        retry_state.wait_for_next_tick(&persist_rx, &mut PersistFenceBatch::default()),
        PersistWorkerWaitOutcome::Shutdown,
        "shutdown during a retry backoff should still drain one final tick before exit",
    );
}

#[test]
fn coordination_cleanup_retry_backoff_ignores_process_wakes_but_observes_shutdown() {
    let (cleanup_tx, cleanup_rx) = mpsc::channel::<CoordinationCleanupRequest>();
    let mut retry_state = CoordinationCleanupRetryState::default();
    retry_state.record_pending(true);
    cleanup_tx
        .send(CoordinationCleanupRequest::Process)
        .expect("redundant cleanup wake should send");
    cleanup_tx
        .send(CoordinationCleanupRequest::Shutdown)
        .expect("cleanup shutdown should send");

    assert_eq!(
        retry_state.wait_for_next_tick(&cleanup_rx),
        CoordinationCleanupWaitOutcome::Shutdown,
        "ordinary Process wakes must not shorten cleanup backoff, while shutdown must interrupt it"
    );
}

#[test]
fn shutdown_persist_blocking_is_idempotent_when_no_worker_handle() {
    // Test-only constructors don't spawn the persist worker thread, so
    // `persist_thread_handle` stays `None`. Calling
    // `shutdown_persist_blocking` must be a safe no-op the first time
    // (no thread to join) and on every subsequent call (the handle is
    // already taken / still `None`). The production caller in main.rs
    // is one-shot, but `AppState` is `Clone`-able and the handle is
    // shared — making the operation idempotent prevents a future
    // shutdown ordering bug from panicking.
    let (state, persist_rx) = test_app_state_with_live_persist_channel();
    state.shutdown_persist_blocking();
    assert!(
        state
            .persist_thread_handle
            .lock()
            .expect("persist handle mutex poisoned")
            .is_none(),
        "no-worker shutdown should leave the join handle absent",
    );
    assert!(
        !state.persist_worker_alive.load(Ordering::Acquire),
        "no-worker shutdown should publish the stopped worker state",
    );
    assert!(
        matches!(persist_rx.try_recv(), Err(mpsc::TryRecvError::Empty)),
        "no-worker shutdown should not enqueue a shutdown request",
    );
    state.shutdown_persist_blocking();
    assert!(
        state
            .persist_thread_handle
            .lock()
            .expect("persist handle mutex poisoned")
            .is_none(),
        "second no-worker shutdown should remain idempotent",
    );
    assert!(
        !state.persist_worker_alive.load(Ordering::Acquire),
        "second no-worker shutdown should keep the worker stopped",
    );
    assert!(
        matches!(persist_rx.try_recv(), Err(mpsc::TryRecvError::Empty)),
        "second no-worker shutdown should not enqueue a shutdown request",
    );
}

#[test]
fn concurrent_shutdown_waits_for_join_owner_before_publishing_stopped() {
    // Regression for the bug ledger entry "Concurrent shutdown callers can
    // flip `persist_worker_alive` before the join owner finishes". The first
    // caller takes the worker handle and blocks in `join()`. A concurrent
    // caller must block behind that full transition instead of seeing `None`
    // and publishing `alive == false` while the worker thread is still alive.
    let (persist_tx, persist_rx) = mpsc::channel::<PersistRequest>();
    let (shutdown_seen_tx, shutdown_seen_rx) = mpsc::channel::<()>();
    let (release_worker_tx, release_worker_rx) = mpsc::channel::<()>();

    let worker = std::thread::Builder::new()
        .name("test-concurrent-persist-shutdown".to_owned())
        .spawn(move || {
            while let Ok(req) = persist_rx.recv() {
                if matches!(req, PersistRequest::Shutdown) {
                    let _ = shutdown_seen_tx.send(());
                    release_worker_rx
                        .recv()
                        .expect("test should release the blocked worker");
                    break;
                }
            }
        })
        .expect("test persist worker should spawn");

    let (state, _stale_rx) = test_app_state_with_live_persist_channel();
    let state = AppState {
        persist_tx: persist_tx.clone(),
        persist_thread_handle: Arc::new(Mutex::new(Some(worker))),
        ..state
    };

    let first = state.clone();
    let first_joiner = std::thread::spawn(move || {
        first.shutdown_persist_blocking();
    });

    recv_within_guard(
        &shutdown_seen_rx,
        "first shutdown caller should signal the worker",
    )
    .expect("first shutdown caller should signal the worker");
    assert!(
        state.persist_worker_alive.load(Ordering::Acquire),
        "alive must stay true while the join owner is still waiting",
    );

    let second = state.clone();
    let (second_done_tx, second_done_rx) = mpsc::channel::<()>();
    let second_joiner = std::thread::spawn(move || {
        second.shutdown_persist_blocking();
        let _ = second_done_tx.send(());
    });

    assert!(
        second_done_rx
            .recv_timeout(std::time::Duration::from_millis(100))
            .is_err(),
        "concurrent shutdown caller should block until the join owner finishes",
    );
    assert!(
        state.persist_worker_alive.load(Ordering::Acquire),
        "blocked concurrent shutdown must not publish stopped early",
    );

    release_worker_tx
        .send(())
        .expect("test should release worker join");
    first_joiner
        .join()
        .expect("first shutdown caller should not panic");
    second_joiner
        .join()
        .expect("second shutdown caller should not panic");
    recv_within_guard(
        &second_done_rx,
        "second shutdown caller should return after join owner finishes",
    )
    .expect("second shutdown caller should return after join owner finishes");
    assert!(
        !state.persist_worker_alive.load(Ordering::Acquire),
        "alive should flip only after the worker has exited",
    );
}

#[test]
fn shutdown_persist_blocking_persists_delta_committed_while_joining_worker() {
    // Regression for the bug ledger entry "Post-shutdown persistence writes
    // still leave a post-collection-pre-join window". A delta-only mutation
    // can land while shutdown is waiting for the worker thread to exit. The
    // worker may already be past its final collection, so shutdown itself must
    // perform a final synchronized full-state persist after `join()`.
    let (persist_tx, persist_rx) = mpsc::channel::<PersistRequest>();
    let (shutdown_seen_tx, shutdown_seen_rx) = mpsc::channel::<()>();
    let (release_worker_tx, release_worker_rx) = mpsc::channel::<()>();

    let worker = std::thread::Builder::new()
        .name("test-joining-persist-worker".to_owned())
        .spawn(move || {
            while let Ok(req) = persist_rx.recv() {
                if matches!(req, PersistRequest::Shutdown) {
                    let _ = shutdown_seen_tx.send(());
                    release_worker_rx
                        .recv()
                        .expect("test should release the blocked worker");
                    break;
                }
            }
        })
        .expect("test persist worker should spawn");

    let (state, _stale_rx) = test_app_state_with_live_persist_channel();
    let persistence_path = Arc::clone(&state.persistence_path);
    let state = AppState {
        persist_tx: persist_tx.clone(),
        persist_thread_handle: Arc::new(Mutex::new(Some(worker))),
        ..state
    };

    let session_id = {
        let mut inner = state.inner.lock().expect("state mutex poisoned");
        let project = inner.create_project(
            Some("Join Persist Project".to_owned()),
            "/tmp".to_owned(),
            default_local_remote_id(),
        );
        inner
            .create_session(
                Agent::Claude,
                Some("Join Persist Session".to_owned()),
                "/tmp".to_owned(),
                Some(project.id),
                None,
            )
            .session
            .id
    };

    let shutdown_state = state.clone();
    let shutdown_joiner = std::thread::spawn(move || {
        shutdown_state.shutdown_persist_blocking();
    });

    recv_within_guard(
        &shutdown_seen_rx,
        "shutdown should reach the worker before the late mutation",
    )
    .expect("shutdown should reach the worker before the late mutation");

    {
        let mut inner = state.inner.lock().expect("state mutex poisoned");
        let session_index = inner
            .find_session_index(&session_id)
            .expect("test session should exist");
        inner
            .session_mut_by_index(session_index)
            .expect("test session should be mutable")
            .session
            .preview = "delta while shutdown is joining".to_owned();
        state
            .commit_delta_locked(&mut inner)
            .expect("late delta commit should succeed");
    }

    release_worker_tx
        .send(())
        .expect("test should release worker join");
    shutdown_joiner
        .join()
        .expect("shutdown caller should not panic");

    let persisted = load_state(&persistence_path)
        .expect("shutdown should persist final state")
        .expect("persisted state should exist");
    let persisted_session = persisted
        .sessions
        .iter()
        .find(|record| record.session.id == session_id)
        .expect("late-mutated session should be persisted");
    assert_eq!(
        persisted_session.session.preview, "delta while shutdown is joining",
        "shutdown's final synchronized persist must include delta-only mutations that land while \
         the worker is joining",
    );
}

#[tokio::test]
async fn shutdown_signal_wakes_a_subscriber_registered_before_the_signal() {
    // Standard ordering: subscribe first, trigger second. The subscriber's
    // first `borrow_and_update()` reads the initial `false`, then it awaits
    // `changed()` which fires when production calls `trigger_shutdown_signal`.
    // This is the load-bearing invariant for graceful shutdown — without
    // it `with_graceful_shutdown` blocks forever on long-lived SSE streams.
    let state = test_app_state();
    let mut shutdown_rx = state.subscribe_shutdown_signal();
    let waiter = tokio::spawn(async move {
        // Mirror the production helper in `api/sse.rs::wait_for_shutdown_signal`:
        // returns immediately on the sticky-true case, otherwise loops until
        // the value flips.
        if *shutdown_rx.borrow_and_update() {
            return;
        }
        while shutdown_rx.changed().await.is_ok() {
            if *shutdown_rx.borrow_and_update() {
                return;
            }
        }
    });

    // Yield once so the spawned task has a chance to enter `changed().await`.
    tokio::task::yield_now().await;
    state.trigger_shutdown_signal();

    tokio::time::timeout(crate::TEST_PHASE_DEADLOCK_GUARD, waiter)
        .await
        .expect("shutdown waiter must complete within the timeout")
        .expect("shutdown waiter task should not panic");
}

#[tokio::test]
async fn shutdown_signal_wakes_a_subscriber_registered_after_the_signal() {
    // The race that motivated switching from `Notify` to `watch`: an
    // `/api/events` request that begins handler setup AFTER Ctrl+C has
    // already fired must still observe the shutdown signal — otherwise
    // its loop runs forever and graceful shutdown blocks.
    //
    // Critically, this test uses NO in-test re-notify: it triggers
    // shutdown first, subscribes second, and the waiter is expected to
    // exit purely on the sticky `true` value the subscriber sees during
    // its initial `borrow_and_update()` pre-check. A `Notify`-based
    // implementation would HANG here because `notify_waiters` only wakes
    // currently-waiting tasks, and the `tokio::time::timeout` below
    // would fire and fail the test. See bugs.md "One-shot SSE shutdown
    // notification can be missed before waiter registration".
    let state = test_app_state();
    state.trigger_shutdown_signal();

    let mut shutdown_rx = state.subscribe_shutdown_signal();
    let waiter = tokio::spawn(async move {
        if *shutdown_rx.borrow_and_update() {
            return;
        }
        while shutdown_rx.changed().await.is_ok() {
            if *shutdown_rx.borrow_and_update() {
                return;
            }
        }
    });

    tokio::time::timeout(crate::TEST_PHASE_DEADLOCK_GUARD, waiter)
        .await
        .expect(
            "shutdown waiter must complete within the timeout — the watch \
             channel's sticky semantics require the late subscriber to see \
             the prior trigger immediately",
        )
        .expect("shutdown waiter task should not panic");
}

#[tokio::test]
async fn shutdown_signal_is_idempotent_and_durable() {
    // Repeated `trigger_shutdown_signal()` calls are safe (no-op after the
    // first). Subscribers registered at any time after the first trigger
    // see the sticky `true` value. This is what lets the production
    // graceful-shutdown future call `trigger_shutdown_signal()` exactly
    // once without coordinating with the unknown number of `/api/events`
    // streams that may be concurrently subscribing.
    let state = test_app_state();
    state.trigger_shutdown_signal();
    state.trigger_shutdown_signal();
    state.trigger_shutdown_signal();

    for _ in 0..3 {
        let mut rx = state.subscribe_shutdown_signal();
        assert!(
            *rx.borrow_and_update(),
            "every late subscriber must see the sticky shutdown value",
        );
    }
}

#[test]
fn shutdown_persist_blocking_drains_and_joins_a_real_worker() {
    // Spawn a worker thread that mirrors the production `state/app_boot.rs`
    // loop semantics. Sending a Delta enqueues work; sending Shutdown
    // signals the loop to perform one final drain pass and exit.
    // `shutdown_persist_blocking` must wait until the thread actually
    // exits, so a subsequent `handle.join()` would not race with an
    // in-flight SQLite commit. This is the contract that closes the
    // bugs.md "Server restart without browser refresh can lose the
    // last streamed message" durability window.
    let (persist_tx, persist_rx) = mpsc::channel::<PersistRequest>();
    let drained_ticks = Arc::new(AtomicU64::new(0));
    let drained_ticks_for_thread = Arc::clone(&drained_ticks);

    let worker = std::thread::Builder::new()
        .name("test-persist-shutdown-loop".to_owned())
        .spawn(move || {
            let mut retry_state = PersistWorkerRetryState::default();
            let mut fences = PersistFenceBatch::default();
            loop {
                let outcome = retry_state.wait_for_next_tick(&persist_rx, &mut fences);
                if matches!(outcome, PersistWorkerWaitOutcome::Exit) {
                    break;
                }
                let should_exit_after_tick = fences.drain(
                    &persist_rx,
                    matches!(outcome, PersistWorkerWaitOutcome::Shutdown),
                );
                drained_ticks_for_thread.fetch_add(1, Ordering::SeqCst);
                retry_state.record_result(&Ok(()));
                if should_exit_after_tick {
                    break;
                }
            }
        })
        .expect("test persist worker should spawn");

    let (state, _stale_rx) = test_app_state_with_live_persist_channel();
    let state = AppState {
        persist_tx: persist_tx.clone(),
        persist_thread_handle: Arc::new(Mutex::new(Some(worker))),
        ..state
    };

    persist_tx
        .send(PersistRequest::Delta)
        .expect("delta enqueue should succeed");
    state.shutdown_persist_blocking();

    // The worker exited cleanly: the handle was taken (so a second
    // shutdown is a no-op) and the thread processed at least one tick
    // (the queued Delta + the Shutdown drain pass). On a hard kill
    // before this fix, the queued Delta would never have been
    // processed.
    assert!(
        drained_ticks.load(Ordering::SeqCst) >= 1,
        "worker should have drained at least the queued Delta before exit",
    );
    state.shutdown_persist_blocking();
}

#[test]
fn commit_delta_locked_after_shutdown_falls_back_to_synchronous_persist() {
    // Regression for the bug ledger entry "Persist shutdown drain can run
    // before background mutation sources are quiesced". The HTTP server's
    // graceful-shutdown phase only waits for in-flight HTTP handlers, but
    // background agent runtime threads, remote SSE bridges, and the
    // orchestrator transition resumer can still hold `AppState` clones
    // and call `commit_delta_locked` AFTER `shutdown_persist_blocking`
    // has drained and exited the worker. `commit_delta_locked` doesn't
    // send its own `PersistRequest::Delta`; under normal operation the
    // worker drains the bumped mutation_stamps on a subsequent persist
    // signal, but post-shutdown there is no worker. Without this
    // synchronous fallback, those final mutations are kept only in
    // memory and lost when the process exits.
    let project_root = TestTempRoot::create("termal-post-shutdown-commit-root");
    let state_root = TestTempRoot::create("termal-post-shutdown-commit-state");
    let persistence_path = state_root.join("termal.sqlite");
    let orchestrator_templates_path = state_root.join("orchestrators.json");

    let durable_session_id;
    {
        let state = AppState::new_with_paths(
            project_root.to_string_lossy().into_owned(),
            persistence_path.clone(),
            orchestrator_templates_path.clone(),
        )
        .expect("initial state should boot");

        let project_id =
            create_test_project(&state, &project_root, "Post-Shutdown Commit Regression");
        durable_session_id =
            create_test_project_session(&state, Agent::Claude, &project_id, &project_root);

        // Run the production graceful-shutdown drain. After this returns
        // the worker is gone; subsequent commits cannot wake it.
        state.shutdown_persist_blocking();

        // Simulate a background mutation source (agent runtime / remote
        // bridge / orchestrator resumer) committing AFTER the persist
        // worker has exited. Bump the session's mutation_stamp via the
        // standard mutator path so the commit looks production-shaped,
        // then route through `commit_delta_locked` — exactly the pattern
        // a Claude/Codex stdio thread uses for streaming text chunks.
        // Without the post-shutdown synchronous fallback, the bumped
        // stamp would be queued for a worker that never returns, and
        // the in-memory mutation would be lost on the next reload.
        let post_shutdown_revision = {
            let mut inner = state.inner.lock().expect("state mutex poisoned");
            let session_index = inner
                .find_session_index(&durable_session_id)
                .expect("session committed pre-shutdown should exist");
            // `session_mut_by_index` stamps the session's mutation_stamp
            // and is what real runtime threads would use.
            inner
                .session_mut_by_index(session_index)
                .expect("session_mut_by_index should return the existing session")
                .session
                .preview = "post-shutdown delta".to_owned();
            state
                .commit_delta_locked(&mut inner)
                .expect("commit_delta_locked must succeed even after persist shutdown")
        };
        assert!(
            post_shutdown_revision >= 1,
            "commit_delta_locked must continue to bump the revision after shutdown",
        );
    }

    // Reload from the same path and verify the post-shutdown delta is
    // durable. The synchronous fallback writes the full state, so the
    // session's preview should be the post-shutdown value.
    let restarted = AppState::new_with_paths(
        project_root.to_string_lossy().into_owned(),
        persistence_path.clone(),
        orchestrator_templates_path.clone(),
    )
    .expect("restarted state should boot from the persisted file");

    let reloaded_inner = restarted.inner.lock().expect("state mutex poisoned");
    let session_index = reloaded_inner
        .find_session_index(&durable_session_id)
        .expect("session must reload");
    let preview = reloaded_inner.sessions[session_index]
        .session
        .preview
        .clone();
    drop(reloaded_inner);
    restarted.shutdown_persist_blocking();

    assert_eq!(
        preview, "post-shutdown delta",
        "the mutation that landed after `shutdown_persist_blocking` must reach disk via the \
         synchronous fallback path; otherwise the bug ledger entry \"Persist shutdown drain \
         can run before background mutation sources are quiesced\" remains open",
    );
}

#[test]
fn graceful_shutdown_drain_persists_final_mutation_across_reload() {
    // End-to-end durability regression for the bug ledger entry "Server
    // restart without browser refresh can lose the last streamed message"
    // and the follow-up gap "Graceful-shutdown durability regression does
    // not reload persisted state". This test exercises the REAL
    // production-shaped path: `AppState::new_with_paths` spawns the actual
    // background persist thread, `commit_locked` triggers a real
    // `PersistRequest::Delta` signal, `shutdown_persist_blocking` runs the
    // production drain-and-join, and a fresh `AppState::new_with_paths`
    // against the same persistence path verifies the mutation survived.
    //
    // Without this test, the prior unit-level coverage of `wait_for_next_tick`
    // and the fake-loop integration test could pass even if the real worker
    // failed to write the final delta or a restarted `AppState` silently
    // dropped the last record.
    let project_root = TestTempRoot::create("termal-graceful-shutdown-root");
    let state_root = TestTempRoot::create("termal-graceful-shutdown-state");
    let persistence_path = state_root.join("termal.sqlite");
    let orchestrator_templates_path = state_root.join("orchestrators.json");

    let durable_session_ids;
    {
        let state = AppState::new_with_paths(
            project_root.to_string_lossy().into_owned(),
            persistence_path.clone(),
            orchestrator_templates_path.clone(),
        )
        .expect("initial state should boot");

        // Commit a burst through the production path. Each `commit_locked`
        // bumps the revision and signals `PersistRequest::Delta` to the
        // background worker, which now uses the same SQLite delta path in
        // tests and production. A burst keeps this test sensitive to the
        // shutdown drain ordering instead of relying on a single mutation
        // that the worker might happen to flush before shutdown begins.
        let project = create_test_project(&state, &project_root, "Graceful Shutdown Durability");
        durable_session_ids = (0..50)
            .map(|_| create_test_project_session(&state, Agent::Claude, &project, &project_root))
            .collect::<Vec<_>>();

        // The commit's `Delta` signal may or may not have been processed
        // by the worker before this point — that's the durability window
        // the graceful drain closes. `shutdown_persist_blocking` sends
        // `PersistRequest::Shutdown` and joins; the worker's loop drains
        // every queued Delta + the Shutdown signal, runs one final tick
        // that captures the whole burst, and only then exits. After
        // the join returns, SQLite on disk MUST contain the sessions.
        state.shutdown_persist_blocking();
    }

    // Reload from the same path. The reborn `AppState` must observe the
    // sessions that the prior process committed just before shutdown.
    let restarted = AppState::new_with_paths(
        project_root.to_string_lossy().into_owned(),
        persistence_path.clone(),
        orchestrator_templates_path.clone(),
    )
    .expect("restarted state should boot from the persisted file");

    let reloaded_inner = restarted.inner.lock().expect("state mutex poisoned");
    let missing_session_ids = durable_session_ids
        .iter()
        .filter(|session_id| reloaded_inner.find_session_index(session_id).is_none())
        .collect::<Vec<_>>();
    assert!(
        missing_session_ids.is_empty(),
        "every session committed just before graceful shutdown must be reloadable from the \
         persistence file — without `shutdown_persist_blocking`'s final drain, the \
         `PersistRequest::Delta` queued by `commit_locked` would be lost when the worker \
         exited and the next process boot would never see the full burst; missing: {missing_session_ids:?}",
    );
    drop(reloaded_inner);
    restarted.shutdown_persist_blocking();
}

#[test]
fn persist_delta_restore_requeues_only_drained_explicit_tombstones() {
    let mut inner = StateInner::new();
    let removed_id = inner
        .create_session(
            Agent::Claude,
            Some("removed".to_owned()),
            "/tmp".to_owned(),
            None,
            None,
        )
        .session
        .id;
    let hidden_id = inner
        .create_session(
            Agent::Claude,
            Some("hidden".to_owned()),
            "/tmp".to_owned(),
            None,
            None,
        )
        .session
        .id;
    let hidden_index = inner
        .find_session_index(&hidden_id)
        .expect("hidden session should exist");
    inner
        .session_mut_by_index(hidden_index)
        .expect("hidden session should be mutable")
        .hidden = true;
    let removed_index = inner
        .find_session_index(&removed_id)
        .expect("removed session should exist");
    inner.remove_session_at(removed_index);

    let delta = inner.collect_persist_delta(0);

    assert_eq!(delta.drained_explicit_tombstones, vec![removed_id.clone()]);
    assert_eq!(
        delta
            .removed_session_ids
            .iter()
            .filter(|id| id.as_str() == removed_id.as_str())
            .count(),
        1
    );
    assert_eq!(
        delta
            .removed_session_ids
            .iter()
            .filter(|id| id.as_str() == hidden_id.as_str())
            .count(),
        1
    );
    assert!(inner.removed_session_ids.is_empty());

    inner.restore_drained_explicit_tombstones(&delta.drained_explicit_tombstones);
    inner.restore_drained_explicit_tombstones(&delta.drained_explicit_tombstones);
    assert_eq!(inner.removed_session_ids, vec![removed_id.clone()]);

    let retry_delta = inner.collect_persist_delta(0);

    assert_eq!(
        retry_delta.drained_explicit_tombstones,
        vec![removed_id.clone()]
    );
    assert_eq!(
        retry_delta
            .removed_session_ids
            .iter()
            .filter(|id| id.as_str() == hidden_id.as_str())
            .count(),
        1,
        "hidden-session deletes should be regenerated, not restored as explicit tombstones"
    );
}

fn sqlite_row_json(path: &FsPath, table: &str, id: &str) -> Option<String> {
    let connection = rusqlite::Connection::open(path).expect("sqlite state should open");
    let sql = format!("SELECT value_json FROM {table} WHERE id = ?1");
    match connection.query_row(&sql, rusqlite::params![id], |row| row.get(0)) {
        Ok(value) => Some(value),
        Err(rusqlite::Error::QueryReturnedNoRows) => None,
        Err(err) => panic!("sqlite row query should succeed: {err}"),
    }
}

fn sqlite_table_ids(path: &FsPath, table: &str) -> Vec<String> {
    let connection = rusqlite::Connection::open(path).expect("sqlite state should open");
    let sql = format!("SELECT id FROM {table} ORDER BY id");
    let mut statement = connection
        .prepare(&sql)
        .expect("sqlite id query should prepare");
    let rows = statement
        .query_map([], |row| row.get::<_, String>(0))
        .expect("sqlite id query should run");
    rows.map(|row| row.expect("sqlite id row should read"))
        .collect()
}

fn make_persist_test_delegation(
    id: &str,
    parent_session_id: &str,
    child_session_id: &str,
) -> DelegationRecord {
    DelegationRecord {
        original_project_id: None,
        project_basis_recorded: false,
        id: id.to_owned(),
        parent_session_id: parent_session_id.to_owned(),
        child_session_id: child_session_id.to_owned(),
        mode: DelegationMode::Reviewer,
        status: DelegationStatus::Running,
        title: "Persisted Delegation".to_owned(),
        prompt: "/review-code".to_owned(),
        cwd: "/tmp".to_owned(),
        agent: Agent::Codex,
        model: None,
        write_policy: DelegationWritePolicy::ReadOnly,
        created_at: stamp_now(),
        started_at: Some(stamp_now()),
        completed_at: None,
        result: None,
        submitted_review_result: None,
        post_submission_transport_error: None,
        base_revision: None,
        review_result_recovery_probe_attempt: None,
        review_result_recovery_error: None,
        review_result_schema_version: None,
        queued_followup_prompt_id: None,
        review_result_submission_attempt: 0,
        acceptance_evaluation: None,
        attempt: DelegationAttemptState::default(),
    }
}

#[test]
fn sqlite_persist_connection_cache_reuses_matching_connection_until_invalidated() {
    let state_root = TestTempRoot::create("termal-sqlite-cache-reuse");
    let path = state_root.join("termal.sqlite");
    let mut cache = SqlitePersistConnectionCache::new();

    {
        let connection = cache
            .connection_for(&path)
            .expect("cached sqlite connection should open");
        connection
            .execute("CREATE TEMP TABLE cache_probe(value TEXT)", [])
            .expect("connection-local temp table should be created");
        connection
            .execute("INSERT INTO cache_probe(value) VALUES('reused')", [])
            .expect("connection-local temp row should be inserted");
    }
    {
        let connection = cache
            .connection_for(&path)
            .expect("matching path should reuse cached sqlite connection");
        let value: String = connection
            .query_row("SELECT value FROM cache_probe", [], |row| row.get(0))
            .expect("connection-local temp table should survive cache reuse");
        assert_eq!(value, "reused");
    }

    cache.invalidate();

    {
        let connection = cache
            .connection_for(&path)
            .expect("invalidated cache should reopen sqlite connection");
        let error = connection
            .query_row("SELECT value FROM cache_probe", [], |row| {
                row.get::<_, String>(0)
            })
            .expect_err("fresh connection should not see the prior temp table");
        assert!(
            error.to_string().contains("no such table"),
            "unexpected cache invalidation error: {error}"
        );
    }
}

#[test]
fn sqlite_boot_load_hands_its_validated_connection_to_the_persist_cache() {
    let state_root = PersistTestRoot::new("boot-connection-handoff");
    let path = state_root.path().join("termal.sqlite");
    persist_state(&path, &StateInner::new()).expect("initial state should persist");

    let (loaded, boot_connection) =
        load_state_for_boot(&path).expect("boot state and connection should load");
    assert!(loaded.is_some(), "persisted state should be present");
    let boot_connection = boot_connection.expect("existing state should retain its connection");
    boot_connection
        .execute("CREATE TEMP TABLE boot_connection_probe(value TEXT)", [])
        .expect("connection-local boot probe should be created");
    boot_connection
        .execute(
            "INSERT INTO boot_connection_probe(value) VALUES('retained')",
            [],
        )
        .expect("connection-local boot probe should be populated");

    let path_for_worker = path.clone();
    let value = std::thread::spawn(move || {
        let mut cache = SqlitePersistConnectionCache::from_validated_connection(Some((
            path_for_worker.clone(),
            boot_connection,
        )));
        cache
            .connection_for(&path_for_worker)
            .expect("persist cache should adopt the boot connection")
            .query_row("SELECT value FROM boot_connection_probe", [], |row| {
                row.get::<_, String>(0)
            })
            .expect("the adopted connection should retain connection-local state")
    })
    .join()
    .expect("persist-connection handoff worker should not panic");
    assert_eq!(value, "retained");
}

#[test]
fn coordination_bootstrap_hands_its_connection_to_the_mailbox_store() {
    let state_root = PersistTestRoot::new("coordination-connection-handoff");
    let path = state_root.path().join("coordination.sqlite");
    let connection =
        bootstrap_coordination_database(&path).expect("coordination database should bootstrap");
    connection
        .execute("CREATE TEMP TABLE coordination_boot_probe(value TEXT)", [])
        .expect("connection-local coordination probe should be created");
    connection
        .execute(
            "INSERT INTO coordination_boot_probe(value) VALUES('retained')",
            [],
        )
        .expect("connection-local coordination probe should be populated");

    let store = MailboxStore::from_validated_connection(
        &path,
        connection,
        MAILBOX_WRITER_ADMISSION_TIMEOUT,
    )
    .expect("mailbox store should adopt the bootstrap connection");
    let value: String = store
        .connection()
        .expect("mailbox connection should remain available")
        .query_row("SELECT value FROM coordination_boot_probe", [], |row| {
            row.get(0)
        })
        .expect("the mailbox store should retain bootstrap connection-local state");
    assert_eq!(value, "retained");
}

#[test]
fn sqlite_delta_upserts_only_changed_session_rows_and_removes_hidden_or_deleted_rows() {
    let state_root = TestTempRoot::create("termal-sqlite-delta");
    let path = state_root.join("termal.sqlite");
    let mut inner = StateInner::new();
    let changed_id = inner
        .create_session(
            Agent::Claude,
            Some("Changed".to_owned()),
            "/tmp".to_owned(),
            None,
            None,
        )
        .session
        .id;
    let unchanged_id = inner
        .create_session(
            Agent::Claude,
            Some("Unchanged".to_owned()),
            "/tmp".to_owned(),
            None,
            None,
        )
        .session
        .id;
    let hidden_id = inner
        .create_session(
            Agent::Claude,
            Some("Hidden".to_owned()),
            "/tmp".to_owned(),
            None,
            None,
        )
        .session
        .id;
    let deleted_id = inner
        .create_session(
            Agent::Claude,
            Some("Deleted".to_owned()),
            "/tmp".to_owned(),
            None,
            None,
        )
        .session
        .id;
    persist_state(&path, &inner).expect("initial sqlite state should persist");
    let unchanged_before =
        sqlite_row_json(&path, "sessions", &unchanged_id).expect("unchanged row should exist");
    let watermark = inner.last_mutation_stamp;

    let changed_index = inner
        .find_session_index(&changed_id)
        .expect("changed session should exist");
    inner
        .session_mut_by_index(changed_index)
        .expect("changed session should be mutable")
        .session
        .preview = "Targeted changed preview".to_owned();
    let hidden_index = inner
        .find_session_index(&hidden_id)
        .expect("hidden session should exist");
    inner
        .session_mut_by_index(hidden_index)
        .expect("hidden session should be mutable")
        .hidden = true;
    let deleted_index = inner
        .find_session_index(&deleted_id)
        .expect("deleted session should exist");
    inner.remove_session_at(deleted_index);

    let delta = inner.collect_persist_delta(watermark);
    assert_eq!(delta.changed_sessions.len(), 1);
    assert_eq!(delta.removed_session_ids.len(), 2);
    let mut cache = SqlitePersistConnectionCache::new();
    persist_delta_via_cache(&mut cache, &path, &delta).expect("delta should persist");

    assert_eq!(
        sqlite_table_ids(&path, "sessions"),
        vec![changed_id.clone(), unchanged_id.clone()]
    );
    let changed_row =
        sqlite_row_json(&path, "sessions", &changed_id).expect("changed row should remain");
    let changed_value: Value =
        serde_json::from_str(&changed_row).expect("changed row should decode as json");
    assert_eq!(
        changed_value["session"]["preview"],
        Value::String("Targeted changed preview".to_owned())
    );
    assert_eq!(
        sqlite_row_json(&path, "sessions", &unchanged_id),
        Some(unchanged_before),
        "unchanged session row should not be rewritten by a targeted delta"
    );
    assert!(sqlite_row_json(&path, "sessions", &hidden_id).is_none());
    assert!(sqlite_row_json(&path, "sessions", &deleted_id).is_none());

    let loaded = load_state(&path)
        .expect("sqlite state should load")
        .expect("sqlite state should exist");
    assert!(loaded.find_session_index(&changed_id).is_some());
    assert!(loaded.find_session_index(&unchanged_id).is_some());
    assert!(loaded.find_session_index(&hidden_id).is_none());
    assert!(loaded.find_session_index(&deleted_id).is_none());
}

#[test]
fn invalid_in_memory_remote_identity_isolated_from_full_and_delta_persistence() {
    let state_root = PersistTestRoot::new("invalid-in-memory-remote-identity");
    let path = state_root.path().join("termal.sqlite");
    let mut inner = StateInner::new();
    let invalid_id = inner
        .create_session(
            Agent::Claude,
            Some("Invalid identity".to_owned()),
            "/tmp".to_owned(),
            None,
            None,
        )
        .session
        .id;
    let healthy_id = inner
        .create_session(
            Agent::Claude,
            Some("Healthy sibling".to_owned()),
            "/tmp".to_owned(),
            None,
            None,
        )
        .session
        .id;
    persist_state(&path, &inner).expect("valid baseline should persist");
    let invalid_baseline =
        sqlite_row_json(&path, "sessions", &invalid_id).expect("baseline row should exist");

    let invalid_index = inner
        .find_session_index(&invalid_id)
        .expect("invalid identity session should exist");
    {
        let invalid_record = inner
            .session_mut_by_index(invalid_index)
            .expect("invalid identity session should be mutable");
        invalid_record.remote_id = Some("remote-without-session".to_owned());
        assert!(
            !invalid_record.is_local_session() && !invalid_record.is_remote_proxy(),
            "a partial remote identity must be neither local nor remote"
        );
        assert!(
            invalid_record.remote_proxy_identity().is_err(),
            "the partial identity must retain an explicit validation error"
        );
    }
    let healthy_index = inner
        .find_session_index(&healthy_id)
        .expect("healthy sibling should exist");
    inner
        .session_mut_by_index(healthy_index)
        .expect("healthy sibling should be mutable")
        .session
        .preview = "healthy full update".to_owned();

    persist_state(&path, &inner).expect("one invalid session must not abort full persistence");
    assert_eq!(
        sqlite_row_json(&path, "sessions", &invalid_id),
        Some(invalid_baseline.clone()),
        "full persistence must preserve the invalid session's last good row"
    );
    let healthy_full: Value = serde_json::from_str(
        &sqlite_row_json(&path, "sessions", &healthy_id)
            .expect("healthy sibling row should remain"),
    )
    .expect("healthy sibling row should decode");
    assert_eq!(
        healthy_full["session"]["preview"],
        Value::String("healthy full update".to_owned())
    );

    let watermark = inner.last_mutation_stamp;
    inner
        .session_mut_by_index(invalid_index)
        .expect("invalid identity session should still be mutable")
        .remote_id = Some("remote-still-without-session".to_owned());
    inner
        .session_mut_by_index(healthy_index)
        .expect("healthy sibling should still be mutable")
        .session
        .preview = "healthy delta update".to_owned();
    let delta = inner.collect_persist_delta(watermark);
    assert_eq!(
        delta.changed_sessions.len(),
        2,
        "both changed sessions should reach the persistence boundary"
    );
    let mut cache = SqlitePersistConnectionCache::new();
    let persisted_session_ids = persist_delta_via_cache(&mut cache, &path, &delta)
        .expect("one invalid session must not abort delta persistence");
    assert_eq!(
        persisted_session_ids,
        vec![healthy_id.clone()],
        "only the successfully serialized sibling may be reported as persisted"
    );
    assert_eq!(
        sqlite_row_json(&path, "sessions", &invalid_id),
        Some(invalid_baseline),
        "delta persistence must preserve the invalid session's last good row"
    );
    let healthy_delta: Value = serde_json::from_str(
        &sqlite_row_json(&path, "sessions", &healthy_id)
            .expect("healthy sibling row should remain after delta"),
    )
    .expect("healthy sibling delta row should decode");
    assert_eq!(
        healthy_delta["session"]["preview"],
        Value::String("healthy delta update".to_owned())
    );

    let loaded = load_state(&path)
        .expect("isolated state should reload")
        .expect("isolated state should exist");
    assert!(loaded.find_session_index(&invalid_id).is_some());
    assert!(loaded.find_session_index(&healthy_id).is_some());
}

#[test]
fn sqlite_delta_upserts_changed_delegation_rows_and_removes_deleted_rows() {
    let state_root = TestTempRoot::create("termal-sqlite-delegation-delta");
    let path = state_root.join("termal.sqlite");
    let mut inner = StateInner::new();
    let parent_id = inner
        .create_session(
            Agent::Codex,
            Some("Parent".to_owned()),
            "/tmp".to_owned(),
            None,
            None,
        )
        .session
        .id;
    let child_id = inner
        .create_session(
            Agent::Codex,
            Some("Child".to_owned()),
            "/tmp".to_owned(),
            None,
            None,
        )
        .session
        .id;
    let changed_id = "delegation-delta-changed";
    let unchanged_id = "delegation-delta-unchanged";
    let deleted_id = "delegation-delta-deleted";
    inner.delegations.push(make_persist_test_delegation(
        changed_id, &parent_id, &child_id,
    ));
    inner.delegations.push(make_persist_test_delegation(
        unchanged_id,
        &parent_id,
        &child_id,
    ));
    inner.delegations.push(make_persist_test_delegation(
        deleted_id, &parent_id, &child_id,
    ));
    persist_state(&path, &inner).expect("initial sqlite state should persist");
    let unchanged_before =
        sqlite_row_json(&path, "delegations", unchanged_id).expect("unchanged row should exist");
    let watermark = inner.last_mutation_stamp;

    let changed_index = inner
        .find_delegation_index(changed_id)
        .expect("changed delegation should exist");
    inner.delegations[changed_index].title = "Changed Delegation Row".to_owned();
    inner.mark_delegation_mutated(changed_index);
    let deleted_index = inner
        .find_delegation_index(deleted_id)
        .expect("deleted delegation should exist");
    inner.remove_delegation_at(deleted_index);

    let delta = inner.collect_persist_delta(watermark);
    assert_eq!(
        delta
            .changed_delegations
            .as_ref()
            .expect("changed delegation should be persisted")
            .iter()
            .map(|delegation| delegation.id.as_str())
            .collect::<Vec<_>>(),
        vec![changed_id]
    );
    assert_eq!(delta.removed_delegation_ids, vec![deleted_id.to_owned()]);
    let mut cache = SqlitePersistConnectionCache::new();
    persist_delta_via_cache(&mut cache, &path, &delta).expect("delegation delta should persist");

    assert_eq!(
        sqlite_table_ids(&path, "delegations"),
        vec![changed_id.to_owned(), unchanged_id.to_owned()]
    );
    let changed_row =
        sqlite_row_json(&path, "delegations", changed_id).expect("changed row should remain");
    let changed_value: Value =
        serde_json::from_str(&changed_row).expect("changed row should decode as json");
    assert_eq!(
        changed_value["title"],
        Value::String("Changed Delegation Row".to_owned())
    );
    assert_eq!(
        sqlite_row_json(&path, "delegations", unchanged_id),
        Some(unchanged_before),
        "unchanged delegation row should not be rewritten by a targeted delta"
    );
    assert!(sqlite_row_json(&path, "delegations", deleted_id).is_none());
}

#[test]
fn sqlite_delta_metadata_only_update_does_not_rewrite_session_rows() {
    let state_root = TestTempRoot::create("termal-sqlite-metadata-only");
    let path = state_root.join("termal.sqlite");
    let mut inner = StateInner::new();
    let session_id = inner
        .create_session(
            Agent::Claude,
            Some("Session".to_owned()),
            "/tmp".to_owned(),
            None,
            None,
        )
        .session
        .id;
    persist_state(&path, &inner).expect("initial sqlite state should persist");
    let session_before =
        sqlite_row_json(&path, "sessions", &session_id).expect("session row should exist");
    let watermark = inner.last_mutation_stamp;

    let project = inner.create_project(
        Some("Metadata Project".to_owned()),
        "/tmp/metadata-project".to_owned(),
        default_local_remote_id(),
    );
    let delta = inner.collect_persist_delta(watermark);
    assert!(delta.changed_sessions.is_empty());
    assert!(delta.removed_session_ids.is_empty());

    let mut cache = SqlitePersistConnectionCache::new();
    persist_delta_via_cache(&mut cache, &path, &delta).expect("metadata-only delta should persist");

    assert_eq!(
        sqlite_row_json(&path, "sessions", &session_id),
        Some(session_before),
        "metadata-only persist should leave session rows untouched"
    );
    let metadata = sqlite_metadata_state_value(&path);
    assert!(
        metadata["projects"]
            .as_array()
            .expect("projects should be encoded")
            .iter()
            .any(|value| value["id"] == Value::String(project.id.clone())),
        "metadata row should contain the newly-created project"
    );
}

#[test]
fn sqlite_startup_loads_sessions_and_delegations_from_split_tables() {
    let state_root = TestTempRoot::create("termal-sqlite-split-load");
    let path = state_root.join("termal.sqlite");
    let mut inner = StateInner::new();
    let parent_id = inner
        .create_session(
            Agent::Codex,
            Some("Parent".to_owned()),
            "/tmp".to_owned(),
            None,
            None,
        )
        .session
        .id;
    let child_id = inner
        .create_session(
            Agent::Codex,
            Some("Child".to_owned()),
            "/tmp".to_owned(),
            None,
            None,
        )
        .session
        .id;
    let delegation = make_persist_test_delegation("delegation-split", &parent_id, &child_id);
    inner.delegations.push(delegation.clone());
    persist_state(&path, &inner).expect("split sqlite state should persist");

    let metadata = sqlite_metadata_state_value(&path);
    assert_eq!(metadata["sessions"], Value::Array(Vec::new()));
    assert!(
        metadata.get("delegations").is_none(),
        "delegations should be stored in the dedicated table, not embedded metadata"
    );

    let loaded = load_state(&path)
        .expect("sqlite state should load")
        .expect("sqlite state should exist");
    assert!(loaded.find_session_index(&parent_id).is_some());
    assert!(loaded.find_session_index(&child_id).is_some());
    assert_eq!(loaded.delegations.len(), 1);
    let loaded_delegation = &loaded.delegations[0];
    assert_eq!(loaded_delegation.id, delegation.id);
    assert_eq!(
        loaded_delegation.parent_session_id,
        delegation.parent_session_id
    );
    assert_eq!(
        loaded_delegation.child_session_id,
        delegation.child_session_id
    );
    assert_eq!(loaded_delegation.mode, delegation.mode);
    assert_eq!(loaded_delegation.title, delegation.title);
    assert_eq!(loaded_delegation.prompt, delegation.prompt);
    assert_eq!(loaded_delegation.cwd, delegation.cwd);
    assert_eq!(loaded_delegation.agent, delegation.agent);
    assert_eq!(loaded_delegation.write_policy, delegation.write_policy);
    assert_eq!(loaded_delegation.created_at, delegation.created_at);
    assert_eq!(loaded_delegation.started_at, delegation.started_at);
    assert_eq!(
        loaded_delegation.status,
        DelegationStatus::Running,
        "the state-only load must defer reviewer recovery until boot can inspect the coordination mailbox"
    );
    assert!(
        loaded_delegation.result.is_none(),
        "state-only loading must not invent a reviewer result before mailbox recovery"
    );
}

#[test]
fn sqlite_startup_retains_only_the_latest_page_and_reads_older_history_by_index() {
    let state_root = TestTempRoot::create("termal-sqlite-bounded-history");
    let path = state_root.join("termal.sqlite");
    let mut inner = StateInner::new();
    let session_id = inner
        .create_session(
            Agent::Claude,
            Some("Bounded history".to_owned()),
            "/tmp".to_owned(),
            None,
            None,
        )
        .session
        .id;
    let session_index = inner
        .find_session_index(&session_id)
        .expect("created session should exist");
    {
        let record = inner
            .session_mut_by_index(session_index)
            .expect("created session should be mutable");
        record.session.messages = ((0..130)
            .map(|index| Message::Text {
                attachments: Vec::new(),
                id: format!("message-{index:03}"),
                timestamp: stamp_now(),
                author: Author::Assistant,
                text: format!("message {index}"),
                expanded_text: None,
                source: None,
            })
            .collect::<Vec<_>>())
        .into();
        record.session.message_count = 130;
        record.session.messages_loaded = true;
        record.message_start_index = 0;
        record.message_positions = build_message_positions(&record.session.messages);
    }
    persist_state(&path, &inner).expect("indexed transcript should persist");

    let loaded = load_state(&path)
        .expect("indexed transcript should load")
        .expect("persisted state should exist");
    let loaded_index = loaded
        .find_session_index(&session_id)
        .expect("loaded session should exist");
    let loaded_record = &loaded.sessions[loaded_index];
    assert_eq!(loaded_record.session.message_count, 130);
    assert!(!loaded_record.session.messages_loaded);
    assert_eq!(loaded_record.message_start_index, 66);
    assert_eq!(loaded_record.session.messages.len(), 64);
    assert_eq!(
        loaded_record.session.messages.first().map(Message::id),
        Some("message-066")
    );
    assert_eq!(
        loaded_record.session.messages.last().map(Message::id),
        Some("message-129")
    );

    assert_eq!(
        persisted_message_position(&path, &session_id, "message-002")
            .expect("indexed cursor lookup should succeed"),
        Some(2)
    );
    let older_page = load_persisted_message_range(&path, &session_id, 2, 66)
        .expect("older indexed history page should load");
    assert_eq!(older_page.len(), 64);
    assert_eq!(older_page.first().map(|(position, _)| *position), Some(2));
    assert_eq!(older_page.last().map(|(position, _)| *position), Some(65));
    assert_eq!(
        older_page.first().map(|(_, message)| message.id()),
        Some("message-002")
    );
    assert_eq!(
        older_page.last().map(|(_, message)| message.id()),
        Some("message-065")
    );
}

#[test]
fn prompt_history_outlives_the_retained_transcript_window() {
    let mut inner = StateInner::new();
    let session_id = inner
        .create_session(
            Agent::Claude,
            Some("Prompt history".to_owned()),
            "/tmp".to_owned(),
            None,
            None,
        )
        .session
        .id;
    let session_index = inner
        .find_session_index(&session_id)
        .expect("created session should exist");
    for index in 0..70 {
        let record = inner
            .session_mut_by_index(session_index)
            .expect("created session should remain mutable");
        push_message_on_record(
            record,
            Message::Text {
                attachments: Vec::new(),
                id: format!("user-{index:03}"),
                timestamp: stamp_now(),
                author: Author::You,
                text: format!("prompt {index}"),
                expanded_text: None,
                source: None,
            },
        );
        trim_retained_session_messages(record, 1);
    }

    let record = &inner.sessions[session_index];
    assert_eq!(record.session.messages.len(), 1);
    assert_eq!(
        record.session.prompt_history.len(),
        SESSION_PROMPT_HISTORY_LIMIT
    );
    assert_eq!(
        record.session.prompt_history.first().map(String::as_str),
        Some("prompt 6")
    );
    assert_eq!(
        record.session.prompt_history.last().map(String::as_str),
        Some("prompt 69")
    );
}

#[test]
fn sqlite_prompt_history_load_rejects_embedded_state_before_normalized_loading() {
    let state_root = PersistTestRoot::new("prompt-history-row-authority");
    let path = state_root.path().join("termal.sqlite");
    let mut inner = StateInner::new();
    let session_id = inner
        .create_session(
            Agent::Claude,
            Some("embedded".to_owned()),
            "/tmp".to_owned(),
            None,
            None,
        )
        .session
        .id;
    let session_index = inner
        .find_session_index(&session_id)
        .expect("created session should exist");
    push_message_on_record(
        inner
            .session_mut_by_index(session_index)
            .expect("created session should remain mutable"),
        Message::Text {
            attachments: Vec::new(),
            id: "message-embedded".to_owned(),
            timestamp: stamp_now(),
            author: Author::You,
            text: "prompt from embedded".to_owned(),
            expanded_text: None,
            source: None,
        },
    );
    persist_state(&path, &inner).expect("current prompt histories should persist");

    let mut embedded_metadata: Value = serde_json::from_str(
        &sqlite_row_json(&path, "sessions", &session_id)
            .expect("embedded fixture session should exist"),
    )
    .expect("embedded fixture metadata should decode");
    embedded_metadata["session"]["promptHistory"] =
        Value::Array(vec![Value::String("obsolete embedded prompt".to_owned())]);
    let connection = rusqlite::Connection::open(&path).expect("fixture database should reopen");
    connection
        .execute(
            "UPDATE sessions SET value_json = ?2 WHERE id = ?1",
            rusqlite::params![
                session_id,
                serde_json::to_string(&embedded_metadata)
                    .expect("embedded fixture metadata should encode")
            ],
        )
        .expect("embedded fixture metadata should update");
    drop(connection);
    let before_rejection = fs::read(&path).expect("fixture bytes should be readable");

    let error = match load_state(&path) {
        Ok(_) => panic!("embedded prompt history must reject obsolete v2"),
        Err(error) => error,
    };
    let rendered = format!("{error:#}");
    assert!(rendered.contains("session.promptHistory"), "{rendered}");
    assert!(
        rendered.contains("Move or delete `termal.sqlite`"),
        "{rendered}"
    );
    assert_eq!(
        fs::read(&path).expect("rejected fixture bytes should remain readable"),
        before_rejection,
        "schema rejection must not rewrite the primary database"
    );
}

#[test]
fn sqlite_prompt_history_load_uses_empty_history_when_normalized_row_is_absent() {
    let state_root = PersistTestRoot::new("prompt-history-row-absent");
    let path = state_root.path().join("termal.sqlite");
    let mut inner = StateInner::new();
    let session_id = inner
        .create_session(
            Agent::Claude,
            Some("No normalized history".to_owned()),
            "/tmp".to_owned(),
            None,
            None,
        )
        .session
        .id;
    let session_index = inner
        .find_session_index(&session_id)
        .expect("created session should exist");
    push_message_on_record(
        inner
            .session_mut_by_index(session_index)
            .expect("created session should remain mutable"),
        Message::Text {
            attachments: Vec::new(),
            id: "message-with-user-prompt".to_owned(),
            timestamp: stamp_now(),
            author: Author::You,
            text: "do not resurrect this from the transcript".to_owned(),
            expanded_text: None,
            source: None,
        },
    );
    persist_state(&path, &inner).expect("current prompt history should persist");

    let connection = rusqlite::Connection::open(&path).expect("fixture database should reopen");
    assert_eq!(
        connection
            .execute(
                "DELETE FROM session_prompt_histories WHERE session_id = ?1",
                rusqlite::params![session_id],
            )
            .expect("normalized prompt-history row should delete"),
        1
    );
    drop(connection);

    let loaded = load_state(&path)
        .expect("current schema without a history row should load")
        .expect("persisted state should exist");
    let loaded_index = loaded
        .find_session_index(&session_id)
        .expect("loaded session should exist");
    assert!(
        loaded.sessions[loaded_index]
            .session
            .prompt_history
            .is_empty(),
        "an absent normalized row means empty composer history; transcript prompts are not fallback authority"
    );
}

#[test]
fn sqlite_missing_prompt_history_emits_a_diagnostic_without_resurrecting_prompts() {
    const CASE_ENV: &str = "TERMAL_TEST_MISSING_PROMPT_HISTORY_CASE";
    const TEST_NAME: &str =
        "sqlite_missing_prompt_history_emits_a_diagnostic_without_resurrecting_prompts";
    const CASES: &[(&str, usize)] = &[
        ("old-user-missing", 1),
        ("old-user-empty", 0),
        ("assistant-only", 1),
        ("empty-session", 0),
        ("malformed-cold-row", 1),
        ("two-sessions", 2),
        ("six-sessions", 6),
        ("excluded-empty-user", 1),
        ("excluded-oversized-user", 1),
    ];
    if let Ok(case) = std::env::var(CASE_ENV) {
        let expected_count = CASES.iter().find(|(name, _)| *name == case).unwrap().1;
        let root = TestTempRoot::create("termal-history-diagnostic");
        let path = root.database_path();
        let mut inner = StateInner::new();
        let delta_only = case.starts_with("excluded-");
        // Boot-validated empty store, followed by a genuine first-session delta.
        persist_state(&path, &inner).unwrap();
        let mut session_ids = Vec::new();
        for _ in 0..expected_count.max(1) {
            let session_id = inner
                .create_session(Agent::Claude, None, "/tmp".to_owned(), None, None)
                .session
                .id;
            let index = inner.find_session_index(&session_id).unwrap();
            if case != "empty-session" {
                for position in 0..=SQLITE_SESSION_TAIL_MESSAGES {
                    let is_user = position == 0 && case != "assistant-only";
                    let text = if is_user && case == "excluded-empty-user" {
                        " \t ".to_owned()
                    } else if is_user && case == "excluded-oversized-user" {
                        "x".repeat(SESSION_PROMPT_HISTORY_MAX_BYTES + 1)
                    } else {
                        "private prompt must never be logged or restored".to_owned()
                    };
                    push_message_on_record(
                        inner.session_mut_by_index(index).unwrap(),
                        Message::Text {
                            id: format!("history-diagnostic-{position}"),
                            timestamp: stamp_now(),
                            author: if is_user {
                                Author::You
                            } else {
                                Author::Assistant
                            },
                            text,
                            expanded_text: None,
                            source: None,
                            attachments: Vec::new(),
                        },
                    );
                }
            }
            if delta_only {
                assert_eq!(inner.sessions[index].prompt_history_mutation_stamp, 0);
                assert!(inner.sessions[index].session.prompt_history.is_empty());
            }
            session_ids.push(session_id);
        }
        if delta_only {
            let delta = inner.collect_persist_delta(0);
            assert_eq!(delta.changed_sessions.len(), session_ids.len());
            assert!(
                delta
                    .changed_sessions
                    .iter()
                    .all(|record| !record.persist_prompt_history)
            );
            let mut cache = SqlitePersistConnectionCache::new();
            persist_delta_via_cache(&mut cache, &path, &delta).unwrap();
        } else {
            persist_state(&path, &inner).expect("seed normalized fixture");
        }
        let connection = rusqlite::Connection::open(&path).unwrap();
        if delta_only {
            assert_eq!(
                connection
                    .query_row("SELECT COUNT(*) FROM session_prompt_histories", [], |row| {
                        row.get::<_, i64>(0)
                    })
                    .unwrap(),
                0,
                "excluded prompts legitimately create no history row on delta persistence"
            );
        } else {
            for session_id in &session_ids {
                if case == "old-user-empty" {
                    connection.execute(
                        "UPDATE session_prompt_histories SET value_json = '[]' WHERE session_id = ?1",
                        [session_id],
                    ).unwrap();
                } else {
                    connection
                        .execute(
                            "DELETE FROM session_prompt_histories WHERE session_id = ?1",
                            [session_id],
                        )
                        .unwrap();
                }
            }
        }
        if case == "malformed-cold-row" {
            connection
                .execute("UPDATE messages SET value_json='{' WHERE position=0", [])
                .unwrap();
        }
        // Contradict the old classification in both directions. The diagnostic
        // now reports missing rows neutrally, regardless of these retired values.
        connection
            .execute(
                "UPDATE messages SET is_user=?1",
                [i64::from(case == "assistant-only")],
            )
            .unwrap();
        drop(connection);
        let loaded = load_state(&path)
            .expect("diagnostic is not a load failure")
            .unwrap();
        for session_id in &session_ids {
            let record = &loaded.sessions[loaded.find_session_index(session_id).unwrap()];
            assert!(
                record.session.prompt_history.is_empty(),
                "transcript is never composer-history authority"
            );
            assert!(
                record.session.messages.iter().all(|message| !matches!(
                    message,
                    Message::Text {
                        author: Author::You,
                        ..
                    }
                )),
                "fixture puts its user message outside the boot tail"
            );
            eprintln!("history diagnostic probe checked session `{session_id}`");
        }
        eprintln!("history diagnostic store `{}`", path.display());
        return;
    }

    // Child-only environment, with a relocation-safe filter and an execution
    // marker that fails explicitly if a renamed test runs zero child tests.
    let test_module = module_path!()
        .split_once("::")
        .map_or(module_path!(), |(_, module)| module);
    let exact_test_filter = format!("{test_module}::{TEST_NAME}");
    for &(case, expected_count) in CASES {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args(["--exact", &exact_test_filter, "--nocapture"])
            .env(CASE_ENV, case);
        let (status, stderr) = phase_sync::CapturedStderrProcess::spawn(&mut command)
            .wait_with_stderr("missing-history diagnostic probe completes");
        assert!(status.success(), "{case}: {stderr}");
        let session_ids = stderr
            .lines()
            .filter(|line| line.starts_with("history diagnostic probe checked session"))
            .map(|line| line.split('`').nth(1).unwrap())
            .collect::<Vec<_>>();
        assert_eq!(
            session_ids.len(),
            expected_count.max(1),
            "the exact probe `{exact_test_filter}` must execute: {stderr}"
        );
        let summaries = stderr
            .lines()
            .filter(|line| line.starts_with("persist> history info:"))
            .collect::<Vec<_>>();
        assert_eq!(
            summaries.len(),
            usize::from(expected_count > 0),
            "{case}: {stderr}"
        );
        if let Some(summary) = summaries.first() {
            assert!(summary.contains(&format!("for {expected_count} session(s)")));
            if case == "assistant-only" {
                assert!(summary.contains("with persisted messages and no normalized history row"));
            }
            for session_id in session_ids.iter().take(5) {
                assert!(summary.contains(session_id));
            }
            if expected_count > 5 {
                assert!(summary.contains("…"));
                assert!(!summary.contains(session_ids[5]));
            }
            let path = stderr
                .lines()
                .find(|line| line.starts_with("history diagnostic store"))
                .unwrap()
                .split('`')
                .nth(1)
                .unwrap();
            assert!(summary.contains(path));
            assert!(
                summary
                    .contains("this can be normal when no eligible composer prompts were recorded")
            );
            assert!(!summary.contains("corrupt") && !summary.contains("lost"));
        }
        assert!(
            !stderr.contains("private prompt must never be logged or restored"),
            "diagnostics must not expose prompt contents"
        );
        assert!(
            !stderr.contains(&"x".repeat(1024)),
            "oversized prompt must not be logged"
        );
    }
}

#[test]
fn appended_assistant_message_preserves_bounded_prompt_history_allocations() {
    let mut inner = StateInner::new();
    let session_id = inner
        .create_session(
            Agent::Claude,
            Some("Prompt history append".to_owned()),
            "/tmp".to_owned(),
            None,
            None,
        )
        .session
        .id;
    let session_index = inner
        .find_session_index(&session_id)
        .expect("created session should exist");
    let record = inner
        .session_mut_by_index(session_index)
        .expect("created session should remain mutable");
    push_message_on_record(
        record,
        Message::Text {
            attachments: Vec::new(),
            id: "prompt".to_owned(),
            timestamp: stamp_now(),
            author: Author::You,
            text: "remember this".to_owned(),
            expanded_text: None,
            source: None,
        },
    );
    let retained_prompt_allocation = record.session.prompt_history[0].as_ptr();

    push_message_on_record(
        record,
        Message::Text {
            attachments: Vec::new(),
            id: "reply".to_owned(),
            timestamp: stamp_now(),
            author: Author::Assistant,
            text: "streamed reply".to_owned(),
            expanded_text: None,
            source: None,
        },
    );

    assert_eq!(record.session.prompt_history, ["remember this"]);
    assert_eq!(
        record.session.prompt_history[0].as_ptr(),
        retained_prompt_allocation,
        "assistant appends must not rebuild and reallocate prompt history"
    );
}

#[test]
fn non_tail_insert_into_partial_transcript_preserves_authoritative_prompt_history() {
    let mut inner = StateInner::new();
    let session_id = inner
        .create_session(
            Agent::Claude,
            Some("Partial prompt history".to_owned()),
            "/tmp".to_owned(),
            None,
            None,
        )
        .session
        .id;
    let session_index = inner
        .find_session_index(&session_id)
        .expect("created session should exist");
    let record = inner
        .session_mut_by_index(session_index)
        .expect("created session should remain mutable");
    record.session.prompt_history = vec!["authoritative older prompt".to_owned()];
    record.message_start_index = 10;
    record.session.messages_loaded = false;
    record.session.messages.push(Message::Text {
        attachments: Vec::new(),
        id: "resident-reply".to_owned(),
        timestamp: stamp_now(),
        author: Author::Assistant,
        text: "resident partial tail".to_owned(),
        expanded_text: None,
        source: None,
    });
    record.message_positions = build_message_positions(&record.session.messages);

    insert_message_on_record(
        record,
        0,
        Message::Text {
            attachments: Vec::new(),
            id: "late-user-card".to_owned(),
            timestamp: stamp_now(),
            author: Author::You,
            text: "cannot be canonically ordered".to_owned(),
            expanded_text: None,
            source: None,
        },
    );

    assert!(!record.session.messages_loaded);
    assert_eq!(
        record.session.prompt_history,
        ["authoritative older prompt"]
    );
}

#[test]
fn prompt_history_uses_an_independent_persist_delta_watermark() {
    let mut inner = StateInner::new();
    let session_id = inner
        .create_session(
            Agent::Claude,
            Some("Prompt history delta".to_owned()),
            "/tmp".to_owned(),
            None,
            None,
        )
        .session
        .id;
    let session_index = inner
        .find_session_index(&session_id)
        .expect("created session should exist");
    push_message_on_record(
        inner
            .session_mut_by_index(session_index)
            .expect("created session should be mutable"),
        Message::Text {
            attachments: Vec::new(),
            id: "user-prompt".to_owned(),
            timestamp: stamp_now(),
            author: Author::You,
            text: "remember this".to_owned(),
            expanded_text: None,
            source: None,
        },
    );
    let watermark = inner.last_mutation_stamp;

    push_message_on_record(
        inner
            .session_mut_by_index(session_index)
            .expect("created session should remain mutable"),
        Message::Text {
            attachments: Vec::new(),
            id: "assistant-response".to_owned(),
            timestamp: stamp_now(),
            author: Author::Assistant,
            text: "streamed response".to_owned(),
            expanded_text: None,
            source: None,
        },
    );
    let assistant_delta = inner.collect_persist_delta(watermark);
    let assistant_record = assistant_delta
        .changed_sessions
        .first()
        .expect("assistant message should change session metadata");
    assert!(
        !assistant_record.persist_prompt_history,
        "assistant streaming must not rewrite the independent history row"
    );
    let serialized =
        serialize_persisted_session(assistant_record).expect("assistant delta should serialize");
    assert!(serialized.prompt_history_value_json.is_none());
    let metadata: Value =
        serde_json::from_str(&serialized.value_json).expect("metadata should decode");
    assert!(metadata["session"].get("promptHistory").is_none());

    let assistant_watermark = inner.last_mutation_stamp;
    push_message_on_record(
        inner
            .session_mut_by_index(session_index)
            .expect("created session should remain mutable"),
        Message::Text {
            attachments: Vec::new(),
            id: "next-user-prompt".to_owned(),
            timestamp: stamp_now(),
            author: Author::You,
            text: "and this".to_owned(),
            expanded_text: None,
            source: None,
        },
    );
    let user_delta = inner.collect_persist_delta(assistant_watermark);
    let user_record = user_delta
        .changed_sessions
        .first()
        .expect("user prompt should change the session");
    assert!(user_record.persist_prompt_history);
    assert_eq!(
        serialize_persisted_session(user_record)
            .expect("user delta should serialize")
            .prompt_history_value_json
            .as_deref(),
        Some("[\"remember this\",\"and this\"]")
    );
}

#[test]
fn local_history_cursor_and_page_share_the_persisted_read_path() {
    let state = test_app_state();
    let mut inner = state.inner.lock().expect("state mutex poisoned");
    let session_id = inner
        .create_session(
            Agent::Claude,
            Some("Combined history read".to_owned()),
            "/tmp".to_owned(),
            None,
            None,
        )
        .session
        .id;
    let session_index = inner
        .find_session_index(&session_id)
        .expect("created session should exist");
    {
        let record = inner
            .session_mut_by_index(session_index)
            .expect("created session should be mutable");
        record.session.messages = ((0..130)
            .map(|index| Message::Text {
                attachments: Vec::new(),
                id: format!("message-{index:03}"),
                timestamp: stamp_now(),
                author: Author::Assistant,
                text: format!("message {index}"),
                expanded_text: None,
                source: None,
            })
            .collect::<Vec<_>>())
        .into();
        record.session.message_count = 130;
        record.session.messages_loaded = true;
        record.message_start_index = 0;
        record.message_positions = build_message_positions(&record.session.messages);
    }
    persist_state(state.persistence_path.as_ref(), &inner)
        .expect("indexed transcript should persist");
    let loaded = load_state(state.persistence_path.as_ref())
        .expect("indexed transcript should load")
        .expect("persisted state should exist");
    *inner = loaded;
    drop(inner);

    // The cursor (65) and every returned row (1..64) are outside the retained
    // 66..129 in-memory suffix, forcing the request through the shared SQLite
    // snapshot for both cursor resolution and page loading.
    let page = state
        .get_session_history(
            &session_id,
            Some("message-065"),
            None,
            None,
            None,
            false,
            64,
        )
        .expect("combined persisted cursor/page read should succeed");
    assert_eq!(page.messages.len(), 64);
    assert_eq!(page.messages.first().map(Message::id), Some("message-001"));
    assert_eq!(page.messages.last().map(Message::id), Some("message-064"));
    assert_eq!(page.next_before.as_deref(), Some("message-001"));
    assert!(page.has_more);
    assert!(page.has_newer);
}

#[test]
fn sqlite_load_isolates_malformed_session_and_delegation_rows_but_rejects_metadata() {
    let state_root = TestTempRoot::create("termal-sqlite-malformed");
    let session_row_path = state_root.join("session-row.sqlite");
    let delegation_row_path = state_root.join("delegation-row.sqlite");
    let metadata_path = state_root.join("metadata.sqlite");

    let mut inner = StateInner::new();
    let parent_id = inner
        .create_session(
            Agent::Claude,
            Some("Parent".to_owned()),
            "/tmp".to_owned(),
            None,
            None,
        )
        .session
        .id;
    let child_id = inner
        .create_session(
            Agent::Claude,
            Some("Child".to_owned()),
            "/tmp".to_owned(),
            None,
            None,
        )
        .session
        .id;
    let session_id = inner
        .create_session(
            Agent::Claude,
            Some("Session".to_owned()),
            "/tmp".to_owned(),
            None,
            None,
        )
        .session
        .id;
    let delegation = make_persist_test_delegation("delegation-malformed", &parent_id, &child_id);
    let mismatched_delegation =
        make_persist_test_delegation("delegation-mismatched", &parent_id, &child_id);
    inner.delegations.push(delegation.clone());
    inner.delegations.push(mismatched_delegation.clone());
    // Each empty store gets its own source lineage from the same full image.
    // Capture only after that store's mandatory reader floor is initialized.
    let initial = persisted_state_value(&inner);
    for path in [&session_row_path, &delegation_row_path, &metadata_path] {
        let mut snapshot: PersistedState = serde_json::from_value(initial.clone())
            .expect("the fixture metadata and session rows should decode");
        // Delegations are a normalized-table carrier, skipped by metadata
        // serde. Keep the exact fixture rows alongside each independent image.
        snapshot.delegations = (*inner.delegations).clone();
        let source = snapshot
            .into_inner()
            .expect("the initial fixture image should restore");
        persist_state(path, &source).expect("the independent fixture store should persist");
        assert_eq!(
            sqlite_table_ids(path, "delegations"),
            vec![delegation.id.clone(), mismatched_delegation.id.clone()],
            "both specimen rows must exist before either is corrupted"
        );
    }

    {
        let connection =
            rusqlite::Connection::open(&session_row_path).expect("sqlite state should open");
        connection
            .execute(
                "UPDATE sessions SET value_json = '{ not json' WHERE id = ?1",
                rusqlite::params![session_id],
            )
            .expect("session row should be corrupted");
    }
    let session_state = load_state(&session_row_path)
        .expect("one malformed session row should not fail startup")
        .expect("session-row state should exist");
    assert!(
        session_state
            .sessions
            .iter()
            .all(|record| record.session.id != session_id),
        "only the malformed session row should be skipped"
    );
    assert_eq!(session_state.sessions.len(), 2);
    persist_state(&session_row_path, &session_state)
        .expect("full persistence must preserve a quarantined session row");
    assert!(
        sqlite_table_ids(&session_row_path, "sessions").contains(&session_id),
        "a skipped session row must remain durable for recovery"
    );

    {
        let connection =
            rusqlite::Connection::open(&delegation_row_path).expect("sqlite state should open");
        connection
            .execute(
                "UPDATE delegations SET value_json = '{ not json' WHERE id = ?1",
                rusqlite::params![delegation.id],
            )
            .expect("delegation row should be corrupted");
        let mut mismatched_value =
            serde_json::to_value(&mismatched_delegation).expect("delegation should encode");
        mismatched_value["id"] = Value::String("delegation-embedded-other".to_owned());
        connection
            .execute(
                "UPDATE delegations SET value_json = ?2 WHERE id = ?1",
                rusqlite::params![
                    mismatched_delegation.id,
                    serde_json::to_string(&mismatched_value)
                        .expect("mismatched delegation should serialize")
                ],
            )
            .expect("delegation identity should be corrupted");
    }
    let delegation_state = load_state(&delegation_row_path)
        .expect("one malformed delegation row should not fail startup")
        .expect("delegation-row state should exist");
    assert!(
        delegation_state
            .delegations
            .iter()
            .all(|record| { record.id != delegation.id && record.id != mismatched_delegation.id }),
        "invalid delegation rows should be skipped"
    );
    assert_eq!(delegation_state.sessions.len(), 3);
    persist_state(&delegation_row_path, &delegation_state)
        .expect("full persistence must preserve quarantined delegation rows");
    let persisted_delegation_ids = sqlite_table_ids(&delegation_row_path, "delegations");
    assert!(persisted_delegation_ids.contains(&delegation.id));
    assert!(persisted_delegation_ids.contains(&mismatched_delegation.id));

    {
        let connection =
            rusqlite::Connection::open(&metadata_path).expect("sqlite state should open");
        connection
            .execute(
                "UPDATE state_metadata_units SET value_json = '{ not json' WHERE field_name = 'revision' AND item_key = ''",
                [],
            )
            .expect("metadata row should be corrupted");
    }
    let metadata_error = match load_state(&metadata_path) {
        Ok(_) => panic!("malformed metadata unit should fail startup load"),
        Err(error) => error,
    };
    let rendered = format!("{metadata_error:#}");
    assert!(
        rendered.contains("persisted state metadata units are invalid"),
        "{rendered}"
    );
    assert!(
        rendered.contains("Move or delete `termal.sqlite`"),
        "{rendered}"
    );
}

// Regression guard: `commit_session_created_locked` must route
// the persist work through the background channel rather than
// calling `persist_created_session` synchronously under the state
// mutex. Previously the mutex was held across a full SQLite
// transaction (connection open, schema-ensure, metadata + session
// upsert, commit with fsync) — every concurrent request that
// called `self.inner.lock()` blocked behind that I/O for 10-100 ms
// on slow disks.
//
// The sibling `persist_internal_locked` path has used the
// background channel since it was introduced; this test pins that
// the session-creation path shares the same contract. The
// crash-before-persist window is acceptable because a freshly-
// created `SessionRecord` has no user content (empty
// `messages: []`, no agent output) — see the commit message for
// the trade-off analysis.
#[test]
fn commit_session_created_locked_signals_background_persist_instead_of_blocking() {
    let (state, persist_rx) = test_app_state_with_live_persist_channel();
    let persistence_path = state.persistence_path.as_ref().to_path_buf();
    // Session record built under the same lock the caller would
    // hold, matching the real call site in `session/crud.rs`.
    let (revision, record_id) = {
        let mut inner = state.inner.lock().expect("state mutex poisoned");
        let record = inner.create_session(
            Agent::Claude,
            Some("persist-channel-signal test".to_owned()),
            "/tmp".to_owned(),
            None,
            None,
        );
        // `create_session` already called `push_session` internally
        // (see `state/inner_methods.rs`), so the record is in `inner.sessions`
        // at a known id — re-stamp it via `session_mut_by_index` to
        // mirror the real caller in `session/crud.rs`, which
        // overwrites the pushed slot with agent-specific field
        // defaults and then re-stamps so `collect_persist_delta`
        // picks up the rewrite on the next persist tick.
        let record_id = record.session.id.clone();
        let index = inner
            .find_session_index(&record_id)
            .expect("create_session should have pushed the record");
        let _ = inner.session_mut_by_index(index);
        let revision = state
            .commit_session_created_locked(&mut inner, &record)
            .expect("commit_session_created_locked should succeed");
        (revision, record_id)
    };

    // Primary assertion: the background channel received a `Delta`
    // wake. Reverting the fix (restoring the synchronous
    // `persist_created_session` call on every invocation) makes
    // the channel `try_recv` return `Err(Empty)` and this
    // assertion fails.
    let received = persist_rx
        .try_recv()
        .expect("commit_session_created_locked should have sent PersistRequest::Delta");
    // `PersistRequest` is a single-variant enum today; `matches!`
    // with an exhaustive pattern makes the assertion structural
    // (a future variant addition forces the reviewer to update
    // the test, which is the desired signal).
    assert!(matches!(received, PersistRequest::Delta));

    // Negative assertion: no synchronous state persist happened. Production
    // AppState construction opens the durable mailbox store and creates the
    // shared SQLite schema, while this lightweight test fixture deliberately
    // keeps that store disabled. Therefore an untouched database may either
    // have empty state tables or no state tables at all. A synchronous fallback
    // would necessarily create them and write both metadata and the session.
    let connection = open_sqlite_state_connection(&persistence_path)
        .expect("test SQLite state should remain readable");
    let app_state_table_exists = connection
        .query_row(
            "SELECT EXISTS(
                SELECT 1 FROM sqlite_master
                WHERE type = 'table' AND name = 'app_state'
            )",
            [],
            |row| row.get::<_, bool>(0),
        )
        .expect("app_state table state should read");
    let app_state_rows = if app_state_table_exists {
        connection
            .query_row("SELECT COUNT(*) FROM app_state", [], |row| {
                row.get::<_, u64>(0)
            })
            .expect("app_state row count should read")
    } else {
        0
    };
    let metadata_units_exist: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='state_metadata_units')",
        [], |row| row.get(0)).unwrap();
    let metadata_unit_rows: u64 = if metadata_units_exist {
        connection
            .query_row("SELECT count(*) FROM state_metadata_units", [], |row| {
                row.get(0)
            })
            .unwrap()
    } else {
        0
    };
    let sessions_table_exists = connection
        .query_row(
            "SELECT EXISTS(
                SELECT 1 FROM sqlite_master
                WHERE type = 'table' AND name = 'sessions'
            )",
            [],
            |row| row.get::<_, bool>(0),
        )
        .expect("sessions table state should read");
    let session_rows = if sessions_table_exists {
        connection
            .query_row("SELECT COUNT(*) FROM sessions", [], |row| {
                row.get::<_, u64>(0)
            })
            .expect("session row count should read")
    } else {
        0
    };
    assert_eq!(
        app_state_rows, 0,
        "synchronous fallback unexpectedly persisted app metadata"
    );
    assert_eq!(
        metadata_unit_rows, 0,
        "synchronous fallback unexpectedly persisted metadata units"
    );
    assert_eq!(
        session_rows, 0,
        "synchronous fallback unexpectedly persisted the created session"
    );

    // Sanity: the revision did advance (the pre-persist increment
    // is unchanged by the fix).
    assert_eq!(revision, 1);
    // Fixture sanity — the record id should follow the
    // `session-<n>` shape `StateInner::create_session` mints.
    // Phrased as a `starts_with` so a future change to
    // `StateInner::new()`'s `next_session_number` seed (or a move
    // to UUID-shaped ids) doesn't false-fail this assertion.
    assert!(
        record_id.starts_with("session-"),
        "record id should follow `session-<n>` shape, got: {record_id}"
    );
    // The state's guarded root removes the SQLite directory and sidecars
    // after `connection`, declared later, has closed them.
}

/// Regression: a session whose metadata knows a remote transcript length but
/// holds no local message rows must not abort startup.
///
/// Remote-proxy sessions are legitimately in this shape: the transcript lives
/// on the remote host, so `message_count` is known from proxy metadata while
/// zero `messages` rows exist locally. `load_persisted_session_tail` derived
/// its expected tail purely from `message_count` and `bail!`ed when the row
/// count disagreed, and that error propagates through `load_state` ->
/// `AppState::new_with_paths` -> `main`, so ONE such session made TermAl
/// refuse to boot. Absent local rows are a hydration state, not corruption.
#[test]
fn sqlite_startup_tolerates_remote_metadata_message_count_without_local_rows() {
    let state_root = TestTempRoot::create("termal-sqlite-proxy-boot");
    let path = state_root.join("termal.sqlite");
    let mut inner = StateInner::new();
    let session_id = inner
        .create_session(
            Agent::Claude,
            Some("Remote proxy".to_owned()),
            "/tmp".to_owned(),
            None,
            None,
        )
        .session
        .id;
    let session_index = inner
        .find_session_index(&session_id)
        .expect("created session should exist");
    {
        let record = inner
            .session_mut_by_index(session_index)
            .expect("created session should be mutable");
        // The remote-proxy shape: metadata knows the remote length, nothing
        // is hydrated locally. Well above SQLITE_SESSION_TAIL_MESSAGES (64)
        // so the loader computes a non-zero start_index and expects a tail.
        record.session.messages = (Vec::new()).into();
        record.session.message_count = 1408;
        record.session.messages_loaded = false;
        record.message_start_index = 0;
        record.message_positions = build_message_positions(&record.session.messages);
        record.remote_id = Some("remote-1".to_owned());
        record.remote_session_id = Some("remote-session-1".to_owned());
    }
    persist_state(&path, &inner).expect("remote-proxy metadata should persist");

    let loaded = load_state(&path)
        .expect("startup must not fail when a proxy transcript has no local rows")
        .expect("persisted state should exist");
    let loaded_index = loaded
        .find_session_index(&session_id)
        .expect("loaded session should exist");
    let loaded_record = &loaded.sessions[loaded_index];
    // The remote length is retained so the UI can still show a count, and the
    // session is reported as not locally hydrated rather than empty-and-loaded.
    assert_eq!(loaded_record.session.message_count, 1408);
    assert!(
        !loaded_record.session.messages_loaded,
        "a proxy with no local rows must not claim a fully loaded transcript"
    );
    assert!(
        loaded_record.session.messages.is_empty(),
        "no local rows exist, so no messages should be materialized"
    );
}

/// Regression: a persisted remote proxy can own a bounded, nonzero transcript
/// suffix without an overview blob. Startup must retain that bounded shape
/// without manufacturing the retired overview projection.
#[test]
fn sqlite_startup_tolerates_bounded_remote_proxy_suffix_without_overview() {
    let state_root = PersistTestRoot::new("bounded-remote-proxy-boot");
    let path = state_root.path().join("termal.sqlite");
    let mut inner = StateInner::new();
    let session_id = inner
        .create_session(
            Agent::Claude,
            Some("Bounded remote proxy".to_owned()),
            "/tmp".to_owned(),
            None,
            None,
        )
        .session
        .id;
    let session_index = inner
        .find_session_index(&session_id)
        .expect("created session should exist");
    {
        let record = inner
            .session_mut_by_index(session_index)
            .expect("created session should be mutable");
        record.session.messages = ((936..1000)
            .map(|position| Message::Text {
                attachments: Vec::new(),
                id: format!("remote-message-{position}"),
                timestamp: stamp_now(),
                author: Author::Assistant,
                text: format!("remote message {position}"),
                expanded_text: None,
                source: None,
            })
            .collect::<Vec<_>>())
        .into();
        record.session.message_count = 1000;
        record.session.messages_loaded = false;
        record.message_start_index = 936;
        record.message_positions = build_message_positions(&record.session.messages);
        record.remote_id = Some("remote-1".to_owned());
        record.remote_session_id = Some("remote-session-1".to_owned());
    }
    persist_state(&path, &inner).expect("bounded remote proxy should persist");
    {
        let connection =
            rusqlite::Connection::open(&path).expect("remote proxy database should reopen");
        let overview_count: u32 = connection
            .query_row(
                "SELECT COUNT(*)
                 FROM session_overviews
                 WHERE session_id = ?1",
                rusqlite::params![session_id],
                |row| row.get(0),
            )
            .expect("remote overview count should be queryable");
        assert_eq!(
            overview_count, 0,
            "remote proxies must not persist local overview blobs"
        );
    }

    let loaded = load_state(&path)
        .expect("bounded remote proxy suffix must not abort startup")
        .expect("persisted state should exist");
    let loaded_index = loaded
        .find_session_index(&session_id)
        .expect("loaded remote proxy should exist");
    let loaded_record = &loaded.sessions[loaded_index];
    assert_eq!(loaded_record.message_start_index, 936);
    assert_eq!(loaded_record.session.message_count, 1000);
    assert!(!loaded_record.session.messages_loaded);
    assert_eq!(loaded_record.session.messages.len(), 64);
    assert_eq!(
        loaded_record.session.messages.first().map(Message::id),
        Some("remote-message-936")
    );
    assert_eq!(
        loaded_record.session.messages.last().map(Message::id),
        Some("remote-message-999")
    );
}

/// Regression: one structurally invalid session row must not make otherwise
/// healthy sessions unreachable at startup.
///
/// This exercises three independent per-session failure boundaries that used
/// to propagate out of `load_state`: the SQLite row key disagreeing with the
/// embedded session id, persisted session-field validation, and malformed
/// message JSON. The invalid rows stay on disk for recovery, but none may be
/// presented as a healthy in-memory session.
#[test]
fn sqlite_startup_skips_invalid_session_rows_and_loads_valid_sessions() {
    let state_root = TestTempRoot::create("termal-sqlite-session-isolation");
    let path = state_root.join("termal.sqlite");
    let mut inner = StateInner::new();
    let valid_session_id = inner
        .create_session(
            Agent::Claude,
            Some("Valid".to_owned()),
            "/tmp".to_owned(),
            None,
            None,
        )
        .session
        .id;
    let mismatched_session_id = inner
        .create_session(
            Agent::Claude,
            Some("Mismatched".to_owned()),
            "/tmp".to_owned(),
            None,
            None,
        )
        .session
        .id;
    let invalid_settings_session_id = inner
        .create_session(
            Agent::Claude,
            Some("Invalid settings".to_owned()),
            "/tmp".to_owned(),
            None,
            None,
        )
        .session
        .id;
    let malformed_transcript_session_id = inner
        .create_session(
            Agent::Claude,
            Some("Malformed transcript".to_owned()),
            "/tmp".to_owned(),
            None,
            None,
        )
        .session
        .id;
    let mismatched_message_key_session_id = inner
        .create_session(
            Agent::Claude,
            Some("Mismatched message key".to_owned()),
            "/tmp".to_owned(),
            None,
            None,
        )
        .session
        .id;
    let partial_remote_identity_session_id = inner
        .create_session(
            Agent::Claude,
            Some("Partial remote identity".to_owned()),
            "/tmp".to_owned(),
            None,
            None,
        )
        .session
        .id;
    let malformed_index = inner
        .find_session_index(&malformed_transcript_session_id)
        .expect("malformed transcript fixture session should exist");
    push_message_on_record(
        inner
            .session_mut_by_index(malformed_index)
            .expect("malformed transcript fixture session should be mutable"),
        Message::Text {
            attachments: Vec::new(),
            id: "message-malformed".to_owned(),
            timestamp: "2026-07-30T00:00:00Z".to_owned(),
            author: Author::Assistant,
            text: "stored before corruption".to_owned(),
            expanded_text: None,
            source: None,
        },
    );
    let mismatched_message_index = inner
        .find_session_index(&mismatched_message_key_session_id)
        .expect("mismatched-message fixture session should exist");
    push_message_on_record(
        inner
            .session_mut_by_index(mismatched_message_index)
            .expect("mismatched-message fixture session should be mutable"),
        Message::Text {
            attachments: Vec::new(),
            id: "message-embedded-id".to_owned(),
            timestamp: "2026-07-30T00:00:00Z".to_owned(),
            author: Author::Assistant,
            text: "stored before key corruption".to_owned(),
            expanded_text: None,
            source: None,
        },
    );
    persist_state(&path, &inner).expect("session isolation fixture should persist");

    {
        let connection =
            rusqlite::Connection::open(&path).expect("session isolation fixture should reopen");
        let mismatched_json: String = connection
            .query_row(
                "SELECT value_json FROM sessions WHERE id = ?1",
                rusqlite::params![mismatched_session_id],
                |row| row.get(0),
            )
            .expect("mismatched fixture metadata should load");
        let mut mismatched_value: Value =
            serde_json::from_str(&mismatched_json).expect("fixture metadata should parse");
        mismatched_value["session"]["id"] = Value::String("session-embedded-other".to_owned());
        connection
            .execute(
                "UPDATE sessions SET value_json = ?2 WHERE id = ?1",
                rusqlite::params![
                    mismatched_session_id,
                    serde_json::to_string(&mismatched_value)
                        .expect("mismatched fixture metadata should serialize")
                ],
            )
            .expect("mismatched fixture metadata should update");

        let invalid_settings_json: String = connection
            .query_row(
                "SELECT value_json FROM sessions WHERE id = ?1",
                rusqlite::params![invalid_settings_session_id],
                |row| row.get(0),
            )
            .expect("invalid-settings fixture metadata should load");
        let mut invalid_settings_value: Value =
            serde_json::from_str(&invalid_settings_json).expect("fixture metadata should parse");
        invalid_settings_value["session"]["claudeApprovalMode"] = Value::Null;
        connection
            .execute(
                "UPDATE sessions SET value_json = ?2 WHERE id = ?1",
                rusqlite::params![
                    invalid_settings_session_id,
                    serde_json::to_string(&invalid_settings_value)
                        .expect("invalid-settings fixture metadata should serialize")
                ],
            )
            .expect("invalid-settings fixture metadata should update");

        connection
            .execute(
                "UPDATE messages SET value_json = '{'
                 WHERE session_id = ?1 AND message_id = 'message-malformed'",
                rusqlite::params![malformed_transcript_session_id],
            )
            .expect("malformed transcript fixture should update");
        connection
            .execute(
                "UPDATE messages SET message_id = 'message-row-id'
                 WHERE session_id = ?1 AND message_id = 'message-embedded-id'",
                rusqlite::params![mismatched_message_key_session_id],
            )
            .expect("message row key should update");

        let partial_remote_json: String = connection
            .query_row(
                "SELECT value_json FROM sessions WHERE id = ?1",
                rusqlite::params![partial_remote_identity_session_id],
                |row| row.get(0),
            )
            .expect("partial-remote fixture metadata should load");
        let mut partial_remote_value: Value =
            serde_json::from_str(&partial_remote_json).expect("fixture metadata should parse");
        partial_remote_value["remoteId"] = Value::String("remote-without-session".to_owned());
        connection
            .execute(
                "UPDATE sessions SET value_json = ?2 WHERE id = ?1",
                rusqlite::params![
                    partial_remote_identity_session_id,
                    serde_json::to_string(&partial_remote_value)
                        .expect("partial-remote fixture metadata should serialize")
                ],
            )
            .expect("partial-remote fixture metadata should update");
    }

    let loaded = load_state(&path)
        .expect("one invalid session must not abort startup")
        .expect("persisted state should exist");
    assert!(
        loaded.find_session_index(&valid_session_id).is_some(),
        "the valid sibling session must remain reachable"
    );
    for invalid_session_id in [
        &mismatched_session_id,
        &invalid_settings_session_id,
        &malformed_transcript_session_id,
        &mismatched_message_key_session_id,
        &partial_remote_identity_session_id,
    ] {
        assert!(
            loaded.find_session_index(invalid_session_id).is_none(),
            "invalid session `{invalid_session_id}` must be skipped rather than presented as healthy"
        );
    }
    persist_state(&path, &loaded)
        .expect("full persistence must preserve every quarantined session row");
    let stored_session_ids = sqlite_table_ids(&path, "sessions");
    for invalid_session_id in [
        &mismatched_session_id,
        &invalid_settings_session_id,
        &malformed_transcript_session_id,
        &mismatched_message_key_session_id,
        &partial_remote_identity_session_id,
    ] {
        assert!(
            stored_session_ids.contains(invalid_session_id),
            "quarantined session `{invalid_session_id}` must stay on disk"
        );
    }
}

#[test]
fn session_role_persists_across_sqlite_restart_and_legacy_sessions_without_role_open_normally() {
    let state_root = PersistTestRoot::new("session-role-restart");
    let persistence_path = state_root.path().join("termal.sqlite");
    let templates_path = state_root.path().join("orchestrators.json");
    let session_id;

    // 1. Set role, shut down persist worker, and verify restart restores it.
    {
        let state = AppState::new_with_paths(
            state_root.path().to_string_lossy().into_owned(),
            persistence_path.clone(),
            templates_path.clone(),
        )
        .expect("initial AppState should boot");
        session_id = state
            .create_session(CreateSessionRequest {
                gemini_inherited_effort: None,
                gemini_requested_effort: None,
                kimi_approval_mode: None,
                kimi_mode: None,
                opencode_approval_mode: None,
                agent: Some(Agent::Codex),
                name: Some("Coord".to_owned()),
                workdir: Some(state_root.path().to_string_lossy().into_owned()),
                project_id: None,
                model: None,
                approval_policy: None,
                reasoning_effort: None,
                sandbox_mode: None,
                cursor_mode: None,
                claude_approval_mode: None,
                claude_effort: None,
                gemini_approval_mode: None,
            })
            .expect("session should be created")
            .session_id;
        state
            .update_session_settings(
                &session_id,
                UpdateSessionSettingsRequest {
                    role: Some(Some("Team Coordinator".to_owned())),
                    ..UpdateSessionSettingsRequest::default()
                },
            )
            .expect("setting session role should succeed");
        state.shutdown_persist_blocking();
    }

    // 2. Restart from SQLite, verify restored value, then edit role.
    {
        let reloaded = AppState::new_with_paths(
            state_root.path().to_string_lossy().into_owned(),
            persistence_path.clone(),
            templates_path.clone(),
        )
        .expect("restarted AppState should load persisted role");
        let summary = reloaded.summary_snapshot();
        let session = summary
            .sessions
            .iter()
            .find(|entry| entry.id == session_id)
            .expect("reloaded session should exist");
        assert_eq!(session.role.as_deref(), Some("Team Coordinator"));

        reloaded
            .update_session_settings(
                &session_id,
                UpdateSessionSettingsRequest {
                    role: Some(Some("Release Owner".to_owned())),
                    ..UpdateSessionSettingsRequest::default()
                },
            )
            .expect("editing session role should succeed");
        reloaded.shutdown_persist_blocking();
    }

    // 3. Restart from SQLite, verify edited value, then clear role.
    {
        let reloaded = AppState::new_with_paths(
            state_root.path().to_string_lossy().into_owned(),
            persistence_path.clone(),
            templates_path.clone(),
        )
        .expect("restarted AppState should load edited role");
        let summary = reloaded.summary_snapshot();
        let session = summary
            .sessions
            .iter()
            .find(|entry| entry.id == session_id)
            .expect("reloaded session should exist");
        assert_eq!(session.role.as_deref(), Some("Release Owner"));

        reloaded
            .update_session_settings(
                &session_id,
                UpdateSessionSettingsRequest {
                    role: Some(None),
                    ..UpdateSessionSettingsRequest::default()
                },
            )
            .expect("clearing session role should succeed");
        reloaded.shutdown_persist_blocking();
    }

    // 4. Restart from SQLite and verify cleared role stays None and omitted.
    {
        let reloaded = AppState::new_with_paths(
            state_root.path().to_string_lossy().into_owned(),
            persistence_path.clone(),
            templates_path.clone(),
        )
        .expect("restarted AppState should load cleared role");
        let summary = reloaded.summary_snapshot();
        let session = summary
            .sessions
            .iter()
            .find(|entry| entry.id == session_id)
            .expect("reloaded session should exist");
        assert_eq!(session.role, None);
        let serialized = serde_json::to_value(session).expect("summary should serialize");
        assert!(serialized.get("role").is_none());

        // 5. Legacy persisted sessions with no `role` key open normally.
        let inner = reloaded.inner.lock().expect("state mutex poisoned");
        let mut legacy_encoded = persisted_state_value(&inner);
        drop(inner);
        let sessions = legacy_encoded
            .get_mut("sessions")
            .and_then(Value::as_array_mut)
            .expect("persisted state should contain sessions array");
        for entry in sessions.iter_mut() {
            if let Some(session_obj) = entry.get_mut("session").and_then(Value::as_object_mut) {
                session_obj.remove("role");
            }
        }
        let legacy_loaded = state_inner_from_persisted_value(legacy_encoded)
            .expect("existing sessions without a role field must open normally");
        let legacy_index = legacy_loaded
            .find_session_index(&session_id)
            .expect("legacy session should be present");
        assert_eq!(legacy_loaded.sessions[legacy_index].session.role, None);
        reloaded.shutdown_persist_blocking();
    }
}

#[test]
fn sqlite_state_and_coordination_connections_configure_bounded_cache_size() {
    let root = TestTempRoot::create("sqlite-cache-size-pragmas");
    let state_path = root.path().join("termal.sqlite");
    let coord_path = root.path().join("coordination.sqlite");

    let cache_size = |connection: &rusqlite::Connection| -> i64 {
        connection
            .query_row("PRAGMA cache_size", [], |row| row.get(0))
            .expect("PRAGMA cache_size should read")
    };
    let foreign_keys = |connection: &rusqlite::Connection| -> i64 {
        connection
            .query_row("PRAGMA foreign_keys", [], |row| row.get(0))
            .expect("PRAGMA foreign_keys should read")
    };
    let journal_mode = |connection: &rusqlite::Connection| -> String {
        connection
            .query_row("PRAGMA journal_mode", [], |row| row.get(0))
            .expect("PRAGMA journal_mode should read")
    };

    // State connection via persist connection cache (schema setup + configure).
    let mut cache = SqlitePersistConnectionCache::new();
    let state_conn = cache
        .connection_for(&state_path)
        .expect("state cache should open and configure state db");
    assert_eq!(cache_size(state_conn), SQLITE_STATE_CACHE_SIZE_KIB);
    assert_eq!(foreign_keys(state_conn), 1);
    assert_eq!(journal_mode(state_conn).to_ascii_lowercase(), "wal");
    drop(cache);

    // Direct state connection opener.
    let direct_state =
        open_sqlite_state_connection(&state_path).expect("direct state opener should succeed");
    assert_eq!(cache_size(&direct_state), SQLITE_STATE_CACHE_SIZE_KIB);
    assert_eq!(foreign_keys(&direct_state), 1);
    drop(direct_state);

    // Read-only state connection opener.
    let read_conn = open_sqlite_state_read_connection(&state_path)
        .expect("read-only state opener should succeed");
    assert_eq!(cache_size(&read_conn), SQLITE_READ_CACHE_SIZE_KIB);
    assert_eq!(
        read_conn
            .query_row("PRAGMA query_only", [], |row| row.get::<_, i64>(0))
            .expect("PRAGMA query_only should read"),
        1
    );
    drop(read_conn);

    // Coordination connections: bootstrap, MailboxStore, CoordinationBoardStore.
    let boot_coord = bootstrap_coordination_database(&coord_path)
        .expect("coordination bootstrap should succeed");
    assert_eq!(cache_size(&boot_coord), SQLITE_STATE_CACHE_SIZE_KIB);
    assert_eq!(foreign_keys(&boot_coord), 1);
    assert_eq!(journal_mode(&boot_coord).to_ascii_lowercase(), "wal");
    drop(boot_coord);

    let mailbox_store = MailboxStore::open(&coord_path).expect("MailboxStore should open");
    assert_eq!(
        cache_size(&mailbox_store.connection().expect("mailbox connection")),
        SQLITE_STATE_CACHE_SIZE_KIB
    );
    drop(mailbox_store);

    let board_store =
        CoordinationBoardStore::open(&coord_path).expect("CoordinationBoardStore should open");
    assert_eq!(
        cache_size(&board_store.connection().expect("board connection")),
        SQLITE_STATE_CACHE_SIZE_KIB
    );
}

#[test]
fn sqlite_configured_cache_size_reuses_pages_across_multi_megabyte_reads() {
    // Bundled `libsqlite3-sys` compiles with `-DSQLITE_ENABLE_MEMORY_MANAGEMENT`,
    // which shares a single process-global `pcache1.grp.lru` list across every
    // SQLite connection in the process (`pcache1.separateCache = 0`). Under
    // parallel `cargo test`, another test scanning a >2 MiB database on a
    // default-cache connection steals unpinned pages from this connection
    // between scans. Run the page-cache assertions in an isolated child of this
    // test binary so no unrelated connection shares `pcache1.grp`.
    const ISOLATED_ENV: &str = "TERMAL_TEST_SQLITE_CACHE_REUSE_ISOLATED";
    if std::env::var_os(ISOLATED_ENV).is_none() {
        let output = std::process::Command::new(
            std::env::current_exe().expect("resolve current test executable"),
        )
        .args([
            "--exact",
            "tests::persist::sqlite_configured_cache_size_reuses_pages_across_multi_megabyte_reads",
            "--nocapture",
        ])
        .env(ISOLATED_ENV, "1")
        .output()
        .expect("spawn isolated sqlite cache reuse check");
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success() && stdout.contains("test result: ok. 1 passed; 0 failed"),
            "isolated sqlite cache reuse check failed (status={}):\nstdout:\n{stdout}\nstderr:\n{stderr}",
            output.status,
        );
        return;
    }

    let root = TestTempRoot::create("sqlite-cache-size-reuse");
    let db_path = root.path().join("fixture.sqlite");

    // Build a ~6 MiB table (comfortably above SQLite's 2 MiB default cache and
    // comfortably inside both our 16 MiB read cache and 64 MiB state cache).
    {
        let mut conn = open_sqlite_state_connection(&db_path).expect("fixture open");
        conn.execute_batch(
            "CREATE TABLE payload_pages (id INTEGER PRIMARY KEY, body BLOB NOT NULL);",
        )
        .expect("create table");
        let tx = conn.transaction().expect("begin fixture populate");
        let chunk = vec![0x5Au8; 3_800];
        let mut insert = tx
            .prepare("INSERT INTO payload_pages(body) VALUES(?1)")
            .expect("prepare insert");
        for _ in 0..1_600 {
            insert.execute([&chunk]).expect("insert chunk");
        }
        drop(insert);
        tx.commit().expect("commit fixture");
    }

    let db_cache_stats = |conn: &rusqlite::Connection, reset: bool| -> (i32, i32) {
        let mut hit = 0;
        let mut miss = 0;
        let mut hiwtr = 0;
        let flag = i32::from(reset);
        // SAFETY: `conn.handle()` is exclusively borrowed by this test thread.
        unsafe {
            let db = conn.handle();
            assert_eq!(
                rusqlite::ffi::sqlite3_db_status(
                    db,
                    rusqlite::ffi::SQLITE_DBSTATUS_CACHE_HIT,
                    &mut hit,
                    &mut hiwtr,
                    flag,
                ),
                rusqlite::ffi::SQLITE_OK
            );
            assert_eq!(
                rusqlite::ffi::sqlite3_db_status(
                    db,
                    rusqlite::ffi::SQLITE_DBSTATUS_CACHE_MISS,
                    &mut miss,
                    &mut hiwtr,
                    flag,
                ),
                rusqlite::ffi::SQLITE_OK
            );
        }
        (hit, miss)
    };
    let full_scan = |conn: &rusqlite::Connection| -> i64 {
        conn.query_row("SELECT SUM(length(body)) FROM payload_pages", [], |row| {
            row.get(0)
        })
        .expect("full scan should succeed")
    };

    // 1. Long-lived state connection (64 MiB): repeat reads AND repeat writes
    // reuse SQLite's connection page cache with zero cache misses.
    let mut state_conn = open_sqlite_state_connection(&db_path).expect("state reopen");
    assert_eq!(full_scan(&state_conn), 1_600 * 3_800);
    let (_, warm_misses) = db_cache_stats(&state_conn, true);
    assert!(
        warm_misses > 1_000,
        "fixture should span >1000 pages: {warm_misses}"
    );
    assert_eq!(full_scan(&state_conn), 1_600 * 3_800);
    let (reuse_hits, reuse_misses) = db_cache_stats(&state_conn, true);
    assert_eq!(
        reuse_misses, 0,
        "configured 64 MiB cache must reuse all pages on repeat 6 MiB scan"
    );
    assert!(
        reuse_hits > 1_000,
        "expected >1000 cache hits, got {reuse_hits}"
    );
    let repeated_write_and_read = |conn: &mut rusqlite::Connection, byte: u8| {
        let updated = vec![byte; 3_800];
        let tx = conn.transaction().expect("begin repeated write tx");
        {
            let mut stmt = tx
                .prepare("UPDATE payload_pages SET body = ?1 WHERE id % 2 = ?2")
                .expect("prepare update");
            stmt.execute(rusqlite::params![&updated, i64::from(byte % 2)])
                .expect("execute update");
        }
        tx.commit().expect("commit repeated write tx");
        assert_eq!(full_scan(conn), 1_600 * 3_800);
    };
    // Warm dirty/WAL write paths once, then verify repeated multi-MiB writes + reads
    // hit zero cache misses on the 64 MiB connection.
    repeated_write_and_read(&mut state_conn, 0x61);
    let _ = db_cache_stats(&state_conn, true);
    repeated_write_and_read(&mut state_conn, 0x62);
    repeated_write_and_read(&mut state_conn, 0x63);
    let (write_reuse_hits, write_reuse_misses) = db_cache_stats(&state_conn, true);
    assert_eq!(
        write_reuse_misses, 0,
        "configured 64 MiB cache must reuse all pages across repeated multi-MiB writes and reads"
    );
    assert!(
        write_reuse_hits > 2_000,
        "expected >2000 cache hits across repeated writes and reads, got {write_reuse_hits}"
    );
    drop(state_conn);

    // 2. Read-only connection (16 MiB): second scan is also 100% cache hits.
    let read_conn = open_sqlite_state_read_connection(&db_path).expect("read reopen");
    assert_eq!(full_scan(&read_conn), 1_600 * 3_800);
    let _ = db_cache_stats(&read_conn, true);
    assert_eq!(full_scan(&read_conn), 1_600 * 3_800);
    let (read_hits, read_misses) = db_cache_stats(&read_conn, true);
    assert_eq!(
        read_misses, 0,
        "configured 16 MiB read cache must reuse all pages on repeat 6 MiB scan"
    );
    assert!(
        read_hits > 1_000,
        "expected >1000 read cache hits, got {read_hits}"
    );
    drop(read_conn);

    // 3. Control: default 2 MiB cache (-2000) thrashes on both repeated reads
    // and repeated writes against the exact same 6 MiB fixture.
    let mut default_conn = rusqlite::Connection::open(&db_path).expect("default reopen");
    default_conn
        .execute_batch("PRAGMA cache_size = -2000;")
        .expect("set default 2 MiB cache");
    assert_eq!(full_scan(&default_conn), 1_600 * 3_800);
    let _ = db_cache_stats(&default_conn, true);
    assert_eq!(full_scan(&default_conn), 1_600 * 3_800);
    let (_, default_misses) = db_cache_stats(&default_conn, true);
    assert!(
        default_misses > 1_000,
        "2 MiB default cache should thrash on repeat 6 MiB scan, got {default_misses} misses"
    );
    repeated_write_and_read(&mut default_conn, 0x64);
    let _ = db_cache_stats(&default_conn, true);
    repeated_write_and_read(&mut default_conn, 0x65);
    let (_, default_write_misses) = db_cache_stats(&default_conn, true);
    assert!(
        default_write_misses > 1_000,
        "2 MiB default cache should thrash on repeated multi-MiB writes/reads, got {default_write_misses} misses"
    );
}
