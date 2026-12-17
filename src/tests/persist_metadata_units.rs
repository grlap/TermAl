//! Normalized metadata storage contracts on disposable SQLite stores.
//! The legacy DDL is frozen independently of current production constants.
//! No live store, provider runtime, sleep or elapsed-time assertion is used.

use super::*;

#[path = "persist_metadata_units_repair.rs"]
mod repair;

#[path = "persist_metadata_capture.rs"]
mod capture;

#[path = "persist_metadata_units_compact_cache.rs"]
mod compact_cache;

fn metadata_units_connection(fixture: &FenceFixture) -> &rusqlite::Connection {
    fixture.cache.connection.as_ref().unwrap()
}

fn metadata_units_seed_legacy(connection: &rusqlite::Connection, metadata: &PersistedState) {
    let mut legacy = serde_json::to_value(metadata).unwrap();
    legacy
        .as_object_mut()
        .unwrap()
        .remove("engramSessionObligations");
    legacy.as_object_mut().unwrap().remove("remoteTestRunFacts");
    connection
        .execute_batch(include_str!("fixtures/state_schema2.sql"))
        .unwrap();
    connection
        .execute(
            "INSERT INTO meta(key,value) VALUES('schema_version','2')",
            [],
        )
        .unwrap();
    connection
        .execute(
            "INSERT INTO meta(key,value) VALUES('prompt_history_storage_version','1')",
            [],
        )
        .unwrap();
    seed_federation_host_identity(connection).unwrap();
    connection
        .execute(
            "INSERT INTO app_state(key,value_json) VALUES(?1,?2)",
            rusqlite::params![SQLITE_METADATA_KEY, serde_json::to_string(&legacy).unwrap()],
        )
        .unwrap();
}

fn metadata_units_metadata(connection: &rusqlite::Connection) -> PersistedState {
    serde_json::from_str(&read_persisted_metadata_json(connection).unwrap().unwrap()).unwrap()
}

fn metadata_units_version(connection: &rusqlite::Connection) -> String {
    required_state_meta_value(connection, "schema_version").unwrap()
}

