//! Normalized metadata storage contracts on disposable SQLite stores.
//! The legacy DDL is frozen independently of current production constants.
//! No live store, provider runtime, sleep or elapsed-time assertion is used.

use super::*;

#[path = "persist_metadata_units_repair.rs"]
mod repair;

#[path = "persist_metadata_capture.rs"]
mod capture;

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
        root_values,
        "eager root values retain the federation guard snapshot and checkpoint custody"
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
        TEST_METADATA_UNIT_QUERY_STATS.with(|cell| cell.set(TestMetadataUnitQueryStats::default()));
        TEST_METADATA_UNIT_WRITE_STATS.with(|cell| cell.set(TestMetadataUnitWriteStats::default()));
        let changes_before = metadata_units_connection(&fixture).total_changes();
        fixture.write(&delta).unwrap();
        let changes_delta = metadata_units_connection(&fixture).total_changes() - changes_before;
        let query_stats = TEST_METADATA_UNIT_QUERY_STATS.with(|cell| cell.get());
        let write_stats = TEST_METADATA_UNIT_WRITE_STATS.with(|cell| cell.get());
        scope.finish(true, &PersistTickTimings::default());
        let tick = observer.snapshot_at(std::time::Instant::now()).recent[0].clone();

        // Durable store and cached metadata remain identical to the full snapshot.
        let full = project_metadata_units(&PersistedState::metadata_from_inner(
            &fixture.inner.lock().unwrap(),
        ))
        .unwrap();
        let stored = read_metadata_units_unchecked(metadata_units_connection(&fixture)).unwrap();
        assert_eq!(stored, full);
        assert_eq!(fixture.cache.metadata_units.as_ref().unwrap().units, full);
        assert_eq!(
            fixture.cache.metadata_units.as_ref().unwrap().field_totals,
            compute_metadata_unit_field_totals(&full)
        );
        verify_federation_write(metadata_units_connection(&fixture), &delta.metadata).unwrap();

        // Changing an unrelated preference (theme) still hits the federation cache.
        {
            let mut inner = fixture.inner.lock().unwrap();
            inner.preferences.default_codex_model = "gpt-5.4-test".into();
        }
        let pref_delta = fixture.collect();
        TEST_METADATA_UNIT_QUERY_STATS.with(|cell| cell.set(TestMetadataUnitQueryStats::default()));
        TEST_METADATA_UNIT_WRITE_STATS.with(|cell| cell.set(TestMetadataUnitWriteStats::default()));
        fixture.write(&pref_delta).unwrap();
        let pref_query_stats = TEST_METADATA_UNIT_QUERY_STATS.with(|cell| cell.get());
        let pref_write_stats = TEST_METADATA_UNIT_WRITE_STATS.with(|cell| cell.get());
        assert_eq!(pref_query_stats.rows_decoded, 0);
        assert_eq!(pref_write_stats.federation_cache_hits, 1);
        assert_eq!(pref_write_stats.federation_full_checks, 0);
        verify_federation_write(metadata_units_connection(&fixture), &pref_delta.metadata).unwrap();

        (query_stats, write_stats, changes_delta, tick)
    };

    let (small_query, small_write, small_changes, _) = run_fixture(1);
    let (large_query, large_write, large_changes, large_tick) = run_fixture(2);

    for (label, query, write, changes) in [
        ("one-member", small_query, small_write, small_changes),
        ("two-member", large_query, large_write, large_changes),
    ] {
        assert_eq!(query.rows_decoded, 0, "{label}: no metadata-unit reads");
        assert_eq!(query.fullscan_steps, 0, "{label}: no fullscan steps");
        assert_eq!(query.vm_steps, 0, "{label}: no metadata-unit VM steps");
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

#[test]
fn write_federation_host_generation_fast_path_via_cache_units_and_guards() {
    // 1. Warm cache.units alone (without cache.federation) fast-paths unchanged ticks:
    // zero federation image reads, zero metadata unit row decodes, and no meta DML.
    let mut fixture = FenceFixture::new();
    let host_id = read_federation_host_identity(metadata_units_connection(&fixture)).unwrap();
    {
        let mut inner = fixture.inner.lock().unwrap();
        inner.federation.local = Some(host_id);
        inner.federation.version = 2;
        inner.federation.store_binding = "C:/example/termal.sqlite".into();
    }
    fixture.write(&fixture.collect()).unwrap();

    fixture.cache.federation = None;
    fixture.inner.lock().unwrap().revision += 1;
    let unchanged_delta = fixture.collect();
    let changes_before = metadata_units_connection(&fixture).total_changes();
    TEST_FEDERATION_IMAGE_READS.with(|count| count.set(0));
    TEST_METADATA_UNIT_QUERY_STATS.with(|cell| cell.set(TestMetadataUnitQueryStats::default()));
    TEST_METADATA_UNIT_WRITE_STATS.with(|cell| cell.set(TestMetadataUnitWriteStats::default()));
    fixture.write(&unchanged_delta).unwrap();
    let stats = TEST_METADATA_UNIT_WRITE_STATS.with(|cell| cell.get());
    let query_stats = TEST_METADATA_UNIT_QUERY_STATS.with(|cell| cell.get());
    let image_reads = TEST_FEDERATION_IMAGE_READS.with(|count| count.get());
    let changes_after = metadata_units_connection(&fixture).total_changes();
    assert_eq!(stats.federation_cache_hits, 1);
    assert_eq!(stats.federation_full_checks, 0);
    assert_eq!(image_reads, 0);
    assert_eq!(query_stats.rows_decoded, 0);
    assert_eq!(
        changes_after - changes_before,
        2,
        "warm unchanged tick should only update revision and metadata_unit_generation"
    );

    // 2. Stale cache.generation misses the cache.units fast path and runs the full check.
    fixture.cache.federation = None;
    fixture.cache.metadata_units.as_mut().unwrap().generation -= 1;
    fixture.inner.lock().unwrap().revision += 1;
    let stale_gen_delta = fixture.collect();
    TEST_FEDERATION_IMAGE_READS.with(|count| count.set(0));
    TEST_METADATA_UNIT_WRITE_STATS.with(|cell| cell.set(TestMetadataUnitWriteStats::default()));
    fixture.write(&stale_gen_delta).unwrap();
    let stale_gen_stats = TEST_METADATA_UNIT_WRITE_STATS.with(|cell| cell.get());
    assert_eq!(stale_gen_stats.federation_cache_hits, 0);
    assert_eq!(stale_gen_stats.federation_full_checks, 1);
    assert_eq!(TEST_FEDERATION_IMAGE_READS.with(|count| count.get()), 1);

    // 3. Same-version preferences.federation mutation misses cache and is refused.
    let mut same_version_pref = fixture.collect();
    same_version_pref.metadata.preferences.federation.enabled = true;
    TEST_FEDERATION_IMAGE_READS.with(|count| count.set(0));
    TEST_METADATA_UNIT_WRITE_STATS.with(|cell| cell.set(TestMetadataUnitWriteStats::default()));
    let pref_err = fixture.write(&same_version_pref).unwrap_err();
    assert!(
        format!("{pref_err:#}").contains("stale federation content"),
        "unexpected error: {pref_err:#}"
    );
    let pref_err_stats = TEST_METADATA_UNIT_WRITE_STATS.with(|cell| cell.get());
    assert_eq!(pref_err_stats.federation_cache_hits, 0);
    assert_eq!(pref_err_stats.federation_full_checks, 1);
    assert_eq!(TEST_FEDERATION_IMAGE_READS.with(|count| count.get()), 1);

    // 4. Version-bumped preferences.federation write misses cache, persists cleanly,
    // and passes both PersistFenceTarget::Federation and FederationBindingsFence durability checks.
    fixture.write(&fixture.collect()).unwrap();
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

    // 5. Standalone hosts (federation.local == None) hit cache on both unchanged
    // ticks and unrelated preference edits.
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
        .default_codex_model = "gpt-5.4".into();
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
fn full_write_and_quarantine_skip_post_commit_verify_federation_write_and_preserve_unverified_and_fences()
 {
    let fixture = FenceFixture::new();
    let path = fixture.root.database_path();
    let host_id = read_federation_host_identity(metadata_units_connection(&fixture)).unwrap();

    // 1. Cold full write at version 0 skips post-commit verify_federation_write (0 image reads).
    {
        let mut inner = fixture.inner.lock().unwrap();
        inner.federation.local = Some(host_id.clone());
        inner.federation.version = 0;
        inner.federation.store_binding = "C:/moved/other-store.sqlite".into();
        TEST_FEDERATION_IMAGE_READS.with(|count| count.set(0));
        persist_locked_state_to_sqlite(&path, &inner).unwrap();
    }
    assert_eq!(TEST_FEDERATION_IMAGE_READS.with(|count| count.get()), 0);

    // 2. Full write at version 2 -> 3 performs only the pre-commit check (1 image read),
    // never a second synchronous post-commit readback.
    {
        let mut inner = fixture.inner.lock().unwrap();
        inner.federation.version = 2;
        TEST_FEDERATION_IMAGE_READS.with(|count| count.set(0));
        persist_locked_state_to_sqlite(&path, &inner).unwrap();
    }
    assert_eq!(TEST_FEDERATION_IMAGE_READS.with(|count| count.get()), 0);

    let v3_snapshot = {
        let mut inner = fixture.inner.lock().unwrap();
        inner.federation.version = 3;
        TEST_FEDERATION_IMAGE_READS.with(|count| count.set(0));
        persist_locked_state_to_sqlite(&path, &inner).unwrap();
        PersistedState::from_inner(&inner)
    };
    assert_eq!(TEST_FEDERATION_IMAGE_READS.with(|count| count.get()), 1);

    let fresh_conn = rusqlite::Connection::open(&path).unwrap();
    TEST_FEDERATION_IMAGE_READS.with(|count| count.set(0));
    assert!(
        PersistFenceTarget::Federation(federation_persist_image(&v3_snapshot))
            .is_already_durable(&fresh_conn)
            .unwrap()
    );
    assert_eq!(TEST_FEDERATION_IMAGE_READS.with(|count| count.get()), 1);

    // 3. Post-commit integrity failure still returns PersistCommitUnverified while
    // keeping the committed federation image durable for fence recovery.
    let (v4_snapshot, unverified_err) = {
        let mut inner = fixture.inner.lock().unwrap();
        inner.federation.version = 4;
        METADATA_COMMIT_INTEGRITY_FAULT.with(|fault| fault.set(true));
        let err = persist_locked_state_to_sqlite(&path, &inner).unwrap_err();
        (PersistedState::from_inner(&inner), err)
    };
    assert!(
        unverified_err.is::<PersistCommitUnverified>(),
        "expected PersistCommitUnverified, got: {unverified_err:#}"
    );
    assert!(
        PersistFenceTarget::Federation(federation_persist_image(&v4_snapshot))
            .is_already_durable(&fresh_conn)
            .unwrap()
    );

    // 4. Boot quarantine skips synchronous post-commit verify_federation_write:
    // exactly 2 reads (1 boot marker check + 1 pre-commit write_federation_host_generation),
    // while leaving the quarantined image durable on disk.
    TEST_FEDERATION_IMAGE_READS.with(|count| count.set(0));
    let loaded = load_state(&path).unwrap().unwrap();
    assert_eq!(
        loaded.federation.admission_quarantine,
        Some(FederationQuarantineReason::StoreBindingChanged)
    );
    assert_eq!(loaded.federation.version, 5);
    assert_eq!(TEST_FEDERATION_IMAGE_READS.with(|count| count.get()), 2);
    assert!(
        PersistFenceTarget::Federation(federation_persist_image(&PersistedState::from_inner(
            &loaded
        )))
        .is_already_durable(&fresh_conn)
        .unwrap()
    );
}
