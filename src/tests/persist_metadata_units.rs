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
        vec!["testRunCardsEpoch"],
        "unchanged federation, codex, preferences, and engramSessionObligations stay omitted on locked capture"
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
        verify_federation_write(
            metadata_units_connection(&fixture),
            &PersistedState::metadata_from_inner(&fixture.inner.lock().unwrap()),
        )
        .unwrap();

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
    let run_population = |history_count: usize| {
        let mut fixture = FenceFixture::new();
        let host_id = read_federation_host_identity(metadata_units_connection(&fixture)).unwrap();
        let obligation_root = fixture.root.path.clone();
        let (
            target_session_id,
            target_delegation_id,
            leaf_child_session_id,
            leaf_child_delegation_id,
        ) = {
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
            let mut first_session = String::new();
            let mut first_delegation = String::new();
            let mut leaf_child_session = String::new();
            let mut leaf_child_delegation = String::new();
            for i in 0..history_count {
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
                    first_session = sid.clone();
                }
                let del_id = format!("delegation-hist-{i:04}");
                if i == 0 {
                    first_delegation = del_id.clone();
                } else if i == 1 {
                    leaf_child_session = sid.clone();
                    leaf_child_delegation = del_id.clone();
                }
                inner.delegations.push(
                    serde_json::from_value(json!({
                        "id": del_id,
                        "parentSessionId": first_session,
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
                first_session,
                first_delegation,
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
        assert_eq!(rev_query.rows_decoded, 0);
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
        assert_eq!(sess_delta.changed_sessions.len(), 1);
        for field in tracked_four {
            assert!(!sess_cloned.contains(&field));
            assert!(!sess_serialized.contains(&field));
        }

        // Tick 3b: appending 1 new ordinary session and removing 1 session
        // must stay indexed with 0 full session_index_cache rebuilds.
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
        assert_eq!(
            cold_recheck_stats.cold_trim_delegation_visits, 1,
            "cold-transcript recheck must visit only the target child's delegation"
        );

        // Tick 4: mutate 1 single delegation -> scans 0 sessions, 1 delegation,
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
            crate::persist::TEST_METADATA_SERIALIZED_FIELDS
                .with(|fields| fields.borrow_mut().clear());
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
            let serialized = crate::persist::TEST_METADATA_SERIALIZED_FIELDS
                .with(|fields| fields.borrow().clone());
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
        (rev_plan_stats, sess_plan_stats, del_plan_stats)
    };

    let (small_rev, small_sess, small_del) = run_population(4);
    let (large_rev, large_sess, large_del) = run_population(64);
    assert_eq!(small_rev, large_rev);
    assert_eq!(small_sess, large_sess);
    assert_eq!(small_del, large_del);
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

    // Install source_root_bind_owner directly (without stamping the child),
    // mirroring the ordinary source-root naming path.
    let child_idx = inner.indexed_session(&child_id).unwrap();
    inner.sessions[child_idx].engram.source_root_bind_owner = Some(Uuid::new_v4());
    inner.hidden_retention_dirty = true;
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