fn metadata_units_audit(connection: &rusqlite::Connection) {
    connection.execute_batch("
        CREATE TEMP TABLE metadata_unit_audit(field_name TEXT, item_key TEXT, operation TEXT, bytes INTEGER);
        CREATE TEMP TRIGGER metadata_unit_insert AFTER INSERT ON state_metadata_units BEGIN
          INSERT INTO metadata_unit_audit VALUES(new.field_name,new.item_key,'insert',length(CAST(new.value_json AS BLOB)));
        END;
        CREATE TEMP TRIGGER metadata_unit_update AFTER UPDATE ON state_metadata_units BEGIN
          INSERT INTO metadata_unit_audit VALUES(new.field_name,new.item_key,'update',length(CAST(new.value_json AS BLOB)));
        END;
        CREATE TEMP TRIGGER metadata_unit_delete AFTER DELETE ON state_metadata_units BEGIN
          INSERT INTO metadata_unit_audit VALUES(old.field_name,old.item_key,'delete',0);
        END;
        CREATE TEMP TRIGGER forbid_app_state_insert BEFORE INSERT ON app_state BEGIN
          SELECT RAISE(ABORT,'global-app-state-write');
        END;
        CREATE TEMP TRIGGER forbid_app_state_update BEFORE UPDATE ON app_state BEGIN
          SELECT RAISE(ABORT,'global-app-state-write');
        END;
        CREATE TEMP TRIGGER forbid_app_state_delete BEFORE DELETE ON app_state BEGIN
          SELECT RAISE(ABORT,'global-app-state-write');
        END;
    ").unwrap();
}

fn metadata_units_audit_count(connection: &rusqlite::Connection) -> u64 {
    connection
        .query_row("SELECT count(*) FROM metadata_unit_audit", [], |row| {
            row.get(0)
        })
        .unwrap()
}

fn metadata_units_session(fixture: &FenceFixture) -> String {
    fixture
        .inner
        .lock()
        .unwrap()
        .create_session(
            Agent::Codex,
            Some("original".into()),
            fixture.root.path().to_string_lossy().into_owned(),
            None,
            None,
        )
        .session
        .id
}

fn metadata_units_message(inner: &mut StateInner, session_id: &str, text: &str) -> String {
    let id = inner.next_message_id();
    let index = inner.find_session_index(session_id).unwrap();
    let record = inner.session_mut_by_index(index).unwrap();
    record.session.messages.push(Message::Text {
        id: id.clone(),
        timestamp: stamp_now(),
        author: Author::You,
        text: text.into(),
        attachments: Vec::new(),
        expanded_text: None,
        source: None,
    });
    record.session.message_count = record.session.messages.len() as u32;
    record.session.messages_loaded = true;
    record.message_positions = build_message_positions(&record.session.messages);
    id
}

#[test]
fn metadata_units_fresh_store_reloads_exact_counters_and_session_content() {
    let mut fixture = FenceFixture::new();
    let id = metadata_units_session(&fixture);
    let (message_id, next_session, next_message) = {
        let mut inner = fixture.inner.lock().unwrap();
        let message_id = metadata_units_message(&mut inner, &id, "first\nżółw 🐢");
        inner.revision = 41;
        (
            message_id,
            inner.next_session_number,
            inner.next_message_number,
        )
    };
    fixture.write(&fixture.collect()).unwrap();
    let connection = metadata_units_connection(&fixture);
    assert_eq!(metadata_units_version(connection), SQLITE_SCHEMA_VERSION);
    let legacy_rows: u64 = connection
        .query_row("SELECT count(*) FROM app_state", [], |row| row.get(0))
        .unwrap();
    assert_eq!(
        legacy_rows, 0,
        "fresh writes use only normalized metadata authority"
    );
    let loaded = load_state(&fixture.root.path().join("termal.sqlite"))
        .unwrap()
        .unwrap();
    assert_eq!(loaded.revision, 41);
    assert_eq!(loaded.next_session_number, next_session);
    assert_eq!(loaded.next_message_number, next_message);
    let record = &loaded.sessions[loaded.find_session_index(&id).unwrap()];
    assert_eq!(record.session.name, "original");
    assert_eq!(record.session.messages[0].id(), message_id);
    match &record.session.messages[0] {
        Message::Text { text, .. } => assert_eq!(text, "first\nżółw 🐢"),
        _ => panic!("text record was not restored"),
    }
}

#[test]
fn metadata_units_primary2_migration_preserves_raw_values_and_legacy_image() {
    let connection = rusqlite::Connection::open_in_memory().unwrap();
    let mut inner = StateInner::new();
    inner.revision = 73;
    inner.next_session_number = 410;
    inner.next_message_number = u64::MAX - 5;
    inner
        .ignored_discovered_codex_thread_ids
        .insert("kept-thread".into());
    let metadata = PersistedState::metadata_from_inner(&inner);
    metadata_units_seed_legacy(&connection, &metadata);
    let before: String = connection
        .query_row(
            "SELECT value_json FROM app_state WHERE key=?1",
            [SQLITE_METADATA_KEY],
            |row| row.get(0),
        )
        .unwrap();
    let loaded = ensure_sqlite_state_schema_for_load(&connection)
        .unwrap()
        .unwrap();
    assert_eq!(metadata_units_version(&connection), SQLITE_SCHEMA_VERSION);
    assert_eq!(
        serde_json::to_value(&loaded).unwrap(),
        serde_json::to_value(&metadata).unwrap()
    );
    let retained: String = connection
        .query_row(
            "SELECT value_json FROM app_state WHERE key=?1",
            [SQLITE_METADATA_KEY],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        retained, before,
        "the legacy row is provenance, never a hot mirror"
    );
    assert_eq!(
        metadata_counter(
            &read_metadata_units(&connection).unwrap(),
            "nextMessageNumber"
        )
        .unwrap(),
        u64::MAX - 5
    );
    ensure_sqlite_state_schema_for_load(&connection).unwrap();
}

#[test]
fn metadata_units_migration_failure_before_marker_rolls_back_every_unit() {
    let connection = rusqlite::Connection::open_in_memory().unwrap();
    metadata_units_seed_legacy(
        &connection,
        &PersistedState::metadata_from_inner(&StateInner::new()),
    );
    let image: String = connection
        .query_row("SELECT value_json FROM app_state", [], |row| row.get(0))
        .unwrap();
    connection
        .execute_batch(
            "CREATE TEMP TRIGGER reject_migration_marker BEFORE UPDATE OF value ON meta
        WHEN old.key='schema_version' BEGIN SELECT RAISE(ABORT,'migration-marker-fault'); END;",
        )
        .unwrap();
    let error = migrate_metadata_units(&connection).unwrap_err();
    assert!(format!("{error:#}").contains("migration-marker-fault"));
    assert_eq!(metadata_units_version(&connection), "2");
    assert!(
        !sqlite_state_user_table_names(&connection)
            .unwrap()
            .contains("state_metadata_units")
    );
    let after: String = connection
        .query_row("SELECT value_json FROM app_state", [], |row| row.get(0))
        .unwrap();
    assert_eq!(image, after);
    connection
        .execute_batch("DROP TRIGGER reject_migration_marker;")
        .unwrap();
    ensure_sqlite_state_schema_for_load(&connection).unwrap();
    assert_eq!(metadata_units_version(&connection), SQLITE_SCHEMA_VERSION);
}

#[test]
fn metadata_units_uncommitted_migration_ddl_disappears_after_connection_loss() {
    let root = TestTempRoot::create("metadata-migration-interruption");
    let path = root.path().join("termal.sqlite");
    {
        let connection = rusqlite::Connection::open(&path).unwrap();
        metadata_units_seed_legacy(
            &connection,
            &PersistedState::metadata_from_inner(&StateInner::new()),
        );
        connection.execute_batch("BEGIN IMMEDIATE;").unwrap();
        connection
            .execute_batch(SQLITE_METADATA_UNITS_SCHEMA)
            .unwrap();
        connection
            .execute(
                "INSERT INTO state_metadata_units VALUES('partial','','value','1')",
                [],
            )
            .unwrap();
        // SQLite connection teardown rolls back an uncommitted migration,
        // exercising the same durable boundary as a pre-commit process loss.
    }
    let connection = rusqlite::Connection::open(&path).unwrap();
    assert_eq!(metadata_units_version(&connection), "2");
    assert!(
        !sqlite_state_user_table_names(&connection)
            .unwrap()
            .contains("state_metadata_units")
    );
    ensure_sqlite_state_schema_for_load(&connection).unwrap();
}

#[test]
fn metadata_collection_capture_skips_unchanged_collections() {
    let mut fixture = FenceFixture::new();
    {
        let mut inner = fixture.inner.lock().unwrap();
        inner.ignored_discovered_codex_thread_ids = (0..256)
            .map(|index| format!("unchanged-thread-{index}"))
            .collect();
        inner.pending_coordination_scope_deletions = (0..256)
            .map(|index| format!("unchanged-scope-{index}"))
            .collect();
    }
    fixture.write(&fixture.collect()).unwrap();
    fixture.wait_record("changed-wait");

    let observer = Arc::new(PersistObserver::default());
    let scope = observer.begin_at(std::time::Instant::now());
    let _delta = fixture.collect();
    scope.finish(true, &PersistTickTimings::default());
    let snapshot = observer.snapshot_at(std::time::Instant::now());
    let root_values = [
        "federation",
        "codex",
        "preferences",
        "engramSessionObligations",
        "testRunCardsEpoch",
    ];
    let cloned = &snapshot.recent[0].counts.metadata_cloned_fields;
    assert_eq!(
        cloned
            .iter()
            .copied()
            .filter(|field| root_values.contains(field))
            .collect::<Vec<_>>(),
        Vec::<&str>::new(),
        "unchanged federation, codex, preferences, engramSessionObligations, and testRunCardsEpoch stay omitted on locked capture"
    );
    assert_eq!(
        cloned
            .iter()
            .copied()
            .filter(|field| !root_values.contains(field))
            .collect::<Vec<_>>(),
        vec!["delegationWaits"],
        "locked capture must clone only the changed collection"
    );
}

#[test]
fn metadata_units_revision_only_and_unchanged_ticks_never_write_app_state() {
    let mut fixture = FenceFixture::new();
    fixture.write(&fixture.collect()).unwrap();
    metadata_units_audit(metadata_units_connection(&fixture));
    fixture.write(&fixture.collect()).unwrap();
    assert_eq!(
        metadata_units_audit_count(metadata_units_connection(&fixture)),
        0
    );
    fixture.inner.lock().unwrap().revision += 1;
    fixture.write(&fixture.collect()).unwrap();
    let connection = metadata_units_connection(&fixture);
    let fields: Vec<String> = connection
        .prepare("SELECT field_name FROM metadata_unit_audit")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(fields, vec!["revision"]);
}

#[test]
fn metadata_units_prompt_and_session_mutations_write_only_small_units() {
    let mut fixture = FenceFixture::new();
    let id = metadata_units_session(&fixture);
    fixture.write(&fixture.collect()).unwrap();
    metadata_units_audit(metadata_units_connection(&fixture));
    {
        let mut inner = fixture.inner.lock().unwrap();
        metadata_units_message(&mut inner, &id, "ordinary prompt");
        let index = inner.find_session_index(&id).unwrap();
        inner.session_mut_by_index(index).unwrap().session.name = "renamed".into();
        inner.revision += 1;
    }
    fixture.write(&fixture.collect()).unwrap();
    let connection = metadata_units_connection(&fixture);
    let forbidden: u64 = connection
        .query_row(
            "SELECT count(*) FROM metadata_unit_audit
        WHERE field_name NOT IN ('revision','nextSessionNumber','nextMessageNumber')",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(forbidden, 0);
    let bytes: u64 = connection
        .query_row(
            "SELECT coalesce(sum(bytes),0) FROM metadata_unit_audit",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(bytes < 64, "counter writes must stay small: {bytes}");
    assert_eq!(
        metadata_units_metadata(connection).next_message_number,
        fixture.inner.lock().unwrap().next_message_number
    );
}

#[test]
fn metadata_units_one_collection_entry_and_deletion_are_independent() {
    let mut fixture = FenceFixture::new();
    // Modeled collection, not a measured production field-size distribution.
    fixture
        .inner
        .lock()
        .unwrap()
        .ignored_discovered_codex_thread_ids = (0..3000)
        .map(|index| format!("thread-{index:05}"))
        .collect();
    fixture.write(&fixture.collect()).unwrap();
    metadata_units_audit(metadata_units_connection(&fixture));
    fixture
        .inner
        .lock()
        .unwrap()
        .ignored_discovered_codex_thread_ids
        .insert("thread-zzzzz".into());
    fixture.write(&fixture.collect()).unwrap();
    let connection = metadata_units_connection(&fixture);
    let bytes: u64 = connection
        .query_row(
            "SELECT coalesce(sum(bytes),0) FROM metadata_unit_audit",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(
        bytes < 512,
        "one entry must not rewrite the modeled collection: {bytes}"
    );
    connection
        .execute("DELETE FROM metadata_unit_audit", [])
        .unwrap();
    fixture
        .inner
        .lock()
        .unwrap()
        .ignored_discovered_codex_thread_ids
        .remove("thread-zzzzz");
    fixture.write(&fixture.collect()).unwrap();
    let connection = metadata_units_connection(&fixture);
    let deletes: u64 = connection
        .query_row(
            "SELECT count(*) FROM metadata_unit_audit
        WHERE field_name='ignoredDiscoveredCodexThreadIds' AND operation='delete'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(deletes, 1);
    assert_eq!(
        metadata_units_metadata(connection)
            .ignored_discovered_codex_thread_ids
            .len(),
        3000
    );
}

#[test]
fn metadata_units_order_duplicates_empty_and_object_keys_round_trip() {
    let original = json!({"ordered":[{"id":"same"},{"id":"same"},{"id":"third"}],
        "empty":[],"emptyMap":{},"map":{"":"empty-key","a/b":"slash","żółw":"🐢"},"nullable":null});
    let units = metadata_value_to_units(original.clone()).unwrap();
    assert_eq!(metadata_units_to_value(&units).unwrap(), original);
}

#[test]
fn metadata_units_durable_counter_floor_survives_deletion_and_stale_snapshot() {
    let mut fixture = FenceFixture::new();
    let id = metadata_units_session(&fixture);
    fixture.write(&fixture.collect()).unwrap();
    let stale = fixture.collect();
    {
        let mut inner = fixture.inner.lock().unwrap();
        inner.next_session_number = 900;
        inner.next_message_number = 8000;
        inner.revision = 700;
        let index = inner.find_session_index(&id).unwrap();
        inner.remove_session_at(index).unwrap();
    }
    fixture.write(&fixture.collect()).unwrap();
    assert!(format!("{:#}", fixture.write(&stale).unwrap_err()).contains("stale"));
    let connection =
        open_sqlite_state_connection_unconfigured(&fixture.root.path().join("termal.sqlite"))
            .unwrap();
    let metadata = metadata_units_metadata(&connection);
    assert_eq!(metadata.next_session_number, 900);
    assert_eq!(metadata.next_message_number, 8000);
    assert_eq!(metadata.revision, 700);
}

#[test]
fn metadata_units_materialized_identities_raise_older_counter_snapshot() {
    let mut fixture = FenceFixture::new();
    let id = metadata_units_session(&fixture);
    {
        let mut inner = fixture.inner.lock().unwrap();
        metadata_units_message(&mut inner, &id, "kept");
    }
    let mut delta = fixture.collect();
    delta.changed_sessions[0].session.id = "session-700".into();
    if let Message::Text { id, .. } = &mut delta.changed_sessions[0].session.messages[0] {
        *id = "message-6000".into();
    }
    fixture.write(&delta).unwrap();
    let metadata = metadata_units_metadata(metadata_units_connection(&fixture));
    assert_eq!(metadata.next_session_number, 701);
    assert_eq!(metadata.next_message_number, 6001);
}

#[test]
fn metadata_units_late_exact_fence_can_ack_without_any_metadata_dml() {
    let mut fixture = FenceFixture::new();
    let expected = fixture.wait_record("exact-late-wait");
    fixture.write(&fixture.collect()).unwrap();
    metadata_units_audit(metadata_units_connection(&fixture));
    let waiter = fixture.enqueue(PersistFenceTarget::WaitRegistration(expected));
    fixture.receive(false);
    assert_eq!(poll(&waiter), None);
    fixture.write(&fixture.collect()).unwrap();
    assert_eq!(poll(&waiter), Some(Ok(())));
    assert_eq!(
        metadata_units_audit_count(metadata_units_connection(&fixture)),
        0
    );
}

#[test]
fn metadata_units_mismatched_fence_and_expired_deadline_never_ack() {
    let mut fixture = FenceFixture::new();
    let mut expected = fixture.wait_record("kept-wait");
    fixture.write(&fixture.collect()).unwrap();
    expected.title = Some("different".into());
    let mismatch = fixture.enqueue(PersistFenceTarget::WaitRegistration(expected));
    fixture.receive(false);
    fixture.write(&fixture.collect()).unwrap();
    assert_eq!(poll(&mismatch), None);
    assert_eq!(
        mismatch.completion.poll_at(mismatch.completion.deadline),
        Some(Err(PersistFenceError::Deadline))
    );
    fixture.batch.expire_resolved();
    assert!(!fixture.batch.has_pending());
}

#[test]
fn metadata_units_failed_transaction_does_not_advance_cache_or_ack() {
    let mut fixture = FenceFixture::new();
    fixture.write(&fixture.collect()).unwrap();
    let original = metadata_units_metadata(metadata_units_connection(&fixture)).next_message_number;
    let expected = fixture.wait_record("write-fault");
    fixture.inner.lock().unwrap().next_message_number += 1;
    let waiter = fixture.enqueue(PersistFenceTarget::WaitRegistration(expected.clone()));
    fixture.receive(false);
    metadata_units_connection(&fixture)
        .execute_batch(
            "CREATE TEMP TRIGGER reject_counter_update
        BEFORE UPDATE ON state_metadata_units WHEN new.field_name='nextMessageNumber'
        BEGIN SELECT RAISE(ABORT,'counter-write-fault'); END;",
        )
        .unwrap();
    let delta = fixture.collect();
    let error = fixture.write(&delta).unwrap_err();
    assert!(format!("{error:#}").contains("counter-write-fault"));
    assert!(fixture.cache.connection.is_none());
    assert!(fixture.cache.metadata_units.is_none());
    assert!(matches!(
        poll(&waiter),
        Some(Err(PersistFenceError::WriteFailed(_)))
    ));
    {
        let connection =
            open_sqlite_state_connection_unconfigured(&fixture.root.path().join("termal.sqlite"))
                .unwrap();
        assert_eq!(
            metadata_units_metadata(&connection).next_message_number,
            original
        );
        assert!(
            !metadata_units_metadata(&connection)
                .delegation_waits
                .iter()
                .any(|wait| wait.id == expected.id)
        );
    }
    // The failed connection's TEMP trigger is gone. This is validation of a
    // named injected fault, not an unchanged retry of an unexplained failure.
    fixture.write(&delta).unwrap();
    assert_eq!(
        metadata_units_metadata(metadata_units_connection(&fixture)).next_message_number,
        original + 1
    );
    assert!(
        matches!(poll(&waiter), Some(Err(PersistFenceError::WriteFailed(_)))),
        "a failed receipt stays failed"
    );
    let late = fixture.enqueue(PersistFenceTarget::WaitRegistration(expected));
    fixture.receive(false);
    fixture.write(&fixture.collect()).unwrap();
    assert_eq!(poll(&late), Some(Ok(())));
}

#[test]
fn metadata_units_stale_writer_cannot_erase_a_newer_synchronous_global_change() {
    let mut fixture = FenceFixture::new();
    fixture.write(&fixture.collect()).unwrap();
    let stale = fixture.collect();
    let mut newer = stale.metadata.metadata_only();
    newer
        .ignored_discovered_codex_thread_ids
        .insert("synchronous-newer".into());
    newer.revision += 1;
    persist_state_from_persisted(&fixture.root.path().join("termal.sqlite"), &newer).unwrap();
    let result = fixture.write(&stale);
    if let Err(error) = result {
        assert!(
            format!("{error:#}").contains("stale") || format!("{error:#}").contains("concurrent")
        );
    }
    let connection =
        open_sqlite_state_connection_unconfigured(&fixture.root.path().join("termal.sqlite"))
            .unwrap();
    assert!(
        metadata_units_metadata(&connection)
            .ignored_discovered_codex_thread_ids
            .contains("synchronous-newer"),
        "a generation refresh must not turn an old desired image into deletion of a newer writer's unit"
    );
}

#[test]
fn metadata_units_missing_collection_descriptor_is_a_startup_failure() {
    let mut fixture = FenceFixture::new();
    fixture.wait_record("required-ledger");
    fixture.write(&fixture.collect()).unwrap();
    let connection = metadata_units_connection(&fixture);
    connection
        .execute(
            "DELETE FROM state_metadata_units WHERE field_name='delegationWaits'",
            [],
        )
        .unwrap();
    assert!(
        ensure_sqlite_state_schema_for_load(connection).is_err(),
        "losing a safety ledger must not silently deserialize as its empty default"
    );
}

#[test]
fn metadata_units_missing_last_collection_entry_is_a_startup_failure() {
    let mut fixture = FenceFixture::new();
    fixture.wait_record("required-last-entry");
    fixture.write(&fixture.collect()).unwrap();
    let connection = metadata_units_connection(&fixture);
    connection
        .execute(
            "DELETE FROM state_metadata_units
        WHERE field_name='delegationWaits' AND item_key<>''",
            [],
        )
        .unwrap();
    assert!(
        ensure_sqlite_state_schema_for_load(connection).is_err(),
        "an intact descriptor cannot make a missing trailing ledger entry look complete"
    );
}

#[test]
fn metadata_units_missing_required_counter_and_array_gap_are_rejected() {
    let mut fixture = FenceFixture::new();
    fixture.write(&fixture.collect()).unwrap();
    let connection = metadata_units_connection(&fixture);
    connection
        .execute(
            "DELETE FROM state_metadata_units WHERE field_name='nextSessionNumber'",
            [],
        )
        .unwrap();
    assert!(ensure_sqlite_state_schema_for_load(connection).is_err());
    let mut units = metadata_value_to_units(json!({"ordered":[1,2]})).unwrap();
    units.remove(&("ordered".into(), "/00000000000000000000".into()));
    assert!(metadata_units_to_value(&units).is_err());
}

#[test]
fn metadata_units_u64_counter_values_are_exact_and_exhaustion_fails_closed() {
    let connection = rusqlite::Connection::open_in_memory().unwrap();
    ensure_sqlite_state_schema(&connection).unwrap();
    let mut metadata = PersistedState::metadata_from_inner(&StateInner::new());
    metadata.next_message_number = u64::MAX - 1;
    write_metadata_units(
        &connection,
        project_metadata_units(&metadata).unwrap(),
        None,
        &[],
        None,
        false,
    )
    .unwrap();
    assert_eq!(
        metadata_units_metadata(&connection).next_message_number,
        u64::MAX - 1
    );
    let mut units = project_metadata_units(&metadata).unwrap();
    assert!(
        reserve_metadata_identity(
            &mut units,
            "nextMessageNumber",
            &format!("message-{}", u64::MAX),
            "message-"
        )
        .is_err()
    );
    let mut inner = StateInner::new();
    inner.next_message_number = u64::MAX;
    assert!(
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| inner.next_message_id())).is_err()
    );
    assert_eq!(
        inner.next_message_number,
        u64::MAX,
        "no wrapped allocation is published"
    );
}

// Frozen primary-2 reader floor, from 0f1ec27d's schema validator. This is
// the old version guard, not a second invocation of the new format validator.
fn metadata_units_old_reader(connection: &rusqlite::Connection) -> Result<Value> {
    let version = required_state_meta_value(connection, "schema_version")?;
    if version != "2" {
        return Err(reject_unsupported_state_schema(format!(
            "found version `{version}`, expected `2`"
        )));
    }
    let encoded: String = connection.query_row(
        "SELECT value_json FROM app_state WHERE key=?1",
        [SQLITE_METADATA_KEY],
        |row| row.get(0),
    )?;
    Ok(serde_json::from_str(&encoded)?)
}

// This offline rollback contract is only for the pre-handoff units layout.
fn metadata_units_seed_rollback_predecessor(connection: &rusqlite::Connection) {
    // Extend the existing historical fixture owner; never downgrade custody.
    assert_eq!(
        metadata_units_version(connection),
        SQLITE_SCHEMA_VERSION,
        "only construct the historical fixture from the known current layout"
    );
    let custody_rows: u64 = connection
        .query_row(
            "SELECT count(*) FROM sessions WHERE
         json_type(value_json,'$.engramRuntimeCheckpoint') IS NOT NULL OR
         json_type(value_json,'$.engramUnadmittedActiveTurn') IS NOT NULL OR
         json_type(value_json,'$.engramUnadmittedClosingJobs') IS NOT NULL OR
         json_type(value_json,'$.engramUnadmittedReports') IS NOT NULL",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        custody_rows, 0,
        "historical rollback fixture must contain no observation custody"
    );
    let ledger: EngramSessionObligationLedger = serde_json::from_value(
        read_persisted_metadata_field(connection, "engramSessionObligations")
            .unwrap()
            .unwrap(),
    )
    .unwrap();
    assert!(ledger.entries.is_empty() && ledger.checkpoint_operations.is_empty());
    connection.execute_batch("BEGIN IMMEDIATE;
        DELETE FROM state_metadata_units WHERE field_name IN ('engramSessionObligations','remoteTestRunFacts');
        UPDATE meta SET value='2-metadata-units-2' WHERE key='schema_version';
        COMMIT;").unwrap();
}

// A private typed comparison view for a deliberately seeded old format. It is
// never stored or supplied to the production reader as validity evidence.
fn metadata_units_predecessor_view(mut value: Value) -> PersistedState {
    assert!(value.get("engramSessionObligations").is_none());
    value["engramSessionObligations"] =
        serde_json::to_value(EngramSessionObligationLedger::empty()).unwrap();
    serde_json::from_value(value).unwrap()
}

#[test]
fn metadata_units_rollback_refuses_joint_floor_without_mutating_its_authority() {
    let fixture = FenceFixture::new();
    let connection = metadata_units_connection(&fixture);
    let original = read_metadata_units_unchecked(connection).unwrap();
    let generation = metadata_unit_generation(connection).unwrap();
    assert!(
        connection
            .execute_batch(&metadata_units_rollback_sql())
            .is_err()
    );
    if !connection.is_autocommit() {
        connection.execute_batch("ROLLBACK").unwrap();
    }
    assert_eq!(metadata_units_version(connection), SQLITE_SCHEMA_VERSION);
    assert_eq!(read_metadata_units_unchecked(connection).unwrap(), original);
    assert_eq!(metadata_unit_generation(connection).unwrap(), generation);
}

#[test]
fn metadata_units_rollback_refuses_observation_reader_floor_without_data_loss() {
    let mut fixture = FenceFixture::new();
    fixture.wait_record("retained-after-rollback-refusal");
    fixture.write(&fixture.collect()).unwrap();
    let connection = metadata_units_connection(&fixture);
    let metadata = read_metadata_units_unchecked(connection).unwrap();
    let generation = metadata_unit_generation(connection).unwrap();
    assert!(
        connection
            .execute_batch(&metadata_units_rollback_sql())
            .is_err()
    );
    if !connection.is_autocommit() {
        connection.execute_batch("ROLLBACK").unwrap();
    }
    assert_eq!(metadata_units_version(connection), SQLITE_SCHEMA_VERSION);
    assert_eq!(read_metadata_units_unchecked(connection).unwrap(), metadata);
    assert_eq!(metadata_unit_generation(connection).unwrap(), generation);
}

#[test]
fn metadata_units_old_reader_refuses_before_using_stale_provenance() {
    let connection = rusqlite::Connection::open_in_memory().unwrap();
    metadata_units_seed_legacy(
        &connection,
        &PersistedState::metadata_from_inner(&StateInner::new()),
    );
    assert!(metadata_units_old_reader(&connection).is_ok());
    ensure_sqlite_state_schema_for_load(&connection).unwrap();
    let before = connection.total_changes();
    let error = metadata_units_old_reader(&connection).unwrap_err();
    assert!(format!("{error:#}").contains("expected `2`"));
    assert_eq!(
        connection.total_changes(),
        before,
        "the refusal is before maintenance/write"
    );
}

#[test]
fn metadata_units_offline_rollback_materializes_current_counters_and_collections() {
    let mut fixture = FenceFixture::new();
    let id = metadata_units_session(&fixture);
    fixture.wait_record("rollback-kept");
    {
        let mut inner = fixture.inner.lock().unwrap();
        metadata_units_message(&mut inner, &id, "current message");
        inner.next_session_number = 901;
        inner.next_message_number = 8001;
        inner.revision = 7001;
    }
    fixture.write(&fixture.collect()).unwrap();
    let connection = metadata_units_connection(&fixture);
    let expected = metadata_units_metadata(connection);
    metadata_units_seed_rollback_predecessor(connection);
    connection
        .execute_batch(&metadata_units_rollback_sql())
        .unwrap();
    assert_eq!(metadata_units_version(connection), "2");
    assert!(
        !sqlite_state_user_table_names(connection)
            .unwrap()
            .contains("state_metadata_units")
    );
    let legacy = metadata_units_predecessor_view(metadata_units_old_reader(connection).unwrap());
    assert_eq!(
        serde_json::to_value(&legacy).unwrap(),
        serde_json::to_value(&expected).unwrap()
    );
    assert_eq!(legacy.next_session_number, 901);
    assert_eq!(legacy.next_message_number, 8001);
    let session_count: u64 = connection
        .query_row("SELECT count(*) FROM sessions WHERE id=?1", [&id], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(session_count, 1);
    let message_count: u64 = connection
        .query_row(
            "SELECT count(*) FROM messages WHERE session_id=?1",
            [&id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(message_count, 1);
    // The next new-reader boot can migrate that current primary-2 image again.
    let reloaded = ensure_sqlite_state_schema_for_load(connection)
        .unwrap()
        .unwrap();
    assert_eq!(
        serde_json::to_value(reloaded).unwrap(),
        serde_json::to_value(expected).unwrap()
    );
}

fn metadata_units_without_rowid(connection: &rusqlite::Connection) -> bool {
    connection
        .query_row(
            "SELECT wr FROM pragma_table_list('state_metadata_units') WHERE schema = 'main'",
            [],
            |row| row.get(0),
        )
        .unwrap()
}

#[test]
fn metadata_units_fresh_table_uses_rowid_and_legacy_without_rowid_converts_cleanly() {
    const LEGACY_WITHOUT_ROWID_DDL: &str = "
        CREATE TABLE state_metadata_units (
          field_name TEXT NOT NULL,
          item_key TEXT NOT NULL,
          kind TEXT NOT NULL,
          value_json TEXT NOT NULL,
          PRIMARY KEY(field_name, item_key)
        ) WITHOUT ROWID;";

    let root = TestTempRoot::create("metadata-units-rowid-conversion");
    let db_path = root.database_path();
    let connection = open_sqlite_state_connection(&db_path).unwrap();
    ensure_sqlite_state_schema(&connection).unwrap();
    assert!(
        !metadata_units_without_rowid(&connection),
        "fresh state_metadata_units must use a rowid table"
    );

    // Replace with the legacy WITHOUT ROWID layout containing multi-KiB blobs,
    // an index, a view, an INSTEAD OF trigger, and an unrelated view/trigger.
    let seeded = read_metadata_units_unchecked(&connection).unwrap();
    connection
        .execute_batch("DROP TABLE state_metadata_units;")
        .unwrap();
    connection.execute_batch(LEGACY_WITHOUT_ROWID_DDL).unwrap();
    assert!(metadata_units_without_rowid(&connection));
    let large_payload = serde_json::json!({ "blob": "x".repeat(24 * 1024) }).to_string();
    for ((field, key), (kind, value_json)) in &seeded {
        connection
            .execute(
                "INSERT INTO state_metadata_units(field_name,item_key,kind,value_json) VALUES(?1,?2,?3,?4)",
                rusqlite::params![field, key, kind, value_json],
            )
            .unwrap();
    }
    connection
        .execute(
            "UPDATE state_metadata_units SET value_json = '2' WHERE field_name = 'testRunObservations' AND item_key = ''",
            [],
        )
        .unwrap();
    for idx in 0..2 {
        connection
            .execute(
                "INSERT INTO state_metadata_units(field_name,item_key,kind,value_json) VALUES('testRunObservations',?1,'entry',?2)",
                rusqlite::params![format!("/obs-{idx}"), &large_payload],
            )
            .unwrap();
    }
    connection
        .execute_batch(
            "CREATE INDEX state_metadata_units_kind_idx ON state_metadata_units(kind);
             CREATE VIEW metadata_unit_keys AS SELECT field_name, item_key FROM state_metadata_units;
             CREATE TRIGGER delete_metadata_unit_view INSTEAD OF DELETE ON metadata_unit_keys BEGIN
               DELETE FROM state_metadata_units WHERE field_name = old.field_name AND item_key = old.item_key;
             END;
             CREATE TABLE unrelated_rows(value TEXT);
             INSERT INTO unrelated_rows VALUES('kept');
             CREATE VIEW unrelated_view AS SELECT value FROM unrelated_rows;
             CREATE TRIGGER delete_unrelated_view INSTEAD OF DELETE ON unrelated_view BEGIN
               DELETE FROM unrelated_rows WHERE value = old.value;
             END;",
        )
        .unwrap();

    let before = read_metadata_units_unchecked(&connection).unwrap();

    // A rejected startup schema version must fail closed before converting
    // `state_metadata_units` out of its existing WITHOUT ROWID layout.
    let saved_version = required_state_meta_value(&connection, "schema_version").unwrap();
    connection
        .execute(
            "UPDATE meta SET value = 'unsupported-future-version' WHERE key = 'schema_version'",
            [],
        )
        .unwrap();
    assert!(ensure_sqlite_state_schema(&connection).is_err());
    assert!(
        metadata_units_without_rowid(&connection),
        "rejected schema must not convert state_metadata_units"
    );
    connection
        .execute(
            "UPDATE meta SET value = ?1 WHERE key = 'schema_version'",
            [&saved_version],
        )
        .unwrap();

    ensure_sqlite_state_schema(&connection).unwrap();
    assert!(
        !metadata_units_without_rowid(&connection),
        "legacy WITHOUT ROWID state_metadata_units must convert to rowid layout"
    );
    assert_eq!(read_metadata_units_unchecked(&connection).unwrap(), before);
    assert!(
        !connection
            .prepare("PRAGMA foreign_key_check")
            .unwrap()
            .exists([])
            .unwrap()
    );

    // Re-running schema setup on an already-converted rowid table is a no-op.
    let changes_before = connection.total_changes();
    ensure_sqlite_state_schema(&connection).unwrap();
    assert_eq!(connection.total_changes(), changes_before);

    // Restored views and INSTEAD OF triggers remain operational.
    connection
        .execute_batch("DELETE FROM unrelated_view WHERE value = 'kept';")
        .unwrap();
    assert_eq!(
        connection
            .query_row("SELECT count(*) FROM unrelated_rows", [], |row| {
                row.get::<_, i64>(0)
            })
            .unwrap(),
        0
    );
}

#[test]
fn persist_delta_skips_federation_reads_and_omitted_metadata_work_on_unchanged_ticks() {
    let run_fixture = |omitted_count: usize| -> (
        TestMetadataUnitQueryStats,
        TestMetadataUnitWriteStats,
        u64,
        PersistObservedTick,
    ) {
        let mut fixture = FenceFixture::new();
        let host_id = read_federation_host_identity(metadata_units_connection(&fixture)).unwrap();
        {
            let mut inner = fixture.inner.lock().unwrap();
            inner.federation.local = Some(host_id);
            inner.federation.version = 3;
            inner.federation.store_binding = "C:/example/termal.sqlite".into();
            inner.ignored_discovered_codex_thread_ids = (0..omitted_count)
                .map(|index| format!("unchanged-thread-{index:04}"))
                .collect();
            inner.pending_coordination_scope_deletions = (0..omitted_count)
                .map(|index| format!("unchanged-scope-{index:04}"))
                .collect();
        }
        // Tick 1 warms cache.metadata_units and cache.federation.
        TEST_METADATA_UNIT_WRITE_STATS.with(|cell| cell.set(TestMetadataUnitWriteStats::default()));
        fixture.write(&fixture.collect()).unwrap();
        let tick1_stats = TEST_METADATA_UNIT_WRITE_STATS.with(|cell| cell.get());
        assert_eq!(tick1_stats.federation_full_checks, 1);
        assert_eq!(tick1_stats.federation_cache_hits, 0);

        // Tick 2 changes only revision while federation and omitted collections stay unchanged.
        fixture.inner.lock().unwrap().revision += 1;
        let delta = fixture.collect();
        let observer = Arc::new(PersistObserver::default());
        let scope = observer.begin_at(std::time::Instant::now());
        TEST_FEDERATION_IMAGE_READS.with(|count| count.set(0));
        TEST_METADATA_UNIT_QUERY_STATS.with(|cell| cell.set(TestMetadataUnitQueryStats::default()));
        TEST_METADATA_UNIT_WRITE_STATS.with(|cell| cell.set(TestMetadataUnitWriteStats::default()));
        let changes_before = metadata_units_connection(&fixture).total_changes();
        fixture.write(&delta).unwrap();
        let changes_delta = metadata_units_connection(&fixture).total_changes() - changes_before;
        let query_stats = TEST_METADATA_UNIT_QUERY_STATS.with(|cell| cell.get());
        let write_stats = TEST_METADATA_UNIT_WRITE_STATS.with(|cell| cell.get());
        assert_eq!(
            TEST_FEDERATION_IMAGE_READS.with(|count| count.get()),
            0,
            "unchanged warm delta must skip federation image readback"
        );
        scope.finish(true, &PersistTickTimings::default());
        let tick = observer.snapshot_at(std::time::Instant::now()).recent[0].clone();

        // Durable store and cached metadata remain identical to the full snapshot.
        let full = project_metadata_units(&PersistedState::metadata_from_inner(
            &fixture.inner.lock().unwrap(),
        ))
        .unwrap();
        let stored = read_metadata_units_unchecked(metadata_units_connection(&fixture)).unwrap();
        assert_eq!(stored, full);
        assert_eq!(
            fixture.cache.metadata_units.as_ref().unwrap().units,
            summarize_metadata_units(&full)
        );
        assert_eq!(
            fixture
                .cache
                .metadata_units
                .as_ref()
                .unwrap()
                .retained_json_bytes(),
            0
        );
        assert_eq!(
            fixture.cache.metadata_units.as_ref().unwrap().field_totals,
            compute_metadata_unit_field_totals(&full)
        );
        verify_federation_write(
            metadata_units_connection(&fixture),
            &PersistedState::metadata_from_inner(&fixture.inner.lock().unwrap()),
        )
        .unwrap();

        // Changing an unrelated preference (theme) still hits the federation cache
        // and only verifies exact SQLite equality for tag-matching keys of the
        // changed `preferences` object (zero fullscans, zero omitted reads).
        {
            let mut inner = fixture.inner.lock().unwrap();
            inner.preferences.default_codex_model = "gpt-5.4-test".into();
        }
        let pref_delta = fixture.collect();
        TEST_FEDERATION_IMAGE_READS.with(|count| count.set(0));
        TEST_METADATA_UNIT_QUERY_STATS.with(|cell| cell.set(TestMetadataUnitQueryStats::default()));
        TEST_METADATA_UNIT_WRITE_STATS.with(|cell| cell.set(TestMetadataUnitWriteStats::default()));
        fixture.write(&pref_delta).unwrap();
        let pref_query_stats = TEST_METADATA_UNIT_QUERY_STATS.with(|cell| cell.get());
        let pref_write_stats = TEST_METADATA_UNIT_WRITE_STATS.with(|cell| cell.get());
        assert_eq!(
            TEST_FEDERATION_IMAGE_READS.with(|count| count.get()),
            0,
            "unrelated preference edit must hit federation cache without image readback"
        );
        assert_eq!(pref_query_stats.fullscan_steps, 0);
        let pref_units = full
            .keys()
            .filter(|(field, _)| field == "preferences")
            .count();
        assert!(
            pref_query_stats.rows_decoded < pref_units + 5,
            "changed preferences tick must only PK-verify O(1) eager scalar roots and unchanged keys of `preferences`: decoded={}, pref_units={}",
            pref_query_stats.rows_decoded,
            pref_units
        );
        assert_eq!(pref_write_stats.federation_cache_hits, 1);
        assert_eq!(pref_write_stats.federation_full_checks, 0);
        verify_federation_write(
            metadata_units_connection(&fixture),
            &PersistedState::metadata_from_inner(&fixture.inner.lock().unwrap()),
        )
        .unwrap();

        (query_stats, write_stats, changes_delta, tick)
    };

    let (small_query, small_write, small_changes, _) = run_fixture(1);
    let (large_query, large_write, large_changes, large_tick) = run_fixture(2);

    for (label, query, write, changes) in [
        ("one-member", small_query, small_write, small_changes),
        ("two-member", large_query, large_write, large_changes),
    ] {
        // Only the 5 O(1) eager scalar roots (`revision`, `nextSessionNumber`,
        // `nextMessageNumber`, `engramSourceRootGeneration`, `sessions`) are
        // PK-verified in the transaction; zero omitted collection rows are read.
        assert_eq!(
            query.rows_decoded, 5,
            "{label}: only O(1) eager scalar root PK reads"
        );
        assert_eq!(query.fullscan_steps, 0, "{label}: no fullscan steps");
        assert_eq!(write.federation_cache_hits, 1, "{label}: federation hit");
        assert_eq!(write.federation_full_checks, 0, "{label}: no full check");
        assert_eq!(
            write.omitted_entries_cloned, 0,
            "{label}: zero omitted entries cloned"
        );
        // Only the changed `revision` row + `metadata_units_generation` row write.
        assert_eq!(changes, 2, "{label}: no redundant meta writes");
    }
    assert_eq!(
        large_query.rows_decoded, small_query.rows_decoded,
        "scalar root PK reads must be O(1) and independent of omitted collection size"
    );

    assert_eq!(
        large_write.entries_compared, small_write.entries_compared,
        "diff work must be independent of omitted collection size"
    );
    assert_eq!(
        large_write.observation_entries_scanned, small_write.observation_entries_scanned,
        "observation totals must not rescan omitted collections"
    );
    let ignored_obs = large_tick
        .counts
        .metadata_fields
        .iter()
        .find(|row| row.field == "ignoredDiscoveredCodexThreadIds")
        .expect("ignoredDiscoveredCodexThreadIds observation");
    assert_eq!(ignored_obs.units, 3);
    assert!(ignored_obs.encoded_bytes > 0);
    assert_eq!(ignored_obs.attempted_upserts, 0);
    let revision_obs = large_tick
        .counts
        .metadata_fields
        .iter()
        .find(|row| row.field == "revision")
        .expect("revision observation");
    assert_eq!(revision_obs.attempted_upserts, 1);
}

#[test]
fn persist_federation_cache_fails_closed_on_payload_external_and_same_connection_mutations() {
    // 1. Legitimate federation version bump misses cache and persists the new version.
    let mut fixture = FenceFixture::new();
    let host_id = read_federation_host_identity(metadata_units_connection(&fixture)).unwrap();
    {
        let mut inner = fixture.inner.lock().unwrap();
        inner.federation.local = Some(host_id);
        inner.federation.version = 2;
        inner.federation.store_binding = "C:/example/termal.sqlite".into();
    }
    fixture.write(&fixture.collect()).unwrap();

    fixture.inner.lock().unwrap().federation.version = 3;
    let bump_delta = fixture.collect();
    TEST_METADATA_UNIT_WRITE_STATS.with(|cell| cell.set(TestMetadataUnitWriteStats::default()));
    fixture.write(&bump_delta).unwrap();
    let bump_stats = TEST_METADATA_UNIT_WRITE_STATS.with(|cell| cell.get());
    assert_eq!(bump_stats.federation_full_checks, 1);
    assert_eq!(bump_stats.federation_cache_hits, 0);
    assert_eq!(
        federation_meta_version(metadata_units_connection(&fixture)).unwrap(),
        3
    );
    verify_federation_write(metadata_units_connection(&fixture), &bump_delta.metadata).unwrap();

    // 2. Same-version in-memory federation tamper misses cache and fails closed.
    let mut tampered_delta = fixture.collect();
    tampered_delta.metadata.federation.store_binding = "C:/tampered/termal.sqlite".into();
    TEST_METADATA_UNIT_WRITE_STATS.with(|cell| cell.set(TestMetadataUnitWriteStats::default()));
    let stale_err = fixture.write(&tampered_delta).unwrap_err();
    assert!(
        format!("{stale_err:#}").contains("stale federation content"),
        "unexpected error: {stale_err:#}"
    );
    assert_eq!(
        TEST_METADATA_UNIT_WRITE_STATS
            .with(|cell| cell.get())
            .federation_full_checks,
        1
    );

    // Re-warm cache after error-driven invalidation.
    fixture.write(&fixture.collect()).unwrap();

    // 3. External connection tampering with meta.federation_image_digest invalidates
    // via PRAGMA data_version and fails closed.
    {
        let external = rusqlite::Connection::open(fixture.root.database_path()).unwrap();
        external
            .execute(
                "UPDATE meta SET value = 'tampered-external' WHERE key = 'federation_image_digest'",
                [],
            )
            .unwrap();
    }
    TEST_METADATA_UNIT_WRITE_STATS.with(|cell| cell.set(TestMetadataUnitWriteStats::default()));
    let external_err = fixture.write(&fixture.collect()).unwrap_err();
    assert!(
        format!("{external_err:#}").contains("federation committed content marker mismatch"),
        "unexpected external tamper error: {external_err:#}"
    );
    assert_eq!(
        TEST_METADATA_UNIT_WRITE_STATS
            .with(|cell| cell.get())
            .federation_full_checks,
        1
    );

    // 4. Direct same-connection tampering invalidates via total_changes() and fails closed.
    let mut same_conn_fixture = FenceFixture::new();
    let host_id =
        read_federation_host_identity(metadata_units_connection(&same_conn_fixture)).unwrap();
    {
        let mut inner = same_conn_fixture.inner.lock().unwrap();
        inner.federation.local = Some(host_id);
        inner.federation.version = 2;
        inner.federation.store_binding = "C:/example/termal.sqlite".into();
    }
    same_conn_fixture
        .write(&same_conn_fixture.collect())
        .unwrap();
    metadata_units_connection(&same_conn_fixture)
        .execute(
            "UPDATE meta SET value = 'tampered-same-conn' WHERE key = 'federation_image_digest'",
            [],
        )
        .unwrap();
    TEST_METADATA_UNIT_WRITE_STATS.with(|cell| cell.set(TestMetadataUnitWriteStats::default()));
    let same_conn_err = same_conn_fixture
        .write(&same_conn_fixture.collect())
        .unwrap_err();
    assert!(
        format!("{same_conn_err:#}").contains("federation committed content marker mismatch"),
        "unexpected same-connection tamper error: {same_conn_err:#}"
    );
    assert_eq!(
        TEST_METADATA_UNIT_WRITE_STATS
            .with(|cell| cell.get())
            .federation_full_checks,
        1
    );
}

fn install_deferred_commit_fault(connection: &rusqlite::Connection) {
    connection
        .execute_batch(
            "CREATE TABLE IF NOT EXISTS test_commit_fault_parent(id INTEGER PRIMARY KEY);
             CREATE TABLE IF NOT EXISTS test_commit_fault_child(
                 parent_id INTEGER REFERENCES test_commit_fault_parent(id) DEFERRABLE INITIALLY DEFERRED
             );
             CREATE TRIGGER test_fail_state_commit AFTER UPDATE ON meta
             WHEN NEW.key = 'metadata_units_generation'
             BEGIN
                 INSERT INTO test_commit_fault_child(parent_id) VALUES(1);
             END;",
        )
        .unwrap();
}

fn remove_deferred_commit_fault(connection: &rusqlite::Connection) {
    connection
        .execute_batch(
            "DROP TRIGGER IF EXISTS test_fail_state_commit;
             DROP TABLE IF EXISTS test_commit_fault_child;
             DROP TABLE IF EXISTS test_commit_fault_parent;",
        )
        .unwrap();
}

#[test]
fn federation_fast_path_rejects_summary_only_and_version_invalidation_and_serves_standalone() {
    // 1. Compact metadata unit summaries alone never prove federation equality:
    //    clearing cache.federation while cache.metadata_units stays warm forces
    //    a full check, and metadata_generation / schema_version mismatches also
    //    fail closed.
    let mut fixture = FenceFixture::new();
    let host_id = read_federation_host_identity(metadata_units_connection(&fixture)).unwrap();
    {
        let mut inner = fixture.inner.lock().unwrap();
        inner.federation.local = Some(host_id);
        inner.federation.version = 2;
        inner.federation.store_binding = "C:/example/termal.sqlite".into();
    }
    fixture.write(&fixture.collect()).unwrap();

    assert!(fixture.cache.metadata_units.is_some());
    fixture.cache.federation = None;
    fixture.inner.lock().unwrap().revision += 1;
    let summary_only_delta = fixture.collect();
    TEST_FEDERATION_IMAGE_READS.with(|count| count.set(0));
    TEST_METADATA_UNIT_WRITE_STATS.with(|cell| cell.set(TestMetadataUnitWriteStats::default()));
    fixture.write(&summary_only_delta).unwrap();
    let summary_only_stats = TEST_METADATA_UNIT_WRITE_STATS.with(|cell| cell.get());
    assert_eq!(summary_only_stats.federation_cache_hits, 0);
    assert_eq!(summary_only_stats.federation_full_checks, 1);
    assert_eq!(TEST_FEDERATION_IMAGE_READS.with(|count| count.get()), 1);

    // metadata_generation invalidation misses cache and runs full check.
    fixture
        .cache
        .federation
        .as_mut()
        .unwrap()
        .metadata_generation -= 1;
    fixture.inner.lock().unwrap().revision += 1;
    let stale_gen_delta = fixture.collect();
    TEST_FEDERATION_IMAGE_READS.with(|count| count.set(0));
    TEST_METADATA_UNIT_WRITE_STATS.with(|cell| cell.set(TestMetadataUnitWriteStats::default()));
    fixture.write(&stale_gen_delta).unwrap();
    let stale_gen_stats = TEST_METADATA_UNIT_WRITE_STATS.with(|cell| cell.get());
    assert_eq!(stale_gen_stats.federation_cache_hits, 0);
    assert_eq!(stale_gen_stats.federation_full_checks, 1);
    assert_eq!(TEST_FEDERATION_IMAGE_READS.with(|count| count.get()), 1);

    // schema_version invalidation misses cache and runs full check.
    fixture.cache.federation.as_mut().unwrap().schema_version -= 1;
    fixture.inner.lock().unwrap().revision += 1;
    let stale_schema_delta = fixture.collect();
    TEST_FEDERATION_IMAGE_READS.with(|count| count.set(0));
    TEST_METADATA_UNIT_WRITE_STATS.with(|cell| cell.set(TestMetadataUnitWriteStats::default()));
    fixture.write(&stale_schema_delta).unwrap();
    let stale_schema_stats = TEST_METADATA_UNIT_WRITE_STATS.with(|cell| cell.get());
    assert_eq!(stale_schema_stats.federation_cache_hits, 0);
    assert_eq!(stale_schema_stats.federation_full_checks, 1);
    assert_eq!(TEST_FEDERATION_IMAGE_READS.with(|count| count.get()), 1);

    // 2. Version-bumped preferences.federation write misses cache, persists
    //    cleanly, and passes both PersistFenceTarget::Federation and
    //    FederationBindingsFence (with negative stale-version check).
    {
        let mut inner = fixture.inner.lock().unwrap();
        inner.federation.version = 3;
        inner.preferences.federation.enabled = true;
    }
    let bumped_delta = fixture.collect();
    TEST_FEDERATION_IMAGE_READS.with(|count| count.set(0));
    TEST_METADATA_UNIT_WRITE_STATS.with(|cell| cell.set(TestMetadataUnitWriteStats::default()));
    fixture.write(&bumped_delta).unwrap();
    let bumped_stats = TEST_METADATA_UNIT_WRITE_STATS.with(|cell| cell.get());
    assert_eq!(bumped_stats.federation_cache_hits, 0);
    assert_eq!(bumped_stats.federation_full_checks, 1);
    assert_eq!(TEST_FEDERATION_IMAGE_READS.with(|count| count.get()), 1);

    let committed_image = federation_persist_image(&bumped_delta.metadata);
    TEST_FEDERATION_IMAGE_READS.with(|count| count.set(0));
    assert!(
        PersistFenceTarget::Federation(committed_image.clone())
            .is_already_durable(metadata_units_connection(&fixture))
            .unwrap()
    );
    assert_eq!(TEST_FEDERATION_IMAGE_READS.with(|count| count.get()), 1);

    let bindings_fence = crate::federation::entrypoints::FederationBindingsFence {
        image: committed_image.clone(),
        sessions: Vec::new(),
    };
    TEST_FEDERATION_IMAGE_READS.with(|count| count.set(0));
    assert!(
        bindings_fence
            .is_already_durable(metadata_units_connection(&fixture))
            .unwrap()
    );
    assert_eq!(TEST_FEDERATION_IMAGE_READS.with(|count| count.get()), 1);

    let mut stale_image = committed_image;
    stale_image["domain"]["version"] = json!(2);
    assert!(
        !crate::federation::entrypoints::FederationBindingsFence {
            image: stale_image,
            sessions: Vec::new(),
        }
        .is_already_durable(metadata_units_connection(&fixture))
        .unwrap()
    );

    // 3. Standalone host (federation.local == None) hits warm federation cache
    //    on unchanged ticks and unrelated preference edits with zero image reads.
    let mut standalone = FenceFixture::new();
    standalone.write(&standalone.collect()).unwrap();
    standalone.inner.lock().unwrap().revision += 1;
    let standalone_unchanged = standalone.collect();
    TEST_FEDERATION_IMAGE_READS.with(|count| count.set(0));
    TEST_METADATA_UNIT_WRITE_STATS.with(|cell| cell.set(TestMetadataUnitWriteStats::default()));
    standalone.write(&standalone_unchanged).unwrap();
    let standalone_stats = TEST_METADATA_UNIT_WRITE_STATS.with(|cell| cell.get());
    assert_eq!(standalone_stats.federation_cache_hits, 1);
    assert_eq!(standalone_stats.federation_full_checks, 0);
    assert_eq!(TEST_FEDERATION_IMAGE_READS.with(|count| count.get()), 0);

    standalone
        .inner
        .lock()
        .unwrap()
        .preferences
        .default_codex_model = "gpt-5.4-standalone".into();
    let standalone_pref = standalone.collect();
    TEST_FEDERATION_IMAGE_READS.with(|count| count.set(0));
    TEST_METADATA_UNIT_WRITE_STATS.with(|cell| cell.set(TestMetadataUnitWriteStats::default()));
    standalone.write(&standalone_pref).unwrap();
    let standalone_pref_stats = TEST_METADATA_UNIT_WRITE_STATS.with(|cell| cell.get());
    assert_eq!(standalone_pref_stats.federation_cache_hits, 1);
    assert_eq!(standalone_pref_stats.federation_full_checks, 0);
    assert_eq!(TEST_FEDERATION_IMAGE_READS.with(|count| count.get()), 0);
}

#[test]
fn full_state_writer_skips_post_commit_federation_readback_and_preserves_commit_and_integrity_faults()
 {
    let fixture = FenceFixture::new();
    let path = fixture.root.database_path();
    let host_id = read_federation_host_identity(metadata_units_connection(&fixture)).unwrap();

    // 1. Cold full write at version 0 skips post-commit readback (0 image reads).
    {
        let mut inner = fixture.inner.lock().unwrap();
        inner.federation.local = Some(host_id);
        inner.federation.version = 0;
        inner.federation.store_binding = "C:/moved/other-store.sqlite".into();
        TEST_FEDERATION_IMAGE_READS.with(|count| count.set(0));
        persist_locked_state_to_sqlite(&path, &inner).unwrap();
    }
    assert_eq!(TEST_FEDERATION_IMAGE_READS.with(|count| count.get()), 0);

    // 2. Full write v0 -> v2 skips post-commit readback (0 image reads).
    {
        let mut inner = fixture.inner.lock().unwrap();
        inner.federation.version = 2;
        TEST_FEDERATION_IMAGE_READS.with(|count| count.set(0));
        persist_locked_state_to_sqlite(&path, &inner).unwrap();
    }
    assert_eq!(TEST_FEDERATION_IMAGE_READS.with(|count| count.get()), 0);

    // 3. Full write v2 -> v3 performs only the pre-commit check (1 image read),
    //    never a second synchronous post-commit readback.
    let v3_snapshot = {
        let mut inner = fixture.inner.lock().unwrap();
        inner.federation.version = 3;
        TEST_FEDERATION_IMAGE_READS.with(|count| count.set(0));
        persist_locked_state_to_sqlite(&path, &inner).unwrap();
        PersistedState::from_inner(&inner)
    };
    assert_eq!(TEST_FEDERATION_IMAGE_READS.with(|count| count.get()), 1);

    let fresh_conn = rusqlite::Connection::open(&path).unwrap();
    let v3_image = federation_persist_image(&v3_snapshot);
    TEST_FEDERATION_IMAGE_READS.with(|count| count.set(0));
    assert!(
        PersistFenceTarget::Federation(v3_image.clone())
            .is_already_durable(&fresh_conn)
            .unwrap()
    );
    assert_eq!(TEST_FEDERATION_IMAGE_READS.with(|count| count.get()), 1);
    assert!(
        crate::federation::entrypoints::FederationBindingsFence {
            image: v3_image.clone(),
            sessions: Vec::new(),
        }
        .is_already_durable(&fresh_conn)
        .unwrap()
    );

    // 4. An actual SQLite COMMIT failure (deferred FK violation) returns
    //    PersistCommitUnverified, performs only the single pre-commit read,
    //    and leaves the prior durable v3 image intact on disk.
    install_deferred_commit_fault(&fresh_conn);
    let (failed_v4_image, commit_err) = {
        let mut inner = fixture.inner.lock().unwrap();
        inner.federation.version = 4;
        TEST_FEDERATION_IMAGE_READS.with(|count| count.set(0));
        let err = persist_locked_state_to_sqlite(&path, &inner).unwrap_err();
        (
            federation_persist_image(&PersistedState::from_inner(&inner)),
            err,
        )
    };
    remove_deferred_commit_fault(&fresh_conn);
    assert_eq!(TEST_FEDERATION_IMAGE_READS.with(|count| count.get()), 1);
    assert!(
        commit_err.is::<PersistCommitUnverified>(),
        "expected PersistCommitUnverified on COMMIT failure, got: {commit_err:#}"
    );
    assert!(
        format!("{commit_err:#}").contains("failed to commit persisted state"),
        "expected commit failure context, got: {commit_err:#}"
    );
    assert!(
        PersistFenceTarget::Federation(v3_image)
            .is_already_durable(&fresh_conn)
            .unwrap(),
        "failed COMMIT must preserve prior durable v3 image"
    );
    assert!(
        !PersistFenceTarget::Federation(failed_v4_image)
            .is_already_durable(&fresh_conn)
            .unwrap(),
        "failed COMMIT must not publish uncommitted v4 image"
    );

    // 5. Post-commit integrity failure still returns PersistCommitUnverified
    //    with only the single pre-commit read, while keeping committed v4
    //    durable for independent fences.
    let (v4_snapshot, unverified_err) = {
        let mut inner = fixture.inner.lock().unwrap();
        inner.federation.version = 4;
        TEST_FEDERATION_IMAGE_READS.with(|count| count.set(0));
        METADATA_COMMIT_INTEGRITY_FAULT.with(|fault| fault.set(true));
        let err = persist_locked_state_to_sqlite(&path, &inner).unwrap_err();
        (PersistedState::from_inner(&inner), err)
    };
    assert_eq!(TEST_FEDERATION_IMAGE_READS.with(|count| count.get()), 1);
    assert!(
        unverified_err.is::<PersistCommitUnverified>(),
        "expected PersistCommitUnverified, got: {unverified_err:#}"
    );
    assert!(
        format!("{unverified_err:#}").contains("injected metadata post-commit integrity failure"),
        "expected injected integrity error, got: {unverified_err:#}"
    );
    let v4_image = federation_persist_image(&v4_snapshot);
    assert!(
        PersistFenceTarget::Federation(v4_image.clone())
            .is_already_durable(&fresh_conn)
            .unwrap()
    );
    assert!(
        crate::federation::entrypoints::FederationBindingsFence {
            image: v4_image,
            sessions: Vec::new(),
        }
        .is_already_durable(&fresh_conn)
        .unwrap()
    );
}

#[test]
fn boot_quarantine_skips_post_commit_federation_readback_and_preserves_commit_and_integrity_faults()
{
    let mut fixture = FenceFixture::new();
    let path = fixture.root.database_path();
    let host_id = read_federation_host_identity(metadata_units_connection(&fixture)).unwrap();
    let v4_snapshot = {
        let mut inner = fixture.inner.lock().unwrap();
        inner.federation.local = Some(host_id);
        inner.federation.version = 4;
        inner.federation.store_binding = "C:/moved/other-store.sqlite".into();
        persist_locked_state_to_sqlite(&path, &inner).unwrap();
        PersistedState::from_inner(&inner)
    };
    let v4_image = federation_persist_image(&v4_snapshot);
    let mut expected_v5_snapshot = v4_snapshot.clone();
    expected_v5_snapshot.federation.admission_quarantine =
        Some(FederationQuarantineReason::StoreBindingChanged);
    expected_v5_snapshot.federation.version = 5;
    let expected_v5_image = federation_persist_image(&expected_v5_snapshot);

    // Checkpoint the WAL so copied fixtures carry the exact committed v4 image.
    fixture.cache.connection = None;
    let fresh_conn = rusqlite::Connection::open(&path).unwrap();
    fresh_conn
        .execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
        .unwrap();

    let commit_fault_root = TestTempRoot::create("federation-quarantine-commit-fault");
    let commit_fault_path = commit_fault_root.path().join("termal.sqlite");
    fs::copy(&path, &commit_fault_path).unwrap();

    let integrity_fault_root = TestTempRoot::create("federation-quarantine-integrity-fault");
    let integrity_fault_path = integrity_fault_root.path().join("termal.sqlite");
    fs::copy(&path, &integrity_fault_path).unwrap();

    // 1. Normal boot quarantine skips synchronous post-commit
    //    verify_federation_write: exactly 2 reads =
    //    (1) bind_loaded_federation boot marker check +
    //    (2) persist_detected_federation_quarantine pre-commit
    //        write_federation_host_generation check; 0 post-commit readbacks.
    TEST_FEDERATION_IMAGE_READS.with(|count| count.set(0));
    let loaded = load_state(&path).unwrap().unwrap();
    assert_eq!(
        loaded.federation.admission_quarantine,
        Some(FederationQuarantineReason::StoreBindingChanged)
    );
    assert_eq!(loaded.federation.version, 5);
    assert_eq!(TEST_FEDERATION_IMAGE_READS.with(|count| count.get()), 2);
    assert!(
        PersistFenceTarget::Federation(expected_v5_image.clone())
            .is_already_durable(&fresh_conn)
            .unwrap()
    );
    assert!(
        crate::federation::entrypoints::FederationBindingsFence {
            image: expected_v5_image.clone(),
            sessions: Vec::new(),
        }
        .is_already_durable(&fresh_conn)
        .unwrap()
    );

    // 2. Actual SQLite COMMIT failure during quarantine propagates without
    //    reclassification, performs only the 2 pre-commit reads, leaves
    //    StateInner unpublished, and preserves the prior durable v4 image.
    let mut commit_fault_inner = StateInner::new();
    *commit_fault_inner.federation = (*v4_snapshot.federation).clone();
    commit_fault_inner.preferences.federation = v4_snapshot.preferences.federation.clone();
    let commit_pred_before = commit_fault_inner
        .metadata_predecessor
        .load(std::sync::atomic::Ordering::Acquire);
    let commit_conn = rusqlite::Connection::open(&commit_fault_path).unwrap();
    commit_conn
        .execute_batch("PRAGMA foreign_keys = ON;")
        .unwrap();
    install_deferred_commit_fault(&commit_conn);
    let mut commit_conn_opt = Some(commit_conn);
    TEST_FEDERATION_IMAGE_READS.with(|count| count.set(0));
    let quarantine_commit_err = prepare_federation_boot(
        &mut commit_fault_inner,
        &commit_fault_path,
        &mut commit_conn_opt,
    )
    .unwrap_err();
    assert_eq!(TEST_FEDERATION_IMAGE_READS.with(|count| count.get()), 2);
    assert!(
        !quarantine_commit_err.is::<PersistCommitUnverified>(),
        "quarantine COMMIT failure must preserve existing error semantics: {quarantine_commit_err:#}"
    );
    assert!(
        format!("{quarantine_commit_err:#}")
            .to_ascii_lowercase()
            .contains("foreign key"),
        "expected deferred FK COMMIT failure, got: {quarantine_commit_err:#}"
    );
    assert!(commit_fault_inner.federation.admission_quarantine.is_none());
    assert_eq!(commit_fault_inner.federation.version, 4);
    assert_eq!(
        commit_fault_inner
            .metadata_predecessor
            .load(std::sync::atomic::Ordering::Acquire),
        commit_pred_before
    );
    assert!(!commit_fault_inner.federation_durable);
    drop(commit_conn_opt);

    let commit_fresh_conn = rusqlite::Connection::open(&commit_fault_path).unwrap();
    assert!(
        PersistFenceTarget::Federation(v4_image)
            .is_already_durable(&commit_fresh_conn)
            .unwrap(),
        "failed quarantine COMMIT must preserve prior durable v4 image"
    );
    assert!(
        !PersistFenceTarget::Federation(expected_v5_image.clone())
            .is_already_durable(&commit_fresh_conn)
            .unwrap(),
        "failed quarantine COMMIT must not persist v5 quarantine"
    );

    // 3. Quarantine post-commit integrity failure remains fatal with its
    //    existing error classification, performs only the 2 pre-commit reads,
    //    and leaves StateInner unpublished — while SQLite ALREADY holds the
    //    committed v5 quarantine BEFORE any subsequent recovery boot runs.
    let mut integrity_inner = StateInner::new();
    *integrity_inner.federation = (*v4_snapshot.federation).clone();
    integrity_inner.preferences.federation = v4_snapshot.preferences.federation.clone();
    let integrity_pred_before = integrity_inner
        .metadata_predecessor
        .load(std::sync::atomic::Ordering::Acquire);
    let mut integrity_conn_opt = Some(rusqlite::Connection::open(&integrity_fault_path).unwrap());
    TEST_FEDERATION_IMAGE_READS.with(|count| count.set(0));
    METADATA_COMMIT_INTEGRITY_FAULT.with(|fault| fault.set(true));
    let quarantine_integrity_err = prepare_federation_boot(
        &mut integrity_inner,
        &integrity_fault_path,
        &mut integrity_conn_opt,
    )
    .unwrap_err();
    // 2 reads: (1) bind_loaded_federation marker check + (2) pre-commit write_federation_host_generation.
    assert_eq!(TEST_FEDERATION_IMAGE_READS.with(|count| count.get()), 2);
    assert!(
        !quarantine_integrity_err.is::<PersistCommitUnverified>(),
        "quarantine integrity failure must preserve existing error semantics: {quarantine_integrity_err:#}"
    );
    assert!(
        format!("{quarantine_integrity_err:#}")
            .contains("injected metadata post-commit integrity failure"),
        "expected injected integrity error, got: {quarantine_integrity_err:#}"
    );
    assert!(
        integrity_inner.federation.admission_quarantine.is_none(),
        "failed quarantine integrity check must not publish quarantined federation state"
    );
    assert_eq!(integrity_inner.federation.version, 4);
    assert_eq!(
        integrity_inner
            .metadata_predecessor
            .load(std::sync::atomic::Ordering::Acquire),
        integrity_pred_before,
        "failed quarantine integrity check must not advance metadata_predecessor"
    );
    assert!(!integrity_inner.federation_durable);
    drop(integrity_conn_opt);

    // Assert the committed v5 quarantine image directly via independent fences
    // BEFORE invoking load_state so a second boot cannot mask an uncommitted first attempt.
    let integrity_fresh_conn = rusqlite::Connection::open(&integrity_fault_path).unwrap();
    assert!(
        PersistFenceTarget::Federation(expected_v5_image.clone())
            .is_already_durable(&integrity_fresh_conn)
            .unwrap(),
        "first quarantine attempt must already have committed v5 before integrity failure"
    );
    assert!(
        crate::federation::entrypoints::FederationBindingsFence {
            image: expected_v5_image,
            sessions: Vec::new(),
        }
        .is_already_durable(&integrity_fresh_conn)
        .unwrap()
    );

    // Subsequent boot observes the already-committed quarantine with only 1
    // boot marker read (no second quarantine write).
    TEST_FEDERATION_IMAGE_READS.with(|count| count.set(0));
    let recovered = load_state(&integrity_fault_path).unwrap().unwrap();
    assert_eq!(TEST_FEDERATION_IMAGE_READS.with(|count| count.get()), 1);
    assert_eq!(
        recovered.federation.admission_quarantine,
        Some(FederationQuarantineReason::StoreBindingChanged)
    );
    assert_eq!(recovered.federation.version, 5);
}

fn sample_stage2_obligation(root: &FsPath, id: &str) -> EngramSessionObligation {
    let connection = EngramConnectionConfig {
        binary_path: PathBuf::from("engram"),
        project_file: root.join(".engram-project"),
        home: root.to_path_buf(),
        project_root: root.to_path_buf(),
        actor_id: "stage2-actor".to_owned(),
        actor_context: None,
        session_id: "producer-session".to_owned(),
    };
    EngramSessionObligation {
        id: id.to_owned(),
        project_id: "stage2-project".to_owned(),
        authority: EngramAuthorityStoreKey {
            database_path: root.join("historical.sqlite"),
            project_id: "historical-project".into(),
        },
        authority_confirmed: true,
        connection,
        external_ref: "termal:session:old-local-session".to_owned(),
        local_session_id: "old-local-session".to_owned(),
        owner_generation: 1,
        prompt_id: None,
        routing_token: "old-token".to_owned(),
        grant_id: "old-grant".to_owned(),
        kind: EngramSessionObligationKind::CheckpointContainment,
        phase: EngramSessionObligationPhase::Sent,
        basis: EngramSessionObligationBasis::CheckpointUnsettled,
        reason_code: "GrantScopeMismatch".to_owned(),
        frozen_request: json!({
            "operation": "turn_checkpoint",
            "routing_token": "old-token",
            "grant_id": "old-grant",
            "next_intent": "exit",
            "idempotency_key": format!("frozen-checkpoint-key-{id}"),
        }),
        settlement_evidence: Value::Null,
    }
}

#[test]
fn revision_only_persist_tick_skips_historical_scans_and_unchanged_metadata_cloning_and_serialization()
 {
    let mut fixture = FenceFixture::new();
    let host_id = read_federation_host_identity(metadata_units_connection(&fixture)).unwrap();
    let obligation_root = fixture.root.path.clone();
    let (target_session_id, target_delegation_id, leaf_child_session_id, leaf_child_delegation_id) = {
        let mut inner = fixture.inner.lock().unwrap();
        inner.federation.local = Some(host_id);
        inner.federation.version = 3;
        inner.federation.store_binding = "C:/example/termal.sqlite".into();
        inner.preferences.default_codex_model = "gpt-5.4-initial".into();
        inner.codex.notices.push(CodexNotice {
            kind: crate::wire::CodexNoticeKind::RuntimeNotice,
            level: crate::wire::CodexNoticeLevel::Info,
            title: "Initial notice".into(),
            detail: "Populated codex metadata".into(),
            timestamp: "2026-12-15T00:00:00Z".into(),
            code: None,
        });
        inner
            .engram_session_obligations
            .entries
            .push(sample_stage2_obligation(&obligation_root, "obl-1"));
        // Place unrelated historical rows before the target rows so any scan
        // or linear lookup beyond the mutated entry increments the counters.
        let mut root_session = String::new();
        let mut target_session = String::new();
        let mut target_delegation = String::new();
        let mut leaf_child_session = String::new();
        let mut leaf_child_delegation = String::new();
        for i in 0..4 {
            let sid = inner
                .create_session(
                    Agent::Codex,
                    Some(format!("Hist {i}")),
                    "C:/example".into(),
                    None,
                    None,
                )
                .session
                .id
                .clone();
            if i == 0 {
                root_session = sid.clone();
            }
            let del_id = format!("delegation-hist-{i:04}");
            if i == 2 {
                target_session = sid.clone();
                target_delegation = del_id.clone();
            } else if i == 3 {
                leaf_child_session = sid.clone();
                leaf_child_delegation = del_id.clone();
            }
            inner.delegations.push(
                serde_json::from_value(json!({
                    "id": del_id,
                    "parentSessionId": root_session,
                    "childSessionId": sid,
                    "mode": "reviewer",
                    "status": "completed",
                    "title": format!("Historical {i}"),
                    "prompt": "Review",
                    "cwd": "C:/example",
                    "agent": "Codex",
                    "model": "gpt-6.2-sol",
                    "writePolicy": { "kind": "readOnly" },
                    "createdAt": "2026-12-15T00:00:00Z",
                    "startedAt": "2026-12-15T00:00:01Z",
                    "completedAt": "2026-12-15T00:00:02Z"
                }))
                .unwrap(),
            );
            let idx = inner.delegations.len() - 1;
            inner.mark_delegation_mutated(idx);
        }
        (
            target_session,
            target_delegation,
            leaf_child_session,
            leaf_child_delegation,
        )
    };

    // Tick 1 warms cache.metadata_units, cache.federation, and watermarks.
    let mut watermark = 0;
    let tick1_delta = {
        let mut inner = fixture.inner.lock().unwrap();
        let delta = inner.collect_persist_delta(watermark);
        watermark = delta.watermark;
        delta
    };
    fixture.write(&tick1_delta).unwrap();

    let tracked_four = [
        "federation",
        "engramSessionObligations",
        "codex",
        "preferences",
    ];

    // Tick 2: unchanged revision-only persist tick.
    fixture.inner.lock().unwrap().revision += 1;
    let observer = Arc::new(PersistObserver::default());
    let scope = observer.begin_at(std::time::Instant::now());
    crate::state::TEST_PERSIST_DELTA_PLAN_STATS
        .with(|cell| cell.set(crate::state::TestPersistDeltaPlanStats::default()));
    crate::persist::TEST_METADATA_SERIALIZED_FIELDS.with(|fields| fields.borrow_mut().clear());
    TEST_METADATA_UNIT_QUERY_STATS.with(|cell| cell.set(TestMetadataUnitQueryStats::default()));
    TEST_METADATA_UNIT_WRITE_STATS.with(|cell| cell.set(TestMetadataUnitWriteStats::default()));
    reset_test_checkpoint_write_cut_stats();

    let rev_only_delta = {
        let mut inner = fixture.inner.lock().unwrap();
        let delta = inner.collect_persist_delta(watermark);
        watermark = delta.watermark;
        delta
    };
    fixture.write(&rev_only_delta).unwrap();
    scope.finish(true, &PersistTickTimings::default());

    let rev_plan_stats = crate::state::TEST_PERSIST_DELTA_PLAN_STATS.with(|cell| cell.get());
    let rev_cloned = observer.snapshot_at(std::time::Instant::now()).recent[0]
        .counts
        .metadata_cloned_fields
        .clone();
    let rev_serialized =
        crate::persist::TEST_METADATA_SERIALIZED_FIELDS.with(|fields| fields.borrow().clone());
    let rev_query = TEST_METADATA_UNIT_QUERY_STATS.with(|cell| cell.get());
    let rev_write = TEST_METADATA_UNIT_WRITE_STATS.with(|cell| cell.get());
    let rev_checkpoint = test_checkpoint_write_cut_stats();

    assert_eq!(rev_plan_stats.session_scans, 0);
    assert_eq!(rev_plan_stats.delegation_scans, 0);
    assert_eq!(rev_plan_stats.hidden_retention_passes, 0);
    assert_eq!(rev_plan_stats.session_index_rebuilds, 0);
    assert_eq!(rev_plan_stats.delegation_index_position_visits, 0);
    assert_eq!(rev_plan_stats.linear_session_lookups, 0);
    assert!(rev_only_delta.changed_sessions.is_empty());
    assert!(
        rev_only_delta
            .changed_delegations
            .as_ref()
            .is_none_or(Vec::is_empty)
    );
    for field in tracked_four {
        assert!(
            !rev_cloned.contains(&field),
            "unchanged revision-only tick must not clone {field}: {rev_cloned:?}"
        );
        assert!(
            !rev_serialized.contains(&field),
            "unchanged revision-only tick must not JSON-serialize {field}: {rev_serialized:?}"
        );
    }
    assert_eq!(rev_query.rows_decoded, 5);
    assert_eq!(rev_query.fullscan_steps, 0);
    assert_eq!(rev_write.federation_cache_hits, 1);
    assert_eq!(rev_write.federation_full_checks, 0);
    assert_eq!(rev_checkpoint.ledger_parses, 0);

    let full = project_metadata_units(&PersistedState::metadata_from_inner(
        &fixture.inner.lock().unwrap(),
    ))
    .unwrap();
    assert_eq!(
        read_metadata_units_unchecked(metadata_units_connection(&fixture)).unwrap(),
        full
    );
    verify_federation_write(
        metadata_units_connection(&fixture),
        &PersistedState::metadata_from_inner(&fixture.inner.lock().unwrap()),
    )
    .unwrap();

    // Tick 3: mutate 1 single session -> scans exactly 1 session, 0 delegations,
    // and still clones/serializes none of the 4 unchanged metadata fields.
    {
        let mut inner = fixture.inner.lock().unwrap();
        inner
            .session_mut(&target_session_id)
            .unwrap()
            .session
            .preview = "updated preview".into();
    }
    let observer = Arc::new(PersistObserver::default());
    let scope = observer.begin_at(std::time::Instant::now());
    crate::state::TEST_PERSIST_DELTA_PLAN_STATS
        .with(|cell| cell.set(crate::state::TestPersistDeltaPlanStats::default()));
    crate::persist::TEST_METADATA_SERIALIZED_FIELDS.with(|fields| fields.borrow_mut().clear());
    let sess_delta = {
        let mut inner = fixture.inner.lock().unwrap();
        let delta = inner.collect_persist_delta(watermark);
        watermark = delta.watermark;
        delta
    };
    fixture.write(&sess_delta).unwrap();
    scope.finish(true, &PersistTickTimings::default());
    let sess_plan_stats = crate::state::TEST_PERSIST_DELTA_PLAN_STATS.with(|cell| cell.get());
    let sess_cloned = observer.snapshot_at(std::time::Instant::now()).recent[0]
        .counts
        .metadata_cloned_fields
        .clone();
    let sess_serialized =
        crate::persist::TEST_METADATA_SERIALIZED_FIELDS.with(|fields| fields.borrow().clone());
    assert_eq!(sess_plan_stats.session_scans, 1);
    assert_eq!(sess_plan_stats.delegation_scans, 0);
    assert_eq!(sess_plan_stats.session_index_rebuilds, 0);
    assert_eq!(sess_plan_stats.linear_session_lookups, 0);
    assert_eq!(sess_delta.changed_sessions.len(), 1);
    for field in tracked_four {
        assert!(!sess_cloned.contains(&field));
        assert!(!sess_serialized.contains(&field));
    }

    // Tick 3b: appending 1 new ordinary session and removing 1 session
    // must stay indexed with 0 full SessionIdIndex rebuilds.
    let appended_id = {
        let mut inner = fixture.inner.lock().unwrap();
        inner
            .create_session(
                Agent::Codex,
                Some("Appended".into()),
                "C:/example".into(),
                None,
                None,
            )
            .session
            .id
            .clone()
    };
    crate::state::TEST_PERSIST_DELTA_PLAN_STATS
        .with(|cell| cell.set(crate::state::TestPersistDeltaPlanStats::default()));
    let append_delta = {
        let mut inner = fixture.inner.lock().unwrap();
        let delta = inner.collect_persist_delta(watermark);
        watermark = delta.watermark;
        delta
    };
    fixture.write(&append_delta).unwrap();
    let append_plan_stats = crate::state::TEST_PERSIST_DELTA_PLAN_STATS.with(|cell| cell.get());
    assert_eq!(append_plan_stats.session_scans, 1);
    assert_eq!(append_plan_stats.session_index_rebuilds, 0);
    assert_eq!(append_delta.changed_sessions.len(), 1);
    assert_eq!(append_delta.changed_sessions[0].session.id, appended_id);

    {
        let mut inner = fixture.inner.lock().unwrap();
        let remove_idx = inner.indexed_session(&appended_id).unwrap();
        assert!(inner.remove_session_at(remove_idx).is_some());
        inner
            .session_mut(&target_session_id)
            .unwrap()
            .session
            .preview = "after removal".into();
    }
    crate::state::TEST_PERSIST_DELTA_PLAN_STATS
        .with(|cell| cell.set(crate::state::TestPersistDeltaPlanStats::default()));
    let remove_delta = {
        let mut inner = fixture.inner.lock().unwrap();
        let delta = inner.collect_persist_delta(watermark);
        watermark = delta.watermark;
        delta
    };
    fixture.write(&remove_delta).unwrap();
    let remove_plan_stats = crate::state::TEST_PERSIST_DELTA_PLAN_STATS.with(|cell| cell.get());
    assert_eq!(remove_plan_stats.session_scans, 1);
    assert_eq!(remove_plan_stats.session_index_rebuilds, 0);

    // Tick 3c: production post-commit cold-transcript recheck on a retained
    // finished leaf child must use indexed delegation lookups regardless of
    // historical delegation count.
    let cold_recheck_stats = {
        let mut inner = fixture.inner.lock().unwrap();
        let now = std::time::Instant::now();
        let child_idx = inner.indexed_session(&leaf_child_session_id).unwrap();
        inner.sessions[child_idx].session.parent_delegation_id =
            Some(leaf_child_delegation_id.clone());
        inner.sessions[child_idx].session.status = SessionStatus::Idle;
        inner.sessions[child_idx].active_turn_file_change_grace_deadline =
            Some(now + std::time::Duration::from_secs(60));
        inner.enroll_cold_transcript_recheck(&leaf_child_session_id);
        crate::state::TEST_PERSIST_DELTA_PLAN_STATS
            .with(|cell| cell.set(crate::state::TestPersistDeltaPlanStats::default()));
        let _ = inner.trim_cold_transcript_candidates_at(watermark, now);
        inner.sessions[child_idx].active_turn_file_change_grace_deadline = None;
        inner.sessions[child_idx].session.parent_delegation_id = None;
        crate::state::TEST_PERSIST_DELTA_PLAN_STATS.with(|cell| cell.get())
    };
    assert_eq!(cold_recheck_stats.session_index_rebuilds, 0);
    assert_eq!(cold_recheck_stats.linear_session_lookups, 0);
    assert_eq!(
        cold_recheck_stats.cold_trim_delegation_visits, 1,
        "cold-transcript recheck must visit only the target child's delegation"
    );

    // Tick 4: mutate 1 single delegation -> scans 0 sessions, 1 delegation,
    // visits only the parent's incoming child links (not its 4 outgoing links),
    // and still clones/serializes none of the 4 unchanged metadata fields.
    {
        let mut inner = fixture.inner.lock().unwrap();
        let idx = inner.indexed_delegation(&target_delegation_id).unwrap();
        inner.delegations[idx].title = "Updated delegation title".into();
        inner.mark_delegation_mutated(idx);
    }
    let observer = Arc::new(PersistObserver::default());
    let scope = observer.begin_at(std::time::Instant::now());
    crate::state::TEST_PERSIST_DELTA_PLAN_STATS
        .with(|cell| cell.set(crate::state::TestPersistDeltaPlanStats::default()));
    crate::persist::TEST_METADATA_SERIALIZED_FIELDS.with(|fields| fields.borrow_mut().clear());
    let del_delta = {
        let mut inner = fixture.inner.lock().unwrap();
        let delta = inner.collect_persist_delta(watermark);
        watermark = delta.watermark;
        delta
    };
    fixture.write(&del_delta).unwrap();
    scope.finish(true, &PersistTickTimings::default());
    let del_plan_stats = crate::state::TEST_PERSIST_DELTA_PLAN_STATS.with(|cell| cell.get());
    let del_cloned = observer.snapshot_at(std::time::Instant::now()).recent[0]
        .counts
        .metadata_cloned_fields
        .clone();
    let del_serialized =
        crate::persist::TEST_METADATA_SERIALIZED_FIELDS.with(|fields| fields.borrow().clone());
    assert_eq!(del_plan_stats.session_scans, 0);
    assert_eq!(del_plan_stats.delegation_scans, 1);
    assert_eq!(del_plan_stats.hidden_retention_passes, 0);
    assert_eq!(del_plan_stats.session_index_rebuilds, 0);
    assert_eq!(del_plan_stats.linear_session_lookups, 0);
    // Root session has 1 self-edge in hist-0000 as child; it must NOT visit its 4 outgoing edges.
    assert_eq!(del_plan_stats.delegation_index_position_visits, 1);
    assert_eq!(del_delta.changed_delegations.as_ref().unwrap().len(), 1);
    for field in tracked_four {
        assert!(!del_cloned.contains(&field));
        assert!(!del_serialized.contains(&field));
    }

    // Tick 5: mutating one of the four metadata fields clones & serializes ONLY that field.
    for changed in tracked_four {
        {
            let mut inner = fixture.inner.lock().unwrap();
            match changed {
                "codex" => inner.codex.notices[0].detail = "Updated codex detail".into(),
                "preferences" => {
                    inner.preferences.default_codex_model = "gpt-5.4-updated".into();
                }
                "engramSessionObligations" => {
                    inner.engram_session_obligations.entries[0].owner_generation += 1;
                }
                "federation" => {
                    inner.federation.version += 1;
                }
                _ => unreachable!(),
            }
        }
        let observer = Arc::new(PersistObserver::default());
        let scope = observer.begin_at(std::time::Instant::now());
        crate::persist::TEST_METADATA_SERIALIZED_FIELDS.with(|fields| fields.borrow_mut().clear());
        let delta = {
            let mut inner = fixture.inner.lock().unwrap();
            let delta = inner.collect_persist_delta(watermark);
            watermark = delta.watermark;
            delta
        };
        fixture.write(&delta).unwrap();
        scope.finish(true, &PersistTickTimings::default());
        let cloned = observer.snapshot_at(std::time::Instant::now()).recent[0]
            .counts
            .metadata_cloned_fields
            .clone();
        let serialized =
            crate::persist::TEST_METADATA_SERIALIZED_FIELDS.with(|fields| fields.borrow().clone());
        assert!(
            cloned.contains(&changed),
            "changed field {changed} must be cloned"
        );
        assert!(
            serialized.contains(&changed),
            "changed field {changed} must be serialized"
        );
        for other in tracked_four {
            if other != changed {
                assert!(
                    !cloned.contains(&other),
                    "mutating {changed} must not clone unchanged {other}"
                );
                assert!(
                    !serialized.contains(&other),
                    "mutating {changed} must not serialize unchanged {other}"
                );
            }
        }
    }
    let full_final = project_metadata_units(&PersistedState::metadata_from_inner(
        &fixture.inner.lock().unwrap(),
    ))
    .unwrap();
    assert_eq!(
        read_metadata_units_unchecked(metadata_units_connection(&fixture)).unwrap(),
        full_final
    );
    verify_federation_write(
        metadata_units_connection(&fixture),
        &PersistedState::metadata_from_inner(&fixture.inner.lock().unwrap()),
    )
    .unwrap();
}

#[test]
fn omitted_federation_preferences_and_obligations_preserve_cold_cache_and_partial_safety_guards() {
    let mut fixture = FenceFixture::new();
    let host_id = read_federation_host_identity(metadata_units_connection(&fixture)).unwrap();
    let obligation_root = fixture.root.path.clone();
    {
        let mut inner = fixture.inner.lock().unwrap();
        inner.federation.local = Some(host_id);
        inner.federation.version = 2;
        inner.federation.store_binding = "C:/example/termal.sqlite".into();
        inner
            .engram_session_obligations
            .entries
            .push(sample_stage2_obligation(&obligation_root, "obl-cold"));
    }
    fixture.write(&fixture.collect()).unwrap();

    // 1. Clean cold cache with omitted engramSessionObligations proves the
    //    stored ledger against the adopted binding, runs full federation and
    //    cold ledger schema validation once, and re-warms both caches.
    fixture.cache.metadata_units = None;
    fixture.cache.federation = None;
    fixture.inner.lock().unwrap().revision += 1;
    let cold_omitted = fixture.collect();
    assert!(
        cold_omitted
            .metadata
            .metadata_collection_is_omitted("engramSessionObligations")
    );
    TEST_METADATA_UNIT_WRITE_STATS.with(|cell| cell.set(TestMetadataUnitWriteStats::default()));
    reset_test_checkpoint_write_cut_stats();
    fixture.write(&cold_omitted).unwrap();
    let cold_stats = TEST_METADATA_UNIT_WRITE_STATS.with(|cell| cell.get());
    assert_eq!(cold_stats.federation_full_checks, 1);
    assert_eq!(cold_stats.federation_cache_hits, 0);
    assert_eq!(test_checkpoint_write_cut_stats().ledger_parses, 1);

    fixture.inner.lock().unwrap().revision += 1;
    TEST_METADATA_UNIT_WRITE_STATS.with(|cell| cell.set(TestMetadataUnitWriteStats::default()));
    reset_test_checkpoint_write_cut_stats();
    fixture.write(&fixture.collect()).unwrap();
    let rewarmed_stats = TEST_METADATA_UNIT_WRITE_STATS.with(|cell| cell.get());
    assert_eq!(rewarmed_stats.federation_cache_hits, 1);
    assert_eq!(rewarmed_stats.federation_full_checks, 0);
    assert_eq!(test_checkpoint_write_cut_stats().ledger_parses, 0);

    // 2. Same-connection mutation that alters engramSessionObligations without
    //    bumping metadata_generation triggers Revalidate; the omitted-ledger
    //    tick must refuse with PersistMetadataSnapshotStale instead of comparing
    //    the diverged store with itself, then recapture the authoritative ledger.
    {
        let connection = metadata_units_connection(&fixture);
        let updated = connection
            .execute(
                "UPDATE state_metadata_units SET value_json = '[]' WHERE field_name = 'engramSessionObligations' AND item_key = '/entries'",
                [],
            )
            .unwrap();
        assert_eq!(updated, 1);
    }
    fixture.inner.lock().unwrap().revision += 1;
    let diverged_omitted = fixture.collect();
    assert!(
        diverged_omitted
            .metadata
            .metadata_collection_is_omitted("engramSessionObligations")
    );
    let err = fixture.write(&diverged_omitted).unwrap_err();
    assert!(
        err.downcast_ref::<PersistMetadataSnapshotStale>().is_some(),
        "diverged obligations on Revalidate must refuse omitted capture: {err:#}"
    );
    let repaired = fixture.collect();
    assert!(
        !repaired
            .metadata
            .metadata_collection_is_omitted("engramSessionObligations")
    );
    fixture.write(&repaired).unwrap();
    let full_after_repair = project_metadata_units(&PersistedState::metadata_from_inner(
        &fixture.inner.lock().unwrap(),
    ))
    .unwrap();
    assert_eq!(
        read_metadata_units_unchecked(metadata_units_connection(&fixture)).unwrap(),
        full_after_repair
    );

    // 3. Same divergence with a cold cache (cache.metadata_units = None) must
    //    also fail closed against the adopted obligation binding and force an
    //    authoritative recapture.
    {
        let connection = metadata_units_connection(&fixture);
        let updated = connection
            .execute(
                "UPDATE state_metadata_units SET value_json = '[]' WHERE field_name = 'engramSessionObligations' AND item_key = '/entries'",
                [],
            )
            .unwrap();
        assert_eq!(updated, 1);
    }
    fixture.cache.metadata_units = None;
    fixture.inner.lock().unwrap().revision += 1;
    let diverged_cold = fixture.collect();
    assert!(
        diverged_cold
            .metadata
            .metadata_collection_is_omitted("engramSessionObligations")
    );
    let err = fixture.write(&diverged_cold).unwrap_err();
    assert!(
        err.downcast_ref::<PersistMetadataSnapshotStale>().is_some(),
        "diverged obligations on cold cache must refuse omitted capture: {err:#}"
    );
    let repaired_cold = fixture.collect();
    assert!(
        !repaired_cold
            .metadata
            .metadata_collection_is_omitted("engramSessionObligations")
    );
    fixture.write(&repaired_cold).unwrap();
    let full_after_cold_repair = project_metadata_units(&PersistedState::metadata_from_inner(
        &fixture.inner.lock().unwrap(),
    ))
    .unwrap();
    assert_eq!(
        read_metadata_units_unchecked(metadata_units_connection(&fixture)).unwrap(),
        full_after_cold_repair
    );

    // 3. Changing preferences.federation while federation is omitted (same version)
    //    must miss the cache and fail closed with stale federation content.
    {
        let mut inner = fixture.inner.lock().unwrap();
        inner.preferences.federation.enabled = !inner.preferences.federation.enabled;
    }
    TEST_METADATA_UNIT_WRITE_STATS.with(|cell| cell.set(TestMetadataUnitWriteStats::default()));
    let err = fixture.write(&fixture.collect()).unwrap_err();
    assert!(
        format!("{err:#}").contains("stale federation content"),
        "unexpected error: {err:#}"
    );
    assert_eq!(
        TEST_METADATA_UNIT_WRITE_STATS
            .with(|cell| cell.get())
            .federation_full_checks,
        1
    );
}

#[test]
fn stage2_rollback_and_bind_owner_preserve_dirty_sessions_and_hidden_ancestors() {
    // 1. Remote rollback restores removed dirty session rows AND their dirty
    //    indexes so the next range-based persist plan does not drop pending writes.
    let mut inner = StateInner::new();
    let proxy_id = inner
        .create_session(
            Agent::Codex,
            Some("Dirty Proxy".into()),
            "C:/example".into(),
            None,
            None,
        )
        .session
        .id
        .clone();
    let watermark = inner.collect_persist_delta(0).watermark;
    inner.session_mut(&proxy_id).unwrap().session.preview = "pending-before-rollback".into();
    let rollback = crate::RemoteSyncRollback::capture(&inner);
    inner.retain_sessions(|record| record.session.id != proxy_id);
    assert!(inner.indexed_session(&proxy_id).is_none());
    rollback.restore(&mut inner);
    let plan_delta = inner.collect_persist_delta(watermark);
    assert_eq!(
        plan_delta
            .changed_sessions
            .iter()
            .map(|row| row.session.id.as_str())
            .collect::<Vec<_>>(),
        vec![proxy_id.as_str()],
        "restored dirty session must remain scheduled after rollback"
    );

    // 2. Acquiring source_root_bind_owner without bumping a session mutation
    //    stamp still runs hidden-ancestor retention on the next persist plan,
    //    and a subsequent unchanged tick runs 0 retention passes.
    let mut inner = StateInner::new();
    let parent_id = inner
        .create_session(
            Agent::Codex,
            Some("Hidden Ancestor".into()),
            "C:/example".into(),
            None,
            None,
        )
        .session
        .id
        .clone();
    let child_id = inner
        .create_session(
            Agent::Codex,
            Some("Child Owner".into()),
            "C:/example".into(),
            None,
            None,
        )
        .session
        .id
        .clone();
    inner.delegations.push(
        serde_json::from_value(json!({
            "id": "delegation-bind-ancestor",
            "parentSessionId": parent_id,
            "childSessionId": child_id,
            "mode": "reviewer",
            "status": "completed",
            "title": "Child",
            "prompt": "Review",
            "cwd": "C:/example",
            "agent": "Codex",
            "model": "gpt-6.2-sol",
            "writePolicy": { "kind": "readOnly" },
            "createdAt": "2026-12-15T00:00:00Z",
            "startedAt": "2026-12-15T00:00:01Z",
            "completedAt": "2026-12-15T00:00:02Z"
        }))
        .unwrap(),
    );
    inner.mark_delegation_mutated(0);
    let parent_idx = inner.indexed_session(&parent_id).unwrap();
    inner.sessions[parent_idx].hidden = true;
    let watermark = inner.collect_persist_delta(0).watermark;
    assert!(inner.sessions[parent_idx].hidden);

    // Drive the production bind-owner acquisition helper in roots.rs without
    // stamping the child or setting hidden_retention_dirty by hand.
    crate::engram::source::acquire_source_root_bind_owner_locked(
        &mut inner,
        &child_id,
        Uuid::new_v4(),
    )
    .unwrap();
    assert!(inner.hidden_retention_dirty);
    crate::state::TEST_PERSIST_DELTA_PLAN_STATS
        .with(|cell| cell.set(crate::state::TestPersistDeltaPlanStats::default()));
    let delta_after_bind = inner.collect_persist_delta(watermark);
    let bind_stats = crate::state::TEST_PERSIST_DELTA_PLAN_STATS.with(|cell| cell.get());
    assert_eq!(bind_stats.hidden_retention_passes, 1);
    assert!(
        !inner.sessions[parent_idx].hidden,
        "hidden ancestor must be unhidden when child acquires source_root_bind_owner"
    );

    // Next unchanged revision-only tick runs 0 retention passes.
    inner.revision += 1;
    crate::state::TEST_PERSIST_DELTA_PLAN_STATS
        .with(|cell| cell.set(crate::state::TestPersistDeltaPlanStats::default()));
    let _ = inner.collect_persist_delta(delta_after_bind.watermark);
    let quiet_stats = crate::state::TEST_PERSIST_DELTA_PLAN_STATS.with(|cell| cell.get());
    assert_eq!(quiet_stats.hidden_retention_passes, 0);
}

fn stage2_observation_binding() -> EngramControlWorkBinding {
    EngramControlWorkBinding {
        root_execution_id: "stage2-observation-root".into(),
        work_id: "stage2-observation-work".into(),
        run_id: "stage2-observation-run".into(),
        claim_id: "stage2-observation-claim".into(),
        work_revision: 1,
        claim_fence: 1,
    }
}

fn stage2_observation_trace() -> EngramRuntimeObservedTurn {
    let mut trace = EngramRuntimeObservedTurn::started("stage2-observed-prompt".into(), 1);
    trace.host_turn_ref = "stage2-turn-fixture".into();
    trace
}

#[test]
fn visible_duty_sessions_skip_hidden_retention_when_no_hidden_ancestors_exist() {
    let mut inner = StateInner::new();
    let root_id = inner
        .create_session(
            Agent::Codex,
            Some("Visible Root".into()),
            "C:/example".into(),
            None,
            None,
        )
        .session
        .id;
    // Give the visible root 3 outgoing delegations and target the last child
    // so any outgoing-edge traversal on the root is immediately visible in the counter.
    let mut leaf_id = String::new();
    let mut leaf_delegation_id = String::new();
    for i in 0..3 {
        let sid = inner
            .create_session(
                Agent::Codex,
                Some(format!("Visible Child {i}")),
                "C:/example".into(),
                None,
                None,
            )
            .session
            .id;
        let del_id = format!("delegation-visible-{i:04}");
        inner.delegations.push(
            serde_json::from_value(json!({
                "id": del_id,
                "parentSessionId": root_id,
                "childSessionId": sid,
                "mode": "reviewer",
                "status": "completed",
                "title": format!("Child {i}"),
                "prompt": "Review",
                "cwd": "C:/example",
                "agent": "Codex",
                "model": "gpt-6.2-sol",
                "writePolicy": { "kind": "readOnly" },
                "createdAt": "2026-12-15T00:00:00Z",
                "startedAt": "2026-12-15T00:00:01Z",
                "completedAt": "2026-12-15T00:00:02Z"
            }))
            .unwrap(),
        );
        let idx = inner.delegations.len() - 1;
        inner.mark_delegation_mutated(idx);
        leaf_id = sid;
        leaf_delegation_id = del_id;
    }
    let watermark = inner.collect_persist_delta(0).watermark;

    // 1. Visible duty child one hop below a visible root with 3 outgoing
    //    delegations visits only its single incoming link (1) and 0 outgoing links.
    {
        let record = inner.session_mut(&leaf_id).unwrap();
        record.engram.unadmitted_active_turn = Some(stage2_observation_trace());
        record.engram.work_binding = Some(stage2_observation_binding());
    }
    crate::state::TEST_PERSIST_DELTA_PLAN_STATS
        .with(|cell| cell.set(crate::state::TestPersistDeltaPlanStats::default()));
    let duty_delta = inner.collect_persist_delta(watermark);
    let duty_stats = crate::state::TEST_PERSIST_DELTA_PLAN_STATS.with(|cell| cell.get());
    assert_eq!(duty_stats.hidden_retention_passes, 0);
    assert_eq!(duty_stats.session_scans, 1);
    assert_eq!(duty_stats.delegation_scans, 0);
    assert_eq!(duty_stats.session_index_rebuilds, 0);
    assert_eq!(duty_stats.linear_session_lookups, 0);
    assert_eq!(
        duty_stats.delegation_index_position_visits, 1,
        "hidden-ancestor check must visit only incoming child links, never the root's outgoing delegations"
    );
    assert_eq!(duty_delta.changed_sessions.len(), 1);

    // 2. Visible root acquiring source_root_bind_owner via the production helper
    //    leaves hidden_retention_dirty false and visits 0 outgoing delegations.
    crate::state::TEST_PERSIST_DELTA_PLAN_STATS
        .with(|cell| cell.set(crate::state::TestPersistDeltaPlanStats::default()));
    crate::engram::source::acquire_source_root_bind_owner_locked(
        &mut inner,
        &root_id,
        Uuid::new_v4(),
    )
    .unwrap();
    assert!(!inner.hidden_retention_dirty);
    let acquire_stats = crate::state::TEST_PERSIST_DELTA_PLAN_STATS.with(|cell| cell.get());
    assert_eq!(acquire_stats.delegation_index_position_visits, 0);
    assert_eq!(acquire_stats.linear_session_lookups, 0);

    inner.session_mut(&root_id).unwrap().session.preview = "root with bind owner".into();
    crate::state::TEST_PERSIST_DELTA_PLAN_STATS
        .with(|cell| cell.set(crate::state::TestPersistDeltaPlanStats::default()));
    let bind_delta = inner.collect_persist_delta(duty_delta.watermark);
    let bind_stats = crate::state::TEST_PERSIST_DELTA_PLAN_STATS.with(|cell| cell.get());
    assert_eq!(bind_stats.hidden_retention_passes, 0);
    assert_eq!(bind_stats.session_scans, 1);
    assert_eq!(bind_stats.delegation_scans, 0);
    assert_eq!(bind_stats.session_index_rebuilds, 0);
    assert_eq!(bind_stats.delegation_index_position_visits, 0);
    assert_eq!(bind_stats.linear_session_lookups, 0);
    assert_eq!(bind_delta.changed_sessions.len(), 1);

    // 3. Ordinary delegation status/title update under the visible root visits
    //    0 outgoing links on the root while checking for hidden ancestors.
    {
        let idx = inner.indexed_delegation(&leaf_delegation_id).unwrap();
        inner.delegations[idx].title = "Updated visible child".into();
        inner.mark_delegation_mutated(idx);
    }
    crate::state::TEST_PERSIST_DELTA_PLAN_STATS
        .with(|cell| cell.set(crate::state::TestPersistDeltaPlanStats::default()));
    let del_delta = inner.collect_persist_delta(bind_delta.watermark);
    let del_stats = crate::state::TEST_PERSIST_DELTA_PLAN_STATS.with(|cell| cell.get());
    assert_eq!(del_stats.hidden_retention_passes, 0);
    assert_eq!(del_stats.session_scans, 0);
    assert_eq!(del_stats.delegation_scans, 1);
    assert_eq!(del_stats.session_index_rebuilds, 0);
    assert_eq!(del_stats.delegation_index_position_visits, 0);
    assert_eq!(del_stats.linear_session_lookups, 0);
    assert_eq!(del_delta.changed_delegations.as_ref().unwrap().len(), 1);
}

#[test]
fn hidden_ancestors_retained_across_multihop_duty_and_new_delegation_link() {
    let push_delegation = |inner: &mut StateInner, id: &str, parent: &str, child: &str| {
        inner.delegations.push(
            serde_json::from_value(json!({
                "id": id,
                "parentSessionId": parent,
                "childSessionId": child,
                "mode": "reviewer",
                "status": "completed",
                "title": id,
                "prompt": "Review",
                "cwd": "C:/example",
                "agent": "Codex",
                "model": "gpt-6.2-sol",
                "writePolicy": { "kind": "readOnly" },
                "createdAt": "2026-12-15T00:00:00Z",
                "startedAt": "2026-12-15T00:00:01Z",
                "completedAt": "2026-12-15T00:00:02Z"
            }))
            .unwrap(),
        );
        let idx = inner.delegations.len() - 1;
        inner.mark_delegation_mutated(idx);
    };

    // Case 1: Multi-hop hidden grandparent (H -> M -> C) is unhidden when C
    // acquires active observation removal duty via session_mut.
    {
        let mut inner = StateInner::new();
        let grandparent = inner
            .create_session(
                Agent::Codex,
                Some("GP".into()),
                "C:/example".into(),
                None,
                None,
            )
            .session
            .id;
        let middle = inner
            .create_session(
                Agent::Codex,
                Some("Mid".into()),
                "C:/example".into(),
                None,
                None,
            )
            .session
            .id;
        let leaf = inner
            .create_session(
                Agent::Codex,
                Some("Leaf".into()),
                "C:/example".into(),
                None,
                None,
            )
            .session
            .id;
        push_delegation(&mut inner, "del-gp-mid", &grandparent, &middle);
        push_delegation(&mut inner, "del-mid-leaf", &middle, &leaf);
        let gp_idx = inner.indexed_session(&grandparent).unwrap();
        inner.sessions[gp_idx].hidden = true;
        let watermark = inner.collect_persist_delta(0).watermark;
        assert!(inner.sessions[gp_idx].hidden);
        assert!(inner.has_hidden_ancestor(&leaf));

        {
            let record = inner.session_mut(&leaf).unwrap();
            record.engram.unadmitted_active_turn = Some(stage2_observation_trace());
            record.engram.work_binding = Some(stage2_observation_binding());
        }
        crate::state::TEST_PERSIST_DELTA_PLAN_STATS
            .with(|cell| cell.set(crate::state::TestPersistDeltaPlanStats::default()));
        let delta = inner.collect_persist_delta(watermark);
        let stats = crate::state::TEST_PERSIST_DELTA_PLAN_STATS.with(|cell| cell.get());
        assert_eq!(stats.hidden_retention_passes, 1);
        assert_eq!(stats.session_index_rebuilds, 0);
        assert!(
            !inner.sessions[gp_idx].hidden,
            "multi-hop hidden grandparent must be unhidden when leaf acquires removal duty"
        );
        assert!(inner.sessions[gp_idx].engram.observation_delete_requested);

        // Next unchanged revision-only tick runs 0 retention passes.
        inner.revision += 1;
        crate::state::TEST_PERSIST_DELTA_PLAN_STATS
            .with(|cell| cell.set(crate::state::TestPersistDeltaPlanStats::default()));
        let _ = inner.collect_persist_delta(delta.watermark);
        assert_eq!(
            crate::state::TEST_PERSIST_DELTA_PLAN_STATS
                .with(|cell| cell.get())
                .hidden_retention_passes,
            0
        );
    }

    // Case 2: Newly added delegation linking an already-hidden ancestor to an
    // already-duty visible child triggers hidden retention and unhides the ancestor.
    {
        let mut inner = StateInner::new();
        let hidden_parent = inner
            .create_session(
                Agent::Codex,
                Some("Hidden Parent".into()),
                "C:/example".into(),
                None,
                None,
            )
            .session
            .id;
        let duty_child = inner
            .create_session(
                Agent::Codex,
                Some("Duty Child".into()),
                "C:/example".into(),
                None,
                None,
            )
            .session
            .id;
        let parent_idx = inner.indexed_session(&hidden_parent).unwrap();
        inner.sessions[parent_idx].hidden = true;
        {
            let child = inner.session_mut(&duty_child).unwrap();
            child.engram.unadmitted_active_turn = Some(stage2_observation_trace());
            child.engram.work_binding = Some(stage2_observation_binding());
        }
        let watermark = inner.collect_persist_delta(0).watermark;
        assert!(
            inner.sessions[parent_idx].hidden,
            "unlinked hidden parent stays hidden before delegation edge exists"
        );

        // Link hidden_parent -> duty_child without stamping either session.
        push_delegation(&mut inner, "del-late-link", &hidden_parent, &duty_child);
        crate::state::TEST_PERSIST_DELTA_PLAN_STATS
            .with(|cell| cell.set(crate::state::TestPersistDeltaPlanStats::default()));
        let delta = inner.collect_persist_delta(watermark);
        let stats = crate::state::TEST_PERSIST_DELTA_PLAN_STATS.with(|cell| cell.get());
        assert_eq!(stats.hidden_retention_passes, 1);
        assert_eq!(stats.delegation_scans, 1);
        assert_eq!(stats.session_index_rebuilds, 0);
        assert!(
            !inner.sessions[parent_idx].hidden,
            "hidden parent linked to an already-duty child must be unhidden"
        );

        inner.revision += 1;
        crate::state::TEST_PERSIST_DELTA_PLAN_STATS
            .with(|cell| cell.set(crate::state::TestPersistDeltaPlanStats::default()));
        let _ = inner.collect_persist_delta(delta.watermark);
        assert_eq!(
            crate::state::TEST_PERSIST_DELTA_PLAN_STATS
                .with(|cell| cell.get())
                .hidden_retention_passes,
            0
        );
    }
}

#[test]
fn post_commit_session_lookups_stay_indexed_without_rebuilds_or_linear_scans() {
    let fixture = FenceFixture::new();
    let (gemini_id, refused_id, leaf_child_id) = {
        let mut inner = fixture.inner.lock().unwrap();
        // Place an unrelated historical session and delegation before the targets
        // so any fallback to linear scanning is distinguished from a single keyed lookup.
        let root_id = inner
            .create_session(
                Agent::Codex,
                Some("Unrelated Root".into()),
                "C:/example".into(),
                None,
                None,
            )
            .session
            .id;
        let unrelated_child = inner
            .create_session(
                Agent::Codex,
                Some("Unrelated Child".into()),
                "C:/example".into(),
                None,
                None,
            )
            .session
            .id;
        let gemini_id = inner
            .create_session(
                Agent::Gemini,
                Some("Target Gemini".into()),
                "C:/example".into(),
                None,
                None,
            )
            .session
            .id;
        let refused_id = inner
            .create_session(
                Agent::Codex,
                Some("Target Refused".into()),
                "C:/example".into(),
                None,
                None,
            )
            .session
            .id;
        let leaf_child_id = inner
            .create_session(
                Agent::Codex,
                Some("Target Leaf".into()),
                "C:/example".into(),
                None,
                None,
            )
            .session
            .id;
        for (del_id, child_id) in [
            ("delegation-postcommit-unrelated", &unrelated_child),
            ("delegation-postcommit-leaf", &leaf_child_id),
        ] {
            inner.delegations.push(
                serde_json::from_value(json!({
                    "id": del_id,
                    "parentSessionId": root_id,
                    "childSessionId": child_id,
                    "mode": "reviewer",
                    "status": "completed",
                    "title": del_id,
                    "prompt": "Review",
                    "cwd": "C:/example",
                    "agent": "Codex",
                    "model": "gpt-6.2-sol",
                    "writePolicy": { "kind": "readOnly" },
                    "createdAt": "2026-12-15T00:00:00Z",
                    "startedAt": "2026-12-15T00:00:01Z",
                    "completedAt": "2026-12-15T00:00:02Z"
                }))
                .unwrap(),
            );
            let del_idx = inner.delegations.len() - 1;
            inner.mark_delegation_mutated(del_idx);
        }
        let child_idx = inner.indexed_session(&leaf_child_id).unwrap();
        inner.sessions[child_idx].session.parent_delegation_id =
            Some("delegation-postcommit-leaf".into());
        inner.sessions[child_idx].session.status = SessionStatus::Idle;
        inner.sessions[child_idx]
            .session
            .messages
            .push(Message::Text {
                id: "message-cold-1".into(),
                author: Author::You,
                text: "trim me".into(),
                timestamp: "2026-12-15T00:00:00Z".into(),
                expanded_text: None,
                attachments: Vec::new(),
                source: None,
            });
        inner.sessions[child_idx].session.message_count = 1;
        (gemini_id, refused_id, leaf_child_id)
    };

    let watermark = {
        let mut inner = fixture.inner.lock().unwrap();
        inner.collect_persist_delta(0).watermark
    };

    // Mutate 3 target sessions (1 committed Gemini, 1 refused, 1 committed cold-trim child).
    let expected_gemini = GeminiConversationState {
        external_id: "gemini-conv-1".into(),
        model_override_applied: true,
        confirmed_reset: None,
        guidance_owed: false,
    };
    {
        let mut inner = fixture.inner.lock().unwrap();
        {
            let record = inner.session_mut(&gemini_id).unwrap();
            record.external_session_id = Some("gemini-conv-1".into());
            record.session.external_session_id = Some("gemini-conv-1".into());
            record.gemini_conversation = Some(expected_gemini.clone());
            record.mark_gemini_conversation_dirty();
        }
        {
            let record = inner.session_mut(&refused_id).unwrap();
            record.session.preview = "refused-update".into();
            record.prompt_history_mutation_stamp = record.mutation_stamp;
        }
        {
            let record = inner.session_mut(&leaf_child_id).unwrap();
            record.session.preview = "trim-candidate".into();
        }
    }
    let delta = collect_persist_delta_from_shared_state(&fixture.inner, watermark);
    let persisted_ids = vec![gemini_id.clone(), leaf_child_id.clone()];

    // 1. record_persisted_gemini_conversations: exactly 1 keyed lookup, 0 linear lookups/rebuilds.
    crate::session_waits::TEST_SESSION_WAIT_LOOKUP_VISITS.with(|c| c.set(0));
    crate::state::TEST_PERSIST_DELTA_PLAN_STATS
        .with(|cell| cell.set(crate::state::TestPersistDeltaPlanStats::default()));
    record_persisted_gemini_conversations(&fixture.inner, &delta, &persisted_ids);
    let gemini_lookups = crate::session_waits::TEST_SESSION_WAIT_LOOKUP_VISITS.with(|c| c.get());
    let gemini_stats = crate::state::TEST_PERSIST_DELTA_PLAN_STATS.with(|cell| cell.get());
    assert_eq!(gemini_lookups, 1);
    assert_eq!(gemini_stats.linear_session_lookups, 0);
    assert_eq!(gemini_stats.session_index_rebuilds, 0);
    {
        let inner = fixture.inner.lock().unwrap();
        let idx = inner.indexed_session(&gemini_id).unwrap();
        assert!(
            inner.sessions[idx].gemini_conversation_is_durable("gemini-conv-1", &expected_gemini),
            "committed Gemini session must be marked durable"
        );
    }

    // 2. retain_unpersisted_session_changes: exactly 1 keyed lookup, 0 linear lookups/rebuilds.
    crate::session_waits::TEST_SESSION_WAIT_LOOKUP_VISITS.with(|c| c.set(0));
    crate::state::TEST_PERSIST_DELTA_PLAN_STATS
        .with(|cell| cell.set(crate::state::TestPersistDeltaPlanStats::default()));
    retain_unpersisted_session_changes(&fixture.inner, &delta, &persisted_ids);
    let retain_lookups = crate::session_waits::TEST_SESSION_WAIT_LOOKUP_VISITS.with(|c| c.get());
    let retain_stats = crate::state::TEST_PERSIST_DELTA_PLAN_STATS.with(|cell| cell.get());
    assert_eq!(retain_lookups, 1);
    assert_eq!(retain_stats.linear_session_lookups, 0);
    assert_eq!(retain_stats.session_index_rebuilds, 0);
    {
        let inner = fixture.inner.lock().unwrap();
        let idx = inner.indexed_session(&refused_id).unwrap();
        assert!(
            inner.sessions[idx].mutation_stamp > delta.watermark,
            "refused session must remain dirty past the committed watermark"
        );
        assert_eq!(
            inner.sessions[idx].prompt_history_mutation_stamp,
            inner.sessions[idx].mutation_stamp
        );
    }

    // 3. trim_persisted_session_tails_from_shared_state: exactly 1 keyed lookup,
    //    0 linear lookups/rebuilds, and 1 indexed delegation visit.
    crate::session_waits::TEST_SESSION_WAIT_LOOKUP_VISITS.with(|c| c.set(0));
    crate::state::TEST_PERSIST_DELTA_PLAN_STATS
        .with(|cell| cell.set(crate::state::TestPersistDeltaPlanStats::default()));
    trim_persisted_session_tails_from_shared_state(
        &fixture.inner,
        delta.watermark,
        std::slice::from_ref(&leaf_child_id),
    );
    let trim_lookups = crate::session_waits::TEST_SESSION_WAIT_LOOKUP_VISITS.with(|c| c.get());
    let trim_stats = crate::state::TEST_PERSIST_DELTA_PLAN_STATS.with(|cell| cell.get());
    assert_eq!(trim_lookups, 1);
    assert_eq!(trim_stats.linear_session_lookups, 0);
    assert_eq!(trim_stats.session_index_rebuilds, 0);
    assert_eq!(trim_stats.cold_trim_delegation_visits, 1);
    {
        let inner = fixture.inner.lock().unwrap();
        let idx = inner.indexed_session(&leaf_child_id).unwrap();
        assert!(
            inner.sessions[idx].session.messages.is_empty(),
            "finished leaf child must trim resident tail after commit"
        );
        assert_eq!(inner.sessions[idx].session.message_count, 1);
    }
}

#[test]
fn stage2_restart_recovery_preserves_metadata_units_and_warm_indexed_ticks() {
    let mut fixture = FenceFixture::new();
    let db_path = fixture.root.database_path();
    let store_binding =
        normalize_local_user_facing_path(&fs::canonicalize(&db_path).unwrap().to_string_lossy());
    let host_id = read_federation_host_identity(metadata_units_connection(&fixture)).unwrap();
    let obligation_root = fixture.root.path.clone();
    let (
        session_ids,
        delegation_ids,
        expected_federation,
        expected_preferences,
        expected_codex,
        expected_obligations,
    ) = {
        let mut inner = fixture.inner.lock().unwrap();
        inner.federation.local = Some(host_id);
        inner.federation.version = 5;
        inner.federation.store_binding = store_binding;
        inner.preferences.default_codex_model = "gpt-5.4-restart".into();
        inner.codex.notices.push(CodexNotice {
            kind: crate::wire::CodexNoticeKind::RuntimeNotice,
            level: crate::wire::CodexNoticeLevel::Info,
            title: "Restart notice".into(),
            detail: "Before restart".into(),
            timestamp: "2026-12-15T00:00:00Z".into(),
            code: None,
        });
        inner
            .engram_session_obligations
            .entries
            .push(sample_stage2_obligation(&obligation_root, "obl-restart"));
        let mut sids = Vec::new();
        for i in 0..3 {
            let sid = inner
                .create_session(
                    Agent::Codex,
                    Some(format!("Restart {i}")),
                    "C:/example".into(),
                    None,
                    None,
                )
                .session
                .id;
            sids.push(sid);
        }
        // Mutate session 0 AFTER creating sessions 1 and 2 before the first persist tick:
        // first-insert rowid order must preserve live sequence order [0, 1, 2], not [1, 2, 0].
        inner.session_mut(&sids[0]).unwrap().session.preview = "mutated first session".into();

        let del_ids = vec![
            "delegation-restart-1".to_owned(),
            "delegation-restart-2".to_owned(),
        ];
        for (idx, (del_id, child_id)) in [(&del_ids[0], &sids[1]), (&del_ids[1], &sids[2])]
            .into_iter()
            .enumerate()
        {
            inner.delegations.push(
                serde_json::from_value(json!({
                    "id": del_id,
                    "parentSessionId": sids[0],
                    "childSessionId": child_id,
                    "mode": "reviewer",
                    "status": "completed",
                    "title": format!("Restart delegation {idx}"),
                    "prompt": "Review",
                    "cwd": "C:/example",
                    "agent": "Codex",
                    "model": "gpt-6.2-sol",
                    "writePolicy": { "kind": "readOnly" },
                    "createdAt": "2026-12-15T00:00:00Z",
                    "startedAt": "2026-12-15T00:00:01Z",
                    "completedAt": "2026-12-15T00:00:02Z"
                }))
                .unwrap(),
            );
            inner.mark_delegation_mutated(idx);
        }
        // Mutate delegation 0 AFTER delegation 1 before the first persist tick:
        // first-insert rowid order must preserve live sequence order [del-1, del-2].
        inner.delegations[0].title = "Updated first delegation".into();
        inner.mark_delegation_mutated(0);
        (
            sids,
            del_ids,
            (*inner.federation).clone(),
            (*inner.preferences).clone(),
            (*inner.codex).clone(),
            (*inner.engram_session_obligations).clone(),
        )
    };

    // Initial write + omitted revision-only tick.
    let mut watermark = 0;
    let delta1 = {
        let mut inner = fixture.inner.lock().unwrap();
        let delta = inner.collect_persist_delta(watermark);
        watermark = delta.watermark;
        delta
    };
    fixture.write(&delta1).unwrap();

    fixture.inner.lock().unwrap().revision += 1;
    let delta2 = {
        let mut inner = fixture.inner.lock().unwrap();
        inner.collect_persist_delta(watermark)
    };
    assert!(delta2.metadata.metadata_collection_is_omitted("federation"));
    assert!(delta2.metadata.metadata_collection_is_omitted("codex"));
    assert!(
        delta2
            .metadata
            .metadata_collection_is_omitted("preferences")
    );
    assert!(
        delta2
            .metadata
            .metadata_collection_is_omitted("engramSessionObligations")
    );
    fixture.write(&delta2).unwrap();

    let expected_revision = fixture.inner.lock().unwrap().revision;
    // Simulate process restart by dropping the in-memory writer cache and reloading from SQLite.
    fixture.cache.connection = None;
    fixture.cache.metadata_units = None;
    fixture.cache.federation = None;

    let mut timings = BootStateLoadTimings::new(false);
    let (loaded, _conn) = load_state_from_sqlite_with_timings(&db_path, false, &mut timings)
        .expect("restarted load must succeed");
    let mut restarted = loaded.expect("restarted store must contain state");

    assert_eq!(restarted.revision, expected_revision);
    assert_eq!(*restarted.federation, expected_federation);
    assert_eq!(*restarted.preferences, expected_preferences);
    assert_eq!(*restarted.codex, expected_codex);
    assert_eq!(
        serde_json::to_value(&*restarted.engram_session_obligations).unwrap(),
        serde_json::to_value(&expected_obligations).unwrap()
    );
    assert_eq!(
        restarted
            .sessions
            .iter()
            .map(|row| row.session.id.clone())
            .collect::<Vec<_>>(),
        session_ids,
        "restart reload must preserve original session sequence order despite out-of-order mutations"
    );
    assert_eq!(
        restarted
            .delegations
            .iter()
            .map(|row| row.id.clone())
            .collect::<Vec<_>>(),
        delegation_ids,
        "restart reload must preserve original delegation sequence order despite out-of-order mutations"
    );

    // SessionIdIndex must be warm immediately after restart with 0 rebuilds.
    crate::state::TEST_PERSIST_DELTA_PLAN_STATS
        .with(|cell| cell.set(crate::state::TestPersistDeltaPlanStats::default()));
    for sid in &session_ids {
        assert!(
            restarted.indexed_session(sid).is_some(),
            "restarted SessionIdIndex must resolve {sid}"
        );
    }
    assert_eq!(
        crate::state::TEST_PERSIST_DELTA_PLAN_STATS
            .with(|cell| cell.get())
            .session_index_rebuilds,
        0
    );

    // Post-restart warm tick stays O(0) on unchanged revision-only persist ticks.
    let mut fresh_cache = SqlitePersistConnectionCache::new();
    let mut fresh_batch = PersistFenceBatch::default();
    let mut restart_watermark = 0;
    let first_after_restart = restarted.collect_persist_delta(restart_watermark);
    restart_watermark = first_after_restart.watermark;
    persist_delta_with_fences(
        &mut fresh_cache,
        &db_path,
        &first_after_restart,
        &mut fresh_batch,
    )
    .unwrap();

    restarted.revision += 1;
    let observer = Arc::new(PersistObserver::default());
    let scope = observer.begin_at(std::time::Instant::now());
    crate::state::TEST_PERSIST_DELTA_PLAN_STATS
        .with(|cell| cell.set(crate::state::TestPersistDeltaPlanStats::default()));
    crate::persist::TEST_METADATA_SERIALIZED_FIELDS.with(|fields| fields.borrow_mut().clear());
    let warm_after_restart = restarted.collect_persist_delta(restart_watermark);
    persist_delta_with_fences(
        &mut fresh_cache,
        &db_path,
        &warm_after_restart,
        &mut fresh_batch,
    )
    .unwrap();
    scope.finish(true, &PersistTickTimings::default());

    let post_restart_stats = crate::state::TEST_PERSIST_DELTA_PLAN_STATS.with(|cell| cell.get());
    let post_restart_cloned = observer.snapshot_at(std::time::Instant::now()).recent[0]
        .counts
        .metadata_cloned_fields
        .clone();
    let post_restart_serialized =
        crate::persist::TEST_METADATA_SERIALIZED_FIELDS.with(|fields| fields.borrow().clone());
    assert_eq!(post_restart_stats.session_scans, 0);
    assert_eq!(post_restart_stats.delegation_scans, 0);
    assert_eq!(post_restart_stats.hidden_retention_passes, 0);
    assert_eq!(post_restart_stats.session_index_rebuilds, 0);
    for field in [
        "federation",
        "engramSessionObligations",
        "codex",
        "preferences",
    ] {
        assert!(!post_restart_cloned.contains(&field));
        assert!(!post_restart_serialized.contains(&field));
    }
}

fn stage2_c2_seed_registration(
    run_id: &str,
    project_id: &str,
    root: &std::path::Path,
    session_id: &str,
) -> TestRunRegistration {
    TestRunRegistration {
        run_id: run_id.to_owned(),
        native_origin: None,
        causal_binding: None,
        typed_launch_admitted: false,
        pending_plain_writer: Default::default(),
        native_completion: None,
        native_completion_refusal: None,
        source_owner: None,
        project_id: Some(project_id.to_owned()),
        run_directory: root.to_string_lossy().into_owned(),
        locator_identity: None,
        worktree: root.to_string_lossy().into_owned(),
        request_identity: format!("req-{run_id}"),
        initiating_session_id: session_id.to_owned(),
        owning_session_id: session_id.to_owned(),
        creator_pid: None,
        registered_at: "2026-12-16T00:00:00Z".to_owned(),
        started_at: None,
        preset: TestRunPreset::Focused,
        detached: Some(false),
        stage_names: Vec::new(),
        declared: None,
        declared_native: None,
        declared_terminal: None,
        work_binding: None,
        named_root: None,
        authority_store: None,
        validated_unbound: false,
        monitoring_interrupted_at: Some("2026-12-16T00:00:01Z".to_owned()),
        verification_record: None,
        retired_check_disposition: None,
        settlement_notice_undelivered: false,
    }
}

fn stage2_c2_seed_observation(
    fixture: &FenceFixture,
    exec_suffix: &str,
) -> TestRunCommandObservation {
    let state = test_app_state();
    let project_id = state
        .create_project(CreateProjectRequest {
            name: Some(format!("C2-{exec_suffix}")),
            root_path: fixture.root.path().to_string_lossy().into_owned(),
            remote_id: LOCAL_REMOTE_ID.to_owned(),
        })
        .unwrap()
        .project_id;
    let session_id =
        create_test_project_session(&state, Agent::Codex, &project_id, fixture.root.path());
    state.note_engram_command_started(
        &session_id,
        &EngramObservationProvenance::Ambient,
        exec_suffix,
        Some("cargo test"),
        Some(&fixture.root.path().to_string_lossy()),
    );
    let mut obs = state
        .inner
        .lock()
        .unwrap()
        .test_run_observations
        .values()
        .next()
        .unwrap()
        .clone();
    obs.summary.state = TestRunState::Passed;
    obs.summary.ended_at = Some("2026-12-16T00:00:01Z".to_owned());
    obs
}

fn stage2_c2_seed_compacted(
    run_id: &str,
    registration: &TestRunRegistration,
    observation: &TestRunCommandObservation,
) -> TestRunCompacted {
    let mut summary = observation.summary.clone();
    summary.run_id = run_id.to_owned();
    TestRunCompacted {
        compacted: true,
        request_identity: Some(format!("req-{run_id}")),
        summary,
        registration: Some(registration.clone()),
        observations: vec![observation.clone()],
        request_stamp: None,
        results_stamp: None,
        reason: "seed".to_owned(),
        artifact_conflict: false,
        artifact_unavailable: true,
    }
}

fn stage2_c2_seed_history(
    root: &std::path::Path,
    work_id: &str,
    owner_version: u64,
) -> EngramWorkNamingHistory {
    EngramWorkNamingHistory {
        store: EngramAuthorityStoreKey {
            database_path: root.join("authority.db"),
            project_id: "example/project".to_owned(),
        },
        work_id: work_id.to_owned(),
        acknowledged_root_binding: None,
        revision: 1,
        known_generation: 1,
        epoch: 0,
        frontier: None,
        owner_version,
        transition: None,
        unresolved_runs: Vec::new(),
        retired_runs: Vec::new(),
        proofs: Vec::new(),
        recovery_reason: None,
        retirements: Vec::new(),
    }
}

fn stage2_c2_assert_sqlite_and_totals(fixture: &FenceFixture) {
    let expected = project_metadata_units(&PersistedState::metadata_from_inner(
        &fixture.inner.lock().unwrap(),
    ))
    .unwrap();
    let actual = read_metadata_units_unchecked(metadata_units_connection(fixture)).unwrap();
    assert_eq!(
        actual, expected,
        "SQLite metadata units must match full snapshot"
    );
    if let Some(cache) = fixture.cache.metadata_units.as_ref() {
        assert_eq!(
            cache.units,
            summarize_metadata_units(&expected),
            "in-memory compact metadata unit cache must match full snapshot summaries"
        );
        assert_eq!(
            cache.retained_json_bytes(),
            0,
            "in-memory metadata unit cache must retain zero raw JSON bytes after commit"
        );
        assert_eq!(
            cache.field_totals,
            compute_metadata_unit_field_totals(&expected),
            "incremental field totals must match recomputed totals"
        );
    }
}

#[test]
fn stage2_c2_single_entry_updates_clone_and_serialize_only_dirty_entries_for_all_five_collections()
{
    let mut fixture = FenceFixture::new();
    let project_id = "proj-c2";
    let session_id = metadata_units_session(&fixture);
    let obs_u1 = stage2_c2_seed_observation(&fixture, "obs-unrelated-1");
    let obs_u2 = stage2_c2_seed_observation(&fixture, "obs-unrelated-2");
    let obs_target = stage2_c2_seed_observation(&fixture, "obs-target");
    let obs_new = stage2_c2_seed_observation(&fixture, "obs-new");

    let reg_u1 = stage2_c2_seed_registration(
        "reg-unrelated-1",
        project_id,
        fixture.root.path(),
        &session_id,
    );
    let reg_u2 = stage2_c2_seed_registration(
        "reg-unrelated-2",
        project_id,
        fixture.root.path(),
        &session_id,
    );
    let reg_target =
        stage2_c2_seed_registration("reg-target", project_id, fixture.root.path(), &session_id);
    let reg_new =
        stage2_c2_seed_registration("reg-new", project_id, fixture.root.path(), &session_id);

    let cmp_u1 = stage2_c2_seed_compacted("cmp-unrelated-1", &reg_u1, &obs_u1);
    let cmp_u2 = stage2_c2_seed_compacted("cmp-unrelated-2", &reg_u2, &obs_u2);
    let cmp_target = stage2_c2_seed_compacted("cmp-target", &reg_target, &obs_target);
    let cmp_new = stage2_c2_seed_compacted("cmp-new", &reg_new, &obs_new);

    {
        let mut inner = fixture.inner.lock().unwrap();
        for (k, v) in [
            ("reg-unrelated-1", reg_u1.clone()),
            ("reg-unrelated-2", reg_u2.clone()),
            ("reg-target", reg_target.clone()),
        ] {
            inner.test_run_registrations.insert(k.to_owned(), v);
        }
        for obs in [&obs_u1, &obs_u2, &obs_target] {
            inner
                .test_run_observations
                .insert(obs.execution_id.clone(), obs.clone());
        }
        for (k, v) in [
            ("cmp-unrelated-1", cmp_u1.clone()),
            ("cmp-unrelated-2", cmp_u2.clone()),
            ("cmp-target", cmp_target.clone()),
        ] {
            inner.test_run_compacted.insert(k.to_owned(), v);
        }
        for work in ["work-unrelated-1", "work-unrelated-2", "work-target"] {
            inner
                .engram_work_naming_history
                .push(stage2_c2_seed_history(fixture.root.path(), work, 1));
        }
        for scope in [
            "sighting-unrelated-1",
            "sighting-unrelated-2",
            "sighting-target",
        ] {
            inner
                .engram_source_sightings
                .push(EngramSourceSightingOwner(
                    json!({ "scope": scope, "version": 1 }),
                ));
        }
    }

    // Warm the watermark and cursors with the initial full write.
    fixture.write(&fixture.collect()).unwrap();
    stage2_c2_assert_sqlite_and_totals(&fixture);

    let run_patched_step = |fixture: &mut FenceFixture,
                            expected_field: &'static str,
                            expected_cloned: usize,
                            expected_serialized: usize,
                            expected_compared_max: usize,
                            mutate: &mut dyn FnMut(&mut StateInner)| {
        {
            let mut inner = fixture.inner.lock().unwrap();
            mutate(&mut inner);
        }
        crate::persist::TEST_METADATA_UNIT_WRITE_STATS
            .with(|cell| cell.set(crate::persist::TestMetadataUnitWriteStats::default()));
        crate::persist::TEST_METADATA_SERIALIZED_FIELDS.with(|fields| fields.borrow_mut().clear());
        let delta = fixture.collect();
        assert!(
            delta
                .metadata
                .metadata_collection_is_patched(expected_field),
            "{expected_field} must be captured as a per-entry patch"
        );
        fixture.write(&delta).unwrap();
        let stats = crate::persist::TEST_METADATA_UNIT_WRITE_STATS.with(|cell| cell.get());
        let serialized_fields =
            crate::persist::TEST_METADATA_SERIALIZED_FIELDS.with(|fields| fields.borrow().clone());
        assert!(serialized_fields.contains(&expected_field));
        assert_eq!(
            stats.full_collection_clones, 0,
            "{expected_field} must not clone full collection"
        );
        assert_eq!(stats.patch_captures, 1, "{expected_field} patch_captures");
        assert_eq!(stats.patch_writes, 1, "{expected_field} patch_writes");
        assert_eq!(stats.patch_fallbacks, 0, "{expected_field} patch_fallbacks");
        assert_eq!(
            stats.entries_cloned, expected_cloned,
            "{expected_field} entries_cloned"
        );
        assert_eq!(
            stats.entries_serialized, expected_serialized,
            "{expected_field} entries_serialized"
        );
        // 6 always-emitted scalar/session root descriptors (revision, nextSessionNumber,
        // nextMessageNumber, engramSourceRootGeneration, testRunCardsEpoch, sessions)
        // plus at most 2 units for the patched collection (descriptor + 1 dirty entry).
        assert!(
            stats.entries_compared <= expected_compared_max,
            "{expected_field} entries_compared={} exceeded max {expected_compared_max}",
            stats.entries_compared
        );
        assert!(
            stats.observation_entries_scanned <= expected_compared_max,
            "{expected_field} observation_entries_scanned={} exceeded max {expected_compared_max}",
            stats.observation_entries_scanned
        );
        stage2_c2_assert_sqlite_and_totals(fixture);
    };

    // 1. testRunRegistrations: update, insert, remove.
    // Expected max compared/scanned: 6 always-emitted root descriptors + 2 for the patched field.
    run_patched_step(
        &mut fixture,
        "testRunRegistrations",
        1,
        1,
        8,
        &mut |inner| {
            inner
                .test_run_registrations
                .update("reg-target", |row| row.validated_unbound = true);
        },
    );
    run_patched_step(
        &mut fixture,
        "testRunRegistrations",
        1,
        1,
        8,
        &mut |inner| {
            inner
                .test_run_registrations
                .insert("reg-new".to_owned(), reg_new.clone());
        },
    );
    run_patched_step(
        &mut fixture,
        "testRunRegistrations",
        0,
        0,
        8,
        &mut |inner| {
            inner.test_run_registrations.remove("reg-new");
        },
    );

    // 2. testRunObservations: update_unindexed_fields, insert, remove.
    let target_obs_key = obs_target.execution_id.clone();
    let new_obs_key = obs_new.execution_id.clone();
    run_patched_step(&mut fixture, "testRunObservations", 1, 1, 8, &mut |inner| {
        inner
            .test_run_observations
            .update_unindexed_fields(&target_obs_key, |row| {
                row.validated_unbound = !row.validated_unbound;
            });
    });
    run_patched_step(&mut fixture, "testRunObservations", 1, 1, 8, &mut |inner| {
        inner
            .test_run_observations
            .insert(new_obs_key.clone(), obs_new.clone());
    });
    run_patched_step(&mut fixture, "testRunObservations", 0, 0, 8, &mut |inner| {
        inner.test_run_observations.remove(&new_obs_key);
    });

    // 3. testRunCompacted: update, insert, remove.
    run_patched_step(&mut fixture, "testRunCompacted", 1, 1, 8, &mut |inner| {
        inner
            .test_run_compacted
            .update("cmp-target", |row| row.reason = "updated".to_owned());
    });
    run_patched_step(&mut fixture, "testRunCompacted", 1, 1, 8, &mut |inner| {
        inner
            .test_run_compacted
            .insert("cmp-new".to_owned(), cmp_new.clone());
    });
    run_patched_step(&mut fixture, "testRunCompacted", 0, 0, 8, &mut |inner| {
        inner.test_run_compacted.remove("cmp-new");
    });

    // 4. engramWorkNamingHistory: find_mut, IndexMut, push.
    run_patched_step(
        &mut fixture,
        "engramWorkNamingHistory",
        1,
        1,
        8,
        &mut |inner| {
            let history = inner
                .engram_work_naming_history
                .find_mut(|row| row.work_id == "work-target")
                .unwrap();
            history.revision += 1;
        },
    );
    run_patched_step(
        &mut fixture,
        "engramWorkNamingHistory",
        1,
        1,
        8,
        &mut |inner| {
            inner.engram_work_naming_history[2].owner_version = 2;
        },
    );
    let root_path = fixture.root.path().to_path_buf();
    run_patched_step(
        &mut fixture,
        "engramWorkNamingHistory",
        1,
        1,
        8,
        &mut |inner| {
            inner
                .engram_work_naming_history
                .push(stage2_c2_seed_history(&root_path, "work-pushed", 1));
        },
    );

    // 5. engramSourceSightings: IndexMut, push.
    run_patched_step(
        &mut fixture,
        "engramSourceSightings",
        1,
        1,
        8,
        &mut |inner| {
            inner.engram_source_sightings[2] =
                EngramSourceSightingOwner(json!({ "scope": "sighting-target", "version": 2 }));
        },
    );
    run_patched_step(
        &mut fixture,
        "engramSourceSightings",
        1,
        1,
        8,
        &mut |inner| {
            inner
                .engram_source_sightings
                .push(EngramSourceSightingOwner(
                    json!({ "scope": "sighting-pushed", "version": 1 }),
                ));
        },
    );

    // Restart from SQLite and verify exact restoration of all 5 collections.
    let db_path = fixture.root.path().join("termal.sqlite");
    let mut timings = BootStateLoadTimings::new(false);
    let (loaded, _conn) = load_state_from_sqlite_with_timings(&db_path, false, &mut timings)
        .expect("restarted load must succeed");
    let restarted = loaded.expect("restarted state must exist");
    let inner = fixture.inner.lock().unwrap();
    assert_eq!(
        *restarted.test_run_registrations,
        *inner.test_run_registrations
    );
    assert_eq!(
        *restarted.test_run_observations,
        *inner.test_run_observations
    );
    assert_eq!(*restarted.test_run_compacted, *inner.test_run_compacted);
    assert_eq!(
        restarted.engram_work_naming_history,
        inner.engram_work_naming_history
    );
    assert_eq!(
        restarted.engram_source_sightings,
        inner.engram_source_sightings
    );
}

#[test]
fn stage2_c2_concurrent_mutation_failed_write_and_cancel_out_preserve_exact_patches() {
    let mut fixture = FenceFixture::new();
    let project_id = "proj-c2-edge";
    let session_id = metadata_units_session(&fixture);
    let reg_base =
        stage2_c2_seed_registration("reg-base", project_id, fixture.root.path(), &session_id);
    let reg_a = stage2_c2_seed_registration("reg-a", project_id, fixture.root.path(), &session_id);
    let reg_b = stage2_c2_seed_registration("reg-b", project_id, fixture.root.path(), &session_id);
    let reg_c = stage2_c2_seed_registration("reg-c", project_id, fixture.root.path(), &session_id);
    let reg_d = stage2_c2_seed_registration("reg-d", project_id, fixture.root.path(), &session_id);

    fixture
        .inner
        .lock()
        .unwrap()
        .test_run_registrations
        .insert("reg-base".to_owned(), reg_base.clone());
    fixture.write(&fixture.collect()).unwrap();

    // Concurrent mutation after capture A: A writes reg-a, B patches only reg-b.
    fixture
        .inner
        .lock()
        .unwrap()
        .test_run_registrations
        .insert("reg-a".to_owned(), reg_a.clone());
    let expected_after_a = project_metadata_units(&PersistedState::metadata_from_inner(
        &fixture.inner.lock().unwrap(),
    ))
    .unwrap();
    let delta_a = fixture.collect();
    assert!(
        delta_a
            .metadata
            .metadata_collection_is_patched("testRunRegistrations")
    );

    fixture
        .inner
        .lock()
        .unwrap()
        .test_run_registrations
        .insert("reg-b".to_owned(), reg_b.clone());
    fixture.write(&delta_a).unwrap();
    assert_eq!(
        read_metadata_units_unchecked(metadata_units_connection(&fixture)).unwrap(),
        expected_after_a
    );

    crate::persist::TEST_METADATA_UNIT_WRITE_STATS
        .with(|cell| cell.set(crate::persist::TestMetadataUnitWriteStats::default()));
    let delta_b = fixture.collect();
    assert!(
        delta_b
            .metadata
            .metadata_collection_is_patched("testRunRegistrations")
    );
    fixture.write(&delta_b).unwrap();
    let stats_b = crate::persist::TEST_METADATA_UNIT_WRITE_STATS.with(|cell| cell.get());
    assert_eq!(stats_b.full_collection_clones, 0);
    assert_eq!(stats_b.entries_cloned, 1);
    assert_eq!(stats_b.entries_serialized, 1);
    stage2_c2_assert_sqlite_and_totals(&fixture);

    // Failed patched write does not adopt cursor; retry covers both reg-c and reg-d.
    fixture
        .inner
        .lock()
        .unwrap()
        .test_run_registrations
        .insert("reg-c".to_owned(), reg_c.clone());
    metadata_units_connection(&fixture)
        .execute_batch(
            "CREATE TEMP TRIGGER refuse_reg_patch BEFORE INSERT ON state_metadata_units
             WHEN new.field_name='testRunRegistrations' BEGIN SELECT RAISE(ABORT,'refuse'); END;",
        )
        .unwrap();
    assert!(fixture.write(&fixture.collect()).is_err());
    assert!(fixture.cache.connection.is_none());

    fixture
        .inner
        .lock()
        .unwrap()
        .test_run_registrations
        .insert("reg-d".to_owned(), reg_d.clone());
    crate::persist::TEST_METADATA_UNIT_WRITE_STATS
        .with(|cell| cell.set(crate::persist::TestMetadataUnitWriteStats::default()));
    let retry_delta = fixture.collect();
    assert!(
        retry_delta
            .metadata
            .metadata_collection_is_patched("testRunRegistrations")
    );
    fixture.write(&retry_delta).unwrap();
    let retry_stats = crate::persist::TEST_METADATA_UNIT_WRITE_STATS.with(|cell| cell.get());
    assert_eq!(retry_stats.full_collection_clones, 0);
    assert_eq!(retry_stats.entries_cloned, 2);
    assert_eq!(retry_stats.entries_serialized, 2);
    stage2_c2_assert_sqlite_and_totals(&fixture);

    // Insert then remove same key before one tick: 0 clones, 0 serializations, no drift.
    {
        let mut inner = fixture.inner.lock().unwrap();
        let ephemeral = stage2_c2_seed_registration(
            "reg-ephemeral",
            project_id,
            fixture.root.path(),
            &session_id,
        );
        inner
            .test_run_registrations
            .insert("reg-ephemeral".to_owned(), ephemeral);
        inner.test_run_registrations.remove("reg-ephemeral");
    }
    crate::persist::TEST_METADATA_UNIT_WRITE_STATS
        .with(|cell| cell.set(crate::persist::TestMetadataUnitWriteStats::default()));
    let cancel_delta = fixture.collect();
    assert!(
        cancel_delta
            .metadata
            .metadata_collection_is_patched("testRunRegistrations")
    );
    fixture.write(&cancel_delta).unwrap();
    let cancel_stats = crate::persist::TEST_METADATA_UNIT_WRITE_STATS.with(|cell| cell.get());
    assert_eq!(cancel_stats.full_collection_clones, 0);
    assert_eq!(cancel_stats.entries_cloned, 0);
    assert_eq!(cancel_stats.entries_serialized, 0);
    stage2_c2_assert_sqlite_and_totals(&fixture);

    // Remove then reinsert same key with updated value before one tick.
    {
        let mut inner = fixture.inner.lock().unwrap();
        inner.test_run_registrations.remove("reg-a");
        let mut replaced = reg_a.clone();
        replaced.validated_unbound = true;
        inner
            .test_run_registrations
            .insert("reg-a".to_owned(), replaced);
    }
    crate::persist::TEST_METADATA_UNIT_WRITE_STATS
        .with(|cell| cell.set(crate::persist::TestMetadataUnitWriteStats::default()));
    let reinsert_delta = fixture.collect();
    assert!(
        reinsert_delta
            .metadata
            .metadata_collection_is_patched("testRunRegistrations")
    );
    fixture.write(&reinsert_delta).unwrap();
    let reinsert_stats = crate::persist::TEST_METADATA_UNIT_WRITE_STATS.with(|cell| cell.get());
    assert_eq!(reinsert_stats.full_collection_clones, 0);
    assert_eq!(reinsert_stats.entries_cloned, 1);
    assert_eq!(reinsert_stats.entries_serialized, 1);
    stage2_c2_assert_sqlite_and_totals(&fixture);
}

#[test]
fn stage2_c2_edited_patched_delta_refuses_in_place_mutation_and_allows_whole_replacement() {
    let mut fixture = FenceFixture::new();
    let obs1 = stage2_c2_seed_observation(&fixture, "edit-obs-1");
    let obs2 = stage2_c2_seed_observation(&fixture, "edit-obs-2");
    {
        let mut inner = fixture.inner.lock().unwrap();
        inner
            .test_run_observations
            .insert(obs1.execution_id.clone(), obs1.clone());
        inner
            .test_run_observations
            .insert(obs2.execution_id.clone(), obs2.clone());
        inner
            .engram_work_naming_history
            .push(stage2_c2_seed_history(
                fixture.root.path(),
                "edit-work-1",
                1,
            ));
        inner
            .engram_work_naming_history
            .push(stage2_c2_seed_history(
                fixture.root.path(),
                "edit-work-2",
                1,
            ));
    }
    fixture.write(&fixture.collect()).unwrap();
    let before_units = read_metadata_units_unchecked(metadata_units_connection(&fixture)).unwrap();

    // Mutate only entry B in each collection, then capture a patched delta.
    {
        let mut inner = fixture.inner.lock().unwrap();
        inner
            .test_run_observations
            .update_unindexed_fields(&obs2.execution_id, |row| {
                row.validated_unbound = !row.validated_unbound;
            });
        inner.engram_work_naming_history[1].revision = 2;
    }
    let mut edited_map = fixture.collect();
    let mut edited_vec = fixture.collect();
    assert!(
        edited_map
            .metadata
            .metadata_collection_is_patched("testRunObservations")
    );
    assert!(
        edited_vec
            .metadata
            .metadata_collection_is_patched("engramWorkNamingHistory")
    );
    // Plain project_metadata_units refuses patched captures rather than silently
    // dropping active patch metadata.
    assert!(project_metadata_units(&edited_map.metadata).is_err());

    // 1. In-place mutation of the sparse map patch (editing B in place) must be
    // refused atomically before any SQLite write so untouched row A is preserved.
    edited_map
        .metadata
        .test_run_observations
        .get_mut(&obs2.execution_id)
        .unwrap()
        .validated_unbound = false;
    assert!(
        edited_map
            .metadata
            .metadata_collection_patch_mutated_in_place("testRunObservations")
    );
    let map_err = fixture.write(&edited_map).unwrap_err();
    assert!(
        map_err
            .downcast_ref::<PersistMetadataSnapshotStale>()
            .is_some(),
        "in-place edited map patch must fail closed with PersistMetadataSnapshotStale, got: {map_err:#}"
    );
    let db_path = fixture.root.path().join("termal.sqlite");
    assert_eq!(
        read_metadata_units_unchecked(fixture.cache.connection_for(&db_path).unwrap()).unwrap(),
        before_units,
        "failed in-place edited map patch must leave SQLite rows untouched"
    );

    // 2. In-place mutation of the sparse vec patch (editing B in place, even
    // across clone().metadata_only()) must also fail closed so ordinal 0 (A)
    // and ordinal 1 (B) remain intact.
    edited_vec.metadata.engram_work_naming_history[0].revision = 99;
    edited_vec.metadata = edited_vec.metadata.clone().metadata_only();
    assert!(
        edited_vec
            .metadata
            .metadata_collection_patch_mutated_in_place("engramWorkNamingHistory")
    );
    let vec_err = fixture.write(&edited_vec).unwrap_err();
    assert!(
        vec_err
            .downcast_ref::<PersistMetadataSnapshotStale>()
            .is_some(),
        "in-place edited vec patch must fail closed with PersistMetadataSnapshotStale, got: {vec_err:#}"
    );
    assert_eq!(
        read_metadata_units_unchecked(fixture.cache.connection_for(&db_path).unwrap()).unwrap(),
        before_units,
        "failed in-place edited vec patch must preserve untouched row A and ordinal 1 for B"
    );

    // Refusal cleared both watermarks/cursors so the next capture reconciles cleanly.
    let recovered = fixture.collect();
    assert!(
        !recovered
            .metadata
            .metadata_collection_is_patched("testRunObservations")
    );
    assert!(
        !recovered
            .metadata
            .metadata_collection_is_patched("engramWorkNamingHistory")
    );
    fixture.write(&recovered).unwrap();
    stage2_c2_assert_sqlite_and_totals(&fixture);

    // 3. Explicit whole-container replacement (new PersistTracked container)
    // is still allowed as an intentional complete replacement and invalidates
    // the source cursor for the next reconciliation tick.
    {
        let mut inner = fixture.inner.lock().unwrap();
        inner
            .test_run_observations
            .update_unindexed_fields(&obs2.execution_id, |row| {
                row.validated_unbound = !row.validated_unbound;
            });
        inner.engram_work_naming_history[1].revision = 3;
    }
    let mut replaced = fixture.collect();
    assert!(
        replaced
            .metadata
            .metadata_collection_is_patched("testRunObservations")
    );
    assert!(
        replaced
            .metadata
            .metadata_collection_is_patched("engramWorkNamingHistory")
    );
    replaced.metadata.test_run_observations = Default::default();
    replaced.metadata.engram_work_naming_history = Default::default();
    assert!(
        !replaced
            .metadata
            .metadata_collection_is_patched("testRunObservations")
    );
    assert!(
        !replaced
            .metadata
            .metadata_collection_patch_mutated_in_place("testRunObservations")
    );
    assert!(
        !replaced
            .metadata
            .metadata_collection_is_patched("engramWorkNamingHistory")
    );
    assert!(
        !replaced
            .metadata
            .metadata_collection_patch_mutated_in_place("engramWorkNamingHistory")
    );

    fixture.write(&replaced).unwrap();
    let stored = metadata_units_metadata(metadata_units_connection(&fixture));
    assert!(stored.test_run_observations.is_empty());
    assert!(stored.engram_work_naming_history.is_empty());

    // Next capture sees invalidated watermark/cursor and reconciles full StateInner.
    let reconcile = fixture.collect();
    assert!(
        !reconcile
            .metadata
            .metadata_collection_is_patched("testRunObservations")
    );
    assert!(
        !reconcile
            .metadata
            .metadata_collection_is_patched("engramWorkNamingHistory")
    );
    fixture.write(&reconcile).unwrap();
    stage2_c2_assert_sqlite_and_totals(&fixture);

    // Subsequent single-entry mutation resumes O(1) patching.
    fixture.inner.lock().unwrap().engram_work_naming_history[1].revision = 4;
    crate::persist::TEST_METADATA_UNIT_WRITE_STATS
        .with(|cell| cell.set(crate::persist::TestMetadataUnitWriteStats::default()));
    let next = fixture.collect();
    assert!(
        next.metadata
            .metadata_collection_is_patched("engramWorkNamingHistory")
    );
    fixture.write(&next).unwrap();
    let stats = crate::persist::TEST_METADATA_UNIT_WRITE_STATS.with(|cell| cell.get());
    assert_eq!(stats.full_collection_clones, 0);
    assert_eq!(stats.entries_cloned, 1);
    assert_eq!(stats.entries_serialized, 1);
    stage2_c2_assert_sqlite_and_totals(&fixture);
}

#[test]
fn stage2_c2_structural_vec_mutation_and_drifted_sqlite_store_fail_closed_and_recover() {
    let mut fixture = FenceFixture::new();
    let project_id = "proj-c2-fail-closed";
    let session_id = metadata_units_session(&fixture);
    let reg1 =
        stage2_c2_seed_registration("reg-fc-1", project_id, fixture.root.path(), &session_id);
    let reg2 =
        stage2_c2_seed_registration("reg-fc-2", project_id, fixture.root.path(), &session_id);
    {
        let mut inner = fixture.inner.lock().unwrap();
        inner
            .test_run_registrations
            .insert("reg-fc-1".to_owned(), reg1.clone());
        inner
            .test_run_registrations
            .insert("reg-fc-2".to_owned(), reg2.clone());
        inner
            .engram_work_naming_history
            .push(stage2_c2_seed_history(fixture.root.path(), "fc-work-1", 1));
        inner
            .engram_work_naming_history
            .push(stage2_c2_seed_history(fixture.root.path(), "fc-work-2", 1));
    }
    fixture.write(&fixture.collect()).unwrap();

    // Structural insert at index 0 shifts ordinals -> must fall back to full capture.
    fixture
        .inner
        .lock()
        .unwrap()
        .engram_work_naming_history
        .insert(
            0,
            stage2_c2_seed_history(fixture.root.path(), "fc-work-0", 1),
        );
    crate::persist::TEST_METADATA_UNIT_WRITE_STATS
        .with(|cell| cell.set(crate::persist::TestMetadataUnitWriteStats::default()));
    let fallback_delta = fixture.collect();
    assert!(
        !fallback_delta
            .metadata
            .metadata_collection_is_patched("engramWorkNamingHistory")
    );
    fixture.write(&fallback_delta).unwrap();
    let fallback_stats = crate::persist::TEST_METADATA_UNIT_WRITE_STATS.with(|cell| cell.get());
    assert_eq!(fallback_stats.patch_fallbacks, 1);
    assert_eq!(fallback_stats.full_collection_clones, 1);
    stage2_c2_assert_sqlite_and_totals(&fixture);

    // Next single-entry find_mut returns to O(1) patch.
    fixture
        .inner
        .lock()
        .unwrap()
        .engram_work_naming_history
        .find_mut(|row| row.work_id == "fc-work-2")
        .unwrap()
        .revision = 9;
    crate::persist::TEST_METADATA_UNIT_WRITE_STATS
        .with(|cell| cell.set(crate::persist::TestMetadataUnitWriteStats::default()));
    let patched_after = fixture.collect();
    assert!(
        patched_after
            .metadata
            .metadata_collection_is_patched("engramWorkNamingHistory")
    );
    fixture.write(&patched_after).unwrap();
    let patched_stats = crate::persist::TEST_METADATA_UNIT_WRITE_STATS.with(|cell| cell.get());
    assert_eq!(patched_stats.full_collection_clones, 0);
    assert_eq!(patched_stats.entries_cloned, 1);
    assert_eq!(patched_stats.entries_serialized, 1);
    stage2_c2_assert_sqlite_and_totals(&fixture);

    // External SQLite drift at the same metadata_units_generation must fail closed
    // with PersistMetadataSnapshotStale and clear the cursor so retry reconciles.
    metadata_units_connection(&fixture)
        .execute(
            "DELETE FROM state_metadata_units WHERE field_name='testRunRegistrations' AND item_key='/reg-fc-1'",
            [],
        )
        .unwrap();
    metadata_units_connection(&fixture)
        .execute(
            "UPDATE state_metadata_units SET value_json='1' WHERE field_name='testRunRegistrations' AND item_key=''",
            [],
        )
        .unwrap();
    fixture.cache.metadata_units = None;

    fixture
        .inner
        .lock()
        .unwrap()
        .test_run_registrations
        .update("reg-fc-2", |row| row.validated_unbound = true);
    let drifted_delta = fixture.collect();
    assert!(
        drifted_delta
            .metadata
            .metadata_collection_is_patched("testRunRegistrations")
    );
    let err = fixture.write(&drifted_delta).unwrap_err();
    assert!(
        err.downcast_ref::<PersistMetadataSnapshotStale>().is_some(),
        "drifted map patch must fail closed with PersistMetadataSnapshotStale, got: {err:#}"
    );
    let recovered_delta = fixture.collect();
    assert!(
        !recovered_delta
            .metadata
            .metadata_collection_is_patched("testRunRegistrations")
    );
    fixture.write(&recovered_delta).unwrap();
    stage2_c2_assert_sqlite_and_totals(&fixture);
}

#[test]
fn stage2_c2_fences_acknowledge_patched_deltas_and_detect_superseded_authority() {
    let mut fixture = FenceFixture::new();
    let project_id = "proj-c2-fence";
    let session_id = metadata_units_session(&fixture);
    let mut reg_target = stage2_c2_seed_registration(
        "reg-fence-target",
        project_id,
        fixture.root.path(),
        &session_id,
    );
    let reg_other = stage2_c2_seed_registration(
        "reg-fence-other",
        project_id,
        fixture.root.path(),
        &session_id,
    );
    let mut obs_target = stage2_c2_seed_observation(&fixture, "obs-fence-target");
    let obs_other = stage2_c2_seed_observation(&fixture, "obs-fence-other");
    let mut cmp_target = stage2_c2_seed_compacted("cmp-fence-target", &reg_target, &obs_target);
    let cmp_other = stage2_c2_seed_compacted("cmp-fence-other", &reg_other, &obs_other);

    {
        let mut inner = fixture.inner.lock().unwrap();
        inner
            .test_run_registrations
            .insert("reg-fence-other".to_owned(), reg_other);
        inner
            .test_run_registrations
            .insert("reg-fence-target".to_owned(), reg_target.clone());
        inner
            .test_run_observations
            .insert(obs_other.execution_id.clone(), obs_other);
        inner
            .test_run_observations
            .insert(obs_target.execution_id.clone(), obs_target.clone());
        inner
            .test_run_compacted
            .insert("cmp-fence-other".to_owned(), cmp_other);
        inner
            .test_run_compacted
            .insert("cmp-fence-target".to_owned(), cmp_target.clone());
        inner
            .engram_work_naming_history
            .push(stage2_c2_seed_history(fixture.root.path(), "work-w1", 1));
        inner
            .engram_work_naming_history
            .push(stage2_c2_seed_history(fixture.root.path(), "work-w2", 1));
    }
    fixture.write(&fixture.collect()).unwrap();

    // Capture W1's authority image at owner_version = 1 before superseding it.
    let store = EngramAuthorityStoreKey {
        database_path: fixture.root.path().join("authority.db"),
        project_id: "example/project".to_owned(),
    };
    let w1_old_image =
        EngramAuthorityImage::capture(&fixture.inner.lock().unwrap(), &store, "work-w1")
            .expect("capture W1 authority image");

    // Supersede W1 to owner_version = 2 and commit it first.
    fixture
        .inner
        .lock()
        .unwrap()
        .engram_work_naming_history
        .find_mut(|row| row.work_id == "work-w1")
        .unwrap()
        .owner_version = 2;
    fixture.write(&fixture.collect()).unwrap();

    // Now enqueue fences for W1 (old image) + patched single-entry updates for
    // reg_target, obs_target, cmp_target, and unrelated work-w2.
    {
        let mut inner = fixture.inner.lock().unwrap();
        inner
            .test_run_registrations
            .update("reg-fence-target", |row| row.validated_unbound = true);
        reg_target.validated_unbound = true;
        inner
            .test_run_observations
            .update_unindexed_fields(&obs_target.execution_id, |row| {
                row.validated_unbound = !row.validated_unbound;
            });
        obs_target.validated_unbound = !obs_target.validated_unbound;
        inner
            .test_run_compacted
            .update("cmp-fence-target", |row| row.reason = "fenced".to_owned());
        cmp_target.reason = "fenced".to_owned();
        inner
            .engram_work_naming_history
            .find_mut(|row| row.work_id == "work-w2")
            .unwrap()
            .revision = 2;
    }

    let w1_waiter = fixture.enqueue(PersistFenceTarget::EngramWorkAuthority(Box::new(
        w1_old_image,
    )));
    let reg_waiter = fixture.enqueue(PersistFenceTarget::TestRunRegistration(reg_target));
    let obs_waiter = fixture.enqueue(PersistFenceTarget::TestRunObservation(Box::new(obs_target)));
    let cmp_waiter = fixture.enqueue(PersistFenceTarget::TestRunCompaction(Box::new(cmp_target)));
    for _ in 0..4 {
        fixture.receive(false);
    }

    crate::persist::TEST_METADATA_UNIT_WRITE_STATS
        .with(|cell| cell.set(crate::persist::TestMetadataUnitWriteStats::default()));
    let delta = fixture.collect();
    assert!(
        delta
            .metadata
            .metadata_collection_is_patched("testRunRegistrations")
    );
    assert!(
        delta
            .metadata
            .metadata_collection_is_patched("testRunObservations")
    );
    assert!(
        delta
            .metadata
            .metadata_collection_is_patched("testRunCompacted")
    );
    assert!(
        delta
            .metadata
            .metadata_collection_is_patched("engramWorkNamingHistory")
    );
    // Verify the three test-run fences match directly via is_in_delta on the patched delta.
    assert!(fixture.batch.pending[1].target.is_in_delta(&delta));
    assert!(fixture.batch.pending[2].target.is_in_delta(&delta));
    assert!(fixture.batch.pending[3].target.is_in_delta(&delta));
    // W1 is absent from the patched delta (which only carries W2).
    assert!(!fixture.batch.pending[0].target.is_in_delta(&delta));

    fixture.write(&delta).unwrap();
    let stats = crate::persist::TEST_METADATA_UNIT_WRITE_STATS.with(|cell| cell.get());
    assert_eq!(stats.full_collection_clones, 0);
    assert_eq!(stats.entries_cloned, 4);
    assert_eq!(stats.entries_serialized, 4);

    assert_eq!(
        poll(&w1_waiter),
        Some(Err(PersistFenceError::Superseded)),
        "superseded W1 authority fence must still detect supersession via keyed readback when only W2 is patched"
    );
    assert_eq!(poll(&reg_waiter), Some(Ok(())));
    assert_eq!(poll(&obs_waiter), Some(Ok(())));
    assert_eq!(poll(&cmp_waiter), Some(Ok(())));
    stage2_c2_assert_sqlite_and_totals(&fixture);
}
