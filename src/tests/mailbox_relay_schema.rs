// Exact historical upgrades and relay reader exclusions on disposable SQLite.
// Does not enable a peer or claim that protocol tests exercise delivery.
use super::*;

fn historical(connection: &rusqlite::Connection, version: &str) {
    connection
        .execute_batch(COORDINATION_SCHEMA_V1_SQL)
        .unwrap();
    if version != "1" {
        connection
            .execute_batch(MAILBOX_READ_PAGES_SCHEMA_SQL)
            .unwrap();
    }
    if matches!(
        version,
        "3" | "4" | "5" | "5-mailbox-relay-1" | "6-executor-outcomes-1"
    ) {
        connection
            .execute_batch(FEDERATION_MAILBOX_DELIVERY_SCHEMA_SQL)
            .unwrap();
    }
    if matches!(
        version,
        "4" | "5" | "5-mailbox-relay-1" | "6-executor-outcomes-1"
    ) {
        connection
            .execute_batch(FEDERATION_EXECUTOR_SCHEMA_SQL)
            .unwrap();
    }
    if matches!(version, "5" | "5-mailbox-relay-1" | "6-executor-outcomes-1") {
        connection
            .execute_batch(MAILBOX_CONTINUATION_DECLARATIONS_SCHEMA_SQL)
            .unwrap();
    }
    if matches!(version, "5-mailbox-relay-1" | "6-executor-outcomes-1") {
        initialize_mailbox_relay_schema(connection).unwrap();
    }
    if version == "6-executor-outcomes-1" {
        connection
            .execute_batch(FEDERATION_EXECUTOR_OUTCOMES_SCHEMA_SQL)
            .unwrap();
    }
    connection
        .execute(
            "INSERT INTO meta VALUES('coordination_schema_version',?1)",
            [version],
        )
        .unwrap();
    validate_coordination_schema_version(connection, version).unwrap();
}

fn version(connection: &rusqlite::Connection) -> String {
    connection
        .query_row(
            "SELECT value FROM meta WHERE key='coordination_schema_version'",
            [],
            |r| r.get(0),
        )
        .unwrap()
}

#[test]
fn mailbox_relay_schema_historical_one_through_five_preserve_history_and_acknowledgements() {
    for predecessor in ["1", "2", "3", "4", "5"] {
        let connection = rusqlite::Connection::open_in_memory().unwrap();
        historical(&connection, predecessor);
        connection.execute_batch("
            INSERT INTO mailboxes VALUES('mailbox-old','old-pair','then',3);
            INSERT INTO mailbox_participants VALUES('mailbox-old','session-old','Old',1,'then',NULL);
            INSERT INTO mailbox_messages VALUES('old-message','mailbox-old',2,'session-peer','Peer',
              'session-old','Old','then','routine',NULL,NULL,'original unread body','original-key',1,
              'durableButNotWoken',NULL);
            INSERT INTO coordination_board_scopes VALUES('old-scope',1);
            INSERT INTO coordination_board_entries VALUES('old-scope','key',1,1,'42','session-old','Old','then',NULL);
        ").unwrap();
        if predecessor != "1" {
            connection.execute_batch("INSERT INTO mailbox_read_pages VALUES('old-receipt','mailbox-old','session-old',0,1);").unwrap();
        }
        ensure_sqlite_coordination_schema(&connection).unwrap();
        assert_eq!(version(&connection), COORDINATION_SQLITE_SCHEMA_VERSION);
        let identity = mailbox_relay_store_id(&connection).unwrap();
        assert!(mailbox_relay_uuid(&identity));
        assert_eq!(
            connection
                .query_row(
                    "SELECT body || ':' || idempotency_key FROM mailbox_messages",
                    [],
                    |r| r.get::<_, String>(0)
                )
                .unwrap(),
            "original unread body:original-key"
        );
        assert_eq!(
            connection
                .query_row(
                    "SELECT processed_through FROM mailbox_participants",
                    [],
                    |r| r.get::<_, u64>(0)
                )
                .unwrap(),
            1
        );
        assert_eq!(
            connection
                .query_row(
                    "SELECT value_json FROM coordination_board_entries",
                    [],
                    |r| r.get::<_, String>(0)
                )
                .unwrap(),
            "42"
        );
        assert_eq!(
            connection
                .query_row(
                    "SELECT count(*) FROM mailbox_read_pages WHERE receipt='old-receipt'",
                    [],
                    |r| r.get::<_, u64>(0)
                )
                .unwrap(),
            u64::from(predecessor != "1")
        );
        assert_eq!(
            connection
                .query_row("SELECT count(*) FROM mailbox_relay_associations", [], |r| r
                    .get::<_, u64>(0))
                .unwrap(),
            0
        );
        let schema = coordination_schema_objects(&connection).unwrap();
        let changes = connection.total_changes();
        assert!(
            validate_coordination_schema_version(&connection, "5").is_err(),
            "old exact reader must reject before DML"
        );
        assert_eq!(connection.total_changes(), changes);
        assert_eq!(coordination_schema_objects(&connection).unwrap(), schema);
        connection.execute_batch("PRAGMA query_only=ON").unwrap();
        ensure_sqlite_coordination_schema(&connection).unwrap();
        assert_eq!(mailbox_relay_store_id(&connection).unwrap(), identity);
    }
}

#[test]
fn mailbox_relay_schema_fresh_reopen_preserves_one_store_incarnation() {
    let root = TestTempRoot::create("mailbox-relay-store-incarnation");
    let path = root.path().join("coordination.sqlite");
    let first = bootstrap_coordination_database(&path).unwrap();
    let identity = mailbox_relay_store_id(&first).unwrap();
    drop(first);
    let reopened = bootstrap_coordination_database(&path).unwrap();
    assert_eq!(mailbox_relay_store_id(&reopened).unwrap(), identity);
    assert_eq!(version(&reopened), COORDINATION_SQLITE_SCHEMA_VERSION);
}

#[test]
fn mailbox_relay_schema_failed_upgrade_rolls_back_floor_and_all_new_tables() {
    let connection = rusqlite::Connection::open_in_memory().unwrap();
    historical(&connection, "5");
    let before = coordination_schema_objects(&connection).unwrap();
    TEST_COORDINATION_UPGRADE_BEFORE_COMMIT.with(|slot| {
        *slot.borrow_mut() = Some(Box::new(|transaction| {
            assert_eq!(version(transaction), COORDINATION_SQLITE_SCHEMA_VERSION);
            mailbox_relay_store_id(transaction)?;
            bail!("injected relay pre-commit failure")
        }));
    });
    assert!(
        ensure_sqlite_coordination_schema(&connection)
            .unwrap_err()
            .to_string()
            .contains("pre-commit")
    );
    assert_eq!(version(&connection), "5");
    assert_eq!(coordination_schema_objects(&connection).unwrap(), before);
    validate_coordination_schema_version(&connection, "5").unwrap();
    ensure_sqlite_coordination_schema(&connection).unwrap();
    validate_current_coordination_schema(&connection).unwrap();
}

#[test]
fn mailbox_relay_schema_concurrent_opener_observes_the_same_committed_identity() {
    let root = TestTempRoot::create("mailbox-relay-upgrade-race");
    let path = root.path().join("coordination.sqlite");
    let first = rusqlite::Connection::open(&path).unwrap();
    historical(&first, "5");
    let other_path = path.clone();
    let observed = Arc::new(Mutex::new(None));
    let witness = observed.clone();
    TEST_COORDINATION_BEFORE_UPGRADE.with(|slot| {
        *slot.borrow_mut() = Some(Box::new(move || {
            let other = rusqlite::Connection::open(&other_path).unwrap();
            ensure_sqlite_coordination_schema(&other).unwrap();
            *witness.lock().unwrap() = Some(mailbox_relay_store_id(&other).unwrap());
        }));
    });
    ensure_sqlite_coordination_schema(&first).unwrap();
    assert_eq!(
        observed.lock().unwrap().as_ref(),
        Some(&mailbox_relay_store_id(&first).unwrap())
    );
    assert_eq!(version(&first), COORDINATION_SQLITE_SCHEMA_VERSION);
}

#[test]
fn mailbox_relay_schema_partial_unknown_or_malformed_target_is_not_repaired() {
    for mutation in [
        "DROP TABLE mailbox_relay_associations",
        "UPDATE meta SET value='5-mailbox-relay-2' WHERE key='coordination_schema_version'",
        "UPDATE mailbox_relay_store SET store_id='invalid'",
        "DELETE FROM mailbox_relay_store",
        "INSERT INTO mailbox_relay_associations(pair_key,record_version,mailbox_id,conversation_json,names_json) VALUES('pair',1,'mailbox-old','{}','[]')",
    ] {
        let connection = rusqlite::Connection::open_in_memory().unwrap();
        ensure_sqlite_coordination_schema(&connection).unwrap();
        connection.execute_batch(mutation).unwrap();
        let schema = coordination_schema_objects(&connection).unwrap();
        let marker = version(&connection);
        let changes = connection.total_changes();
        assert!(
            ensure_sqlite_coordination_schema(&connection).is_err(),
            "{mutation}"
        );
        assert_eq!(connection.total_changes(), changes, "{mutation}");
        assert_eq!(version(&connection), marker);
        assert_eq!(coordination_schema_objects(&connection).unwrap(), schema);
    }
}

// Coordination step 6 adds central's executor outcome table. The relay floor
// upgrades in place: its store identity and records are kept, never minted
// again, and a newer unknown floor is refused rather than adopted.
#[test]
fn executor_outcome_floor_upgrades_the_relay_floor_and_refuses_unknown_futures() {
    let connection = rusqlite::Connection::open_in_memory().unwrap();
    connection
        .execute_batch(COORDINATION_SCHEMA_V1_SQL)
        .unwrap();
    connection
        .execute_batch(MAILBOX_READ_PAGES_SCHEMA_SQL)
        .unwrap();
    connection
        .execute_batch(FEDERATION_MAILBOX_DELIVERY_SCHEMA_SQL)
        .unwrap();
    connection
        .execute_batch(FEDERATION_EXECUTOR_SCHEMA_SQL)
        .unwrap();
    connection
        .execute_batch(MAILBOX_CONTINUATION_DECLARATIONS_SCHEMA_SQL)
        .unwrap();
    initialize_mailbox_relay_schema(&connection).unwrap();
    connection
        .execute(
            "INSERT INTO meta VALUES('coordination_schema_version','5-mailbox-relay-1')",
            [],
        )
        .unwrap();
    validate_coordination_schema_version(&connection, "5-mailbox-relay-1").unwrap();
    let identity = mailbox_relay_store_id(&connection).unwrap();
    ensure_sqlite_coordination_schema(&connection).unwrap();
    assert_eq!(version(&connection), COORDINATION_SQLITE_SCHEMA_VERSION);
    assert_eq!(
        mailbox_relay_store_id(&connection).unwrap(),
        identity,
        "the relay store identity is kept"
    );
    assert_eq!(connection.query_row(
        "SELECT COUNT(*) FROM sqlite_schema WHERE type='table' AND name='federation_executor_outcomes'",
        [], |row| row.get::<_, u64>(0)).unwrap(), 1);
    ensure_sqlite_coordination_schema(&connection).unwrap();
    assert_eq!(
        version(&connection),
        COORDINATION_SQLITE_SCHEMA_VERSION,
        "reopening the current floor is a no-op"
    );

    for future in ["7", "6", "6-executor-outcomes-2", "7-direct-prompt-1"] {
        assert!(
            expected_coordination_schema_objects_for_version(future).is_err(),
            "{future}"
        );
    }
    connection
        .execute(
            "UPDATE meta SET value='7-direct-prompt-1' WHERE key='coordination_schema_version'",
            [],
        )
        .unwrap();
    let refused = ensure_sqlite_coordination_schema(&connection).unwrap_err();
    assert!(
        format!("{refused:#}").contains("unsupported coordination database schema"),
        "{refused:#}"
    );
}

#[test]
fn delegation_review_custody_index_upgrades_step_six_and_bounds_orphan_lookup() {
    let columns = |connection: &rusqlite::Connection, table: &str| {
        connection
            .prepare(&format!("PRAGMA table_info({table})"))
            .unwrap()
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, i64>(3)?,
                ))
            })
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap()
    };
    let root = TestTempRoot::create("review-custody-index-upgrade");
    let path = root.path().join("coordination.sqlite");
    let mut connection = rusqlite::Connection::open(&path).unwrap();
    historical(&connection, "6-executor-outcomes-1");
    let before = coordination_schema_objects(&connection).unwrap();
    let original_columns = ["mailbox_messages", "mailbox_relay_intents"]
        .into_iter()
        .map(|table| (table, columns(&connection, table)))
        .collect::<BTreeMap<_, _>>();
    let identity = mailbox_relay_store_id(&connection).unwrap();
    let body = "x".repeat(128 * 1024);
    let rows = 512;
    let transaction = connection.transaction().unwrap();
    transaction
        .execute(
            "INSERT INTO mailboxes VALUES('fixture-mailbox','fixture-pair','then',513)",
            [],
        )
        .unwrap();
    for index in 0..rows {
        transaction.execute(
            "INSERT INTO mailbox_messages VALUES(?1,'fixture-mailbox',?2,'fixture-child','Child',
             'fixture-parent','Parent','then','routine',?3,NULL,?4,?5,1,'durableButNotWoken',NULL)",
            rusqlite::params![format!("message-{index}"), index + 1,
                if index < 8 { REVIEW_ATTEMPT_TOPIC } else { "unrelated-topic" }, body,
                if index < 8 { review_attempt_key("fixture-delegation", index + 1) } else { format!("unrelated-{index}") }],
        ).unwrap();
    }
    transaction.commit().unwrap();
    drop(connection);
    let size = fs::metadata(&path).unwrap().len();
    let original_schema = before.clone();
    let original_store = identity.clone();
    let original_path = path.clone();
    TEST_COORDINATION_BEFORE_UPGRADE.with(|slot| {
        *slot.borrow_mut() = Some(Box::new(move || {
            let original = rusqlite::Connection::open(&original_path).unwrap();
            assert_eq!(version(&original), "6-executor-outcomes-1");
            assert_eq!(
                coordination_schema_objects(&original).unwrap(),
                original_schema,
                "historical definitions remain byte-identical until the floor upgrade starts"
            );
            assert_eq!(mailbox_relay_store_id(&original).unwrap(), original_store);
        }));
    });
    // Measure a disposable 64 MiB message fixture, never the live store. This
    // includes existing schema admission and its one-time index construction.
    let started = std::time::Instant::now();
    let reopened = bootstrap_coordination_database(&path).unwrap();
    assert!(
        TEST_COORDINATION_BEFORE_UPGRADE.with(|slot| slot.borrow().is_none()),
        "the pre-floor boundary witness must be reached"
    );
    eprintln!(
        "REVIEW_CUSTODY_INDEX_COST rows={rows} body_bytes={} store_bytes={size} boot_upgrade_us={}",
        body.len(),
        started.elapsed().as_micros()
    );
    assert_eq!(mailbox_relay_store_id(&reopened).unwrap(), identity);
    assert_eq!(version(&reopened), COORDINATION_SQLITE_SCHEMA_VERSION);
    let after = coordination_schema_objects(&reopened).unwrap();
    let added = after
        .iter()
        .filter(|object| !before.contains(object))
        .collect::<Vec<_>>();
    assert_eq!(
        added
            .iter()
            .map(|object| object.name.as_str())
            .collect::<BTreeSet<_>>(),
        BTreeSet::from([
            "mailbox_messages",
            "mailbox_relay_intents",
            "mailbox_messages_topic_key_sender",
            "mailbox_messages_causal_pending",
            "mailbox_relay_intents_causal_pending",
            "mailbox_relay_intents_pending",
            "mailbox_relay_notifications_unhanded",
            "mailbox_relay_notifications_unacknowledged",
            "mailbox_relay_notifications_typed_unhanded",
            "federation_mailbox_intents_pending",
            "federation_mailbox_wakes_pending",
            "mailbox_relay_wakes",
            "remote_prompt_intents",
            "remote_prompt_receives",
            "remote_prompt_intents_identity_immutable",
            "remote_prompt_receives_identity_immutable"
        ])
    );
    assert!(
        before
            .iter()
            .filter(|object| !matches!(
                object.name.as_str(),
                "mailbox_messages" | "mailbox_relay_intents" | "mailbox_relay_wakes"
            ))
            .all(|object| after.contains(object)),
        "all unaffected step six objects stay frozen"
    );
    for (table, old) in original_columns {
        let current = columns(&reopened, table);
        assert_eq!(
            current.len(),
            old.len() + 5,
            "exactly five nullable custody/scheduling columns are added to {table}"
        );
        assert_eq!(
            &current[..old.len()],
            old.as_slice(),
            "original {table} columns stay unchanged"
        );
        assert_eq!(
            &current[old.len()..],
            &[
                (
                    String::from("test_request_json"),
                    String::from("TEXT"),
                    0_i64
                ),
                (
                    String::from("test_request_scope_json"),
                    String::from("TEXT"),
                    0_i64
                ),
                (
                    String::from("test_request_settlement_json"),
                    String::from("TEXT"),
                    0_i64
                ),
                (
                    String::from("test_request_pending_json"),
                    String::from("TEXT"),
                    0_i64
                ),
                (
                    String::from("test_request_pending_order"),
                    String::from("INTEGER"),
                    0_i64
                ),
            ]
        );
    }
    assert_eq!(
        reopened
            .query_row(
                "SELECT COUNT(*), SUM(length(body)) FROM mailbox_messages",
                [],
                |row| Ok((row.get::<_, u64>(0)?, row.get::<_, u64>(1)?))
            )
            .unwrap(),
        (512, 512 * body.len() as u64)
    );
    let mut statement = reopened
        .prepare(&format!(
            "EXPLAIN QUERY PLAN {REVIEW_CUSTODY_KEYS_WITHOUT_CHILD_SQL}"
        ))
        .unwrap();
    let plan = statement
        .query_map(
            rusqlite::params![
                Option::<String>::None,
                review_slot_prefix("fixture-delegation"),
                format!("{REVIEW_ATTEMPT_KEY_PREFIX}-fixture-delegation."),
                REVIEW_ATTEMPT_TOPIC
            ],
            |row| row.get::<_, String>(3),
        )
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    assert!(
        plan.iter().any(|step| step.contains(
            "SEARCH mailbox_messages USING COVERING INDEX mailbox_messages_topic_key_sender"
        ) && step.contains("idempotency_key>")),
        "{plan:?}"
    );
    assert!(
        !plan
            .iter()
            .any(|step| step.contains("SCAN ") || step.contains("TEMP B-TREE")),
        "{plan:?}"
    );
    drop(statement);
    assert_eq!(
        review_slot_rows_on(&reopened, None, "fixture-delegation")
            .unwrap()
            .len(),
        8
    );
    assert!(
        validate_coordination_schema_version(&reopened, "6-executor-outcomes-1").is_err(),
        "old reader rejects the new floor"
    );
    drop(reopened);
    let reopened = bootstrap_coordination_database(&path).unwrap();
    assert_eq!(coordination_schema_objects(&reopened).unwrap(), after);
    assert_eq!(mailbox_relay_store_id(&reopened).unwrap(), identity);
}

#[test]
fn delegation_review_custody_index_upgrade_is_atomic_and_rejects_wrong_definitions() {
    let connection = rusqlite::Connection::open_in_memory().unwrap();
    historical(&connection, "6-executor-outcomes-1");
    let before = coordination_schema_objects(&connection).unwrap();
    TEST_COORDINATION_UPGRADE_BEFORE_COMMIT.with(|slot| {
        *slot.borrow_mut() = Some(Box::new(|_| {
            bail!("injected custody index pre-commit failure")
        }));
    });
    assert!(
        ensure_sqlite_coordination_schema(&connection)
            .unwrap_err()
            .to_string()
            .contains("pre-commit")
    );
    assert_eq!(coordination_schema_objects(&connection).unwrap(), before);
    assert_eq!(version(&connection), "6-executor-outcomes-1");
    connection
        .execute_batch("CREATE INDEX mailbox_messages_topic_key_sender ON mailbox_messages(topic)")
        .unwrap();
    let changes = connection.total_changes();
    let wrong = coordination_schema_objects(&connection).unwrap();
    assert!(ensure_sqlite_coordination_schema(&connection).is_err());
    assert_eq!(connection.total_changes(), changes);
    assert_eq!(coordination_schema_objects(&connection).unwrap(), wrong);
    assert_eq!(version(&connection), "6-executor-outcomes-1");
}

#[test]
fn delegation_review_custody_index_concurrent_upgrade_revalidates_committed_floor() {
    let root = TestTempRoot::create("review-custody-index-concurrent-upgrade");
    let path = root.path().join("coordination.sqlite");
    let first = rusqlite::Connection::open(&path).unwrap();
    historical(&first, "6-executor-outcomes-1");
    let identity = mailbox_relay_store_id(&first).unwrap();
    let other_path = path.clone();
    TEST_COORDINATION_BEFORE_UPGRADE.with(|slot| {
        *slot.borrow_mut() = Some(Box::new(move || {
            let other = rusqlite::Connection::open(&other_path).unwrap();
            ensure_sqlite_coordination_schema(&other).unwrap();
        }));
    });
    ensure_sqlite_coordination_schema(&first).unwrap();
    assert_eq!(version(&first), COORDINATION_SQLITE_SCHEMA_VERSION);
    assert_eq!(mailbox_relay_store_id(&first).unwrap(), identity);
    validate_current_coordination_schema(&first).unwrap();
}

#[test]
fn mailbox_relay_intents_pending_index_upgrades_home_wake_format_floor_and_pins_plans() {
    let connection = rusqlite::Connection::open_in_memory().unwrap();
    ensure_sqlite_coordination_schema(&connection).unwrap();
    let identity = mailbox_relay_store_id(&connection).unwrap();
    // Reconstruct the exact predecessor floor (`home-wake-format-1`).
    connection
        .execute_batch(
            "DROP INDEX mailbox_relay_intents_pending;
             DROP INDEX mailbox_relay_notifications_unhanded;
             DROP INDEX mailbox_relay_notifications_unacknowledged;
             DROP INDEX mailbox_relay_notifications_typed_unhanded;
             DROP INDEX federation_mailbox_intents_pending;
             DROP INDEX federation_mailbox_wakes_pending;",
        )
        .unwrap();
    connection
        .execute(
            "UPDATE meta SET value=?1 WHERE key='coordination_schema_version'",
            [COORDINATION_RELAY_INTENTS_PENDING_INDEX_PREDECESSOR],
        )
        .unwrap();
    validate_coordination_schema_version(
        &connection,
        COORDINATION_RELAY_INTENTS_PENDING_INDEX_PREDECESSOR,
    )
    .unwrap();
    let before = coordination_schema_objects(&connection).unwrap();

    // Pre-commit failure rolls back atomically.
    TEST_COORDINATION_UPGRADE_BEFORE_COMMIT.with(|slot| {
        *slot.borrow_mut() = Some(Box::new(|_| {
            bail!("injected pending-index pre-commit failure")
        }));
    });
    assert!(
        ensure_sqlite_coordination_schema(&connection)
            .unwrap_err()
            .to_string()
            .contains("pre-commit")
    );
    assert_eq!(
        version(&connection),
        COORDINATION_RELAY_INTENTS_PENDING_INDEX_PREDECESSOR
    );
    assert_eq!(coordination_schema_objects(&connection).unwrap(), before);

    // Upgrade adds the pending-scan partial indexes and preserves store identity.
    ensure_sqlite_coordination_schema(&connection).unwrap();
    assert_eq!(version(&connection), COORDINATION_SQLITE_SCHEMA_VERSION);
    assert_eq!(mailbox_relay_store_id(&connection).unwrap(), identity);
    let after = coordination_schema_objects(&connection).unwrap();
    let added = after
        .iter()
        .filter(|object| !before.contains(object))
        .map(|object| object.name.as_str())
        .collect::<BTreeSet<_>>();
    assert_eq!(
        added,
        BTreeSet::from([
            "mailbox_relay_intents_pending",
            "mailbox_relay_notifications_unhanded",
            "mailbox_relay_notifications_unacknowledged",
            "mailbox_relay_notifications_typed_unhanded",
            "federation_mailbox_intents_pending",
            "federation_mailbox_wakes_pending",
        ])
    );
    assert!(
        validate_coordination_schema_version(
            &connection,
            COORDINATION_RELAY_INTENTS_PENDING_INDEX_PREDECESSOR
        )
        .is_err(),
        "predecessor reader must refuse the upgraded schema"
    );

    // Both relay hot-path queries must use `mailbox_relay_intents_pending` rather than
    // full-scanning `mailbox_relay_intents`.
    let explain = |sql: &str| {
        let mut statement = connection
            .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
            .unwrap();
        statement
            .query_map([], |row| row.get::<_, String>(3))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap()
    };
    let capacity_plan = explain(MAILBOX_RELAY_PENDING_INTENT_CAPACITY_REACHED_SQL);
    assert!(
        capacity_plan
            .iter()
            .any(|step| step.contains("COVERING INDEX mailbox_relay_intents_pending")),
        "capacity check must use covering partial index: {capacity_plan:?}"
    );
    assert!(
        !capacity_plan
            .iter()
            .any(|step| step.contains("SCAN mailbox_relay_intents")
                && !step.contains("mailbox_relay_intents_pending")),
        "capacity check must not full-scan mailbox_relay_intents: {capacity_plan:?}"
    );

    let conversations_plan = explain(MAILBOX_RELAY_CONVERSATIONS_SQL);
    assert!(
        conversations_plan
            .iter()
            .any(|step| step.contains("INDEX mailbox_relay_intents_pending")),
        "conversation lookup must use partial index on mailbox_relay_intents: {conversations_plan:?}"
    );
    assert!(
        !conversations_plan
            .iter()
            .any(|step| step.contains("SCAN mailbox_relay_intents")
                && !step.contains("mailbox_relay_intents_pending")),
        "conversation lookup must not full-scan mailbox_relay_intents: {conversations_plan:?}"
    );

    // Dropping or altering the partial index must fail closed without repairing.
    connection
        .execute_batch(
            "DROP INDEX mailbox_relay_intents_pending;
             CREATE INDEX mailbox_relay_intents_pending ON mailbox_relay_intents(sender_key);",
        )
        .unwrap();
    let altered = coordination_schema_objects(&connection).unwrap();
    assert!(ensure_sqlite_coordination_schema(&connection).is_err());
    assert_eq!(coordination_schema_objects(&connection).unwrap(), altered);
}

#[test]
fn coordination_pending_scan_indexes_upgrade_and_bound_empty_and_tail_scans() {
    let connection = rusqlite::Connection::open_in_memory().unwrap();
    ensure_sqlite_coordination_schema(&connection).unwrap();
    let identity = mailbox_relay_store_id(&connection).unwrap();

    // Reconstruct the exact predecessor floor (`relay-intents-pending-index-1`).
    connection
        .execute_batch(
            "DROP INDEX mailbox_relay_notifications_unhanded;
             DROP INDEX mailbox_relay_notifications_unacknowledged;
             DROP INDEX mailbox_relay_notifications_typed_unhanded;
             DROP INDEX federation_mailbox_intents_pending;
             DROP INDEX federation_mailbox_wakes_pending;",
        )
        .unwrap();
    connection
        .execute(
            "UPDATE meta SET value=?1 WHERE key='coordination_schema_version'",
            [COORDINATION_PENDING_SCAN_INDEXES_PREDECESSOR],
        )
        .unwrap();
    validate_coordination_schema_version(
        &connection,
        COORDINATION_PENDING_SCAN_INDEXES_PREDECESSOR,
    )
    .unwrap();
    let before = coordination_schema_objects(&connection).unwrap();

    // Pre-commit failure rolls back atomically.
    TEST_COORDINATION_UPGRADE_BEFORE_COMMIT.with(|slot| {
        *slot.borrow_mut() = Some(Box::new(|_| {
            bail!("injected pending-scan-indexes pre-commit failure")
        }));
    });
    assert!(
        ensure_sqlite_coordination_schema(&connection)
            .unwrap_err()
            .to_string()
            .contains("pre-commit")
    );
    assert_eq!(
        version(&connection),
        COORDINATION_PENDING_SCAN_INDEXES_PREDECESSOR
    );
    assert_eq!(coordination_schema_objects(&connection).unwrap(), before);

    // Upgrade adds only the pending-scan partial indexes and preserves store identity.
    ensure_sqlite_coordination_schema(&connection).unwrap();
    assert_eq!(version(&connection), COORDINATION_SQLITE_SCHEMA_VERSION);
    assert_eq!(mailbox_relay_store_id(&connection).unwrap(), identity);
    let after = coordination_schema_objects(&connection).unwrap();
    let added = after
        .iter()
        .filter(|object| !before.contains(object))
        .map(|object| object.name.as_str())
        .collect::<BTreeSet<_>>();
    assert_eq!(
        added,
        BTreeSet::from([
            "mailbox_relay_notifications_unhanded",
            "mailbox_relay_notifications_unacknowledged",
            "mailbox_relay_notifications_typed_unhanded",
            "federation_mailbox_intents_pending",
            "federation_mailbox_wakes_pending",
        ])
    );
    assert!(
        validate_coordination_schema_version(
            &connection,
            COORDINATION_PENDING_SCAN_INDEXES_PREDECESSOR
        )
        .is_err(),
        "predecessor reader must refuse the upgraded schema"
    );

    let measure_empty_scans = |conn: &rusqlite::Connection| -> [(i32, i32); 4] {
        let mut s1 = conn.prepare(MAILBOX_RELAY_UNHANDED_PAGE_SQL).unwrap();
        assert!(
            s1.query_map([0_i64], |r| Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?
            )))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap()
            .is_empty()
        );
        let m1 = (
            s1.get_status(rusqlite::StatementStatus::FullscanStep),
            s1.get_status(rusqlite::StatementStatus::VmStep),
        );

        let mut s2 = conn.prepare(MAILBOX_RELAY_BOOT_PAGE_SQL).unwrap();
        assert!(
            s2.query_map([0_i64, i64::MAX], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
            })
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap()
            .is_empty()
        );
        let m2 = (
            s2.get_status(rusqlite::StatementStatus::FullscanStep),
            s2.get_status(rusqlite::StatementStatus::VmStep),
        );

        let mut s3 = conn.prepare(FEDERATION_SENDER_RECOVERY_SQL).unwrap();
        assert!(
            s3.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
                .unwrap()
                .collect::<rusqlite::Result<Vec<_>>>()
                .unwrap()
                .is_empty()
        );
        let m3 = (
            s3.get_status(rusqlite::StatementStatus::FullscanStep),
            s3.get_status(rusqlite::StatementStatus::VmStep),
        );

        let mut s4 = conn.prepare(FEDERATION_SENDER_CAPACITY_SQL).unwrap();
        let cap: (i64, i64) = s4.query_row([], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!(cap, (0, 0));
        let m4 = (
            s4.get_status(rusqlite::StatementStatus::FullscanStep),
            s4.get_status(rusqlite::StatementStatus::VmStep),
        );
        [m1, m2, m3, m4]
    };

    let empty_stats = measure_empty_scans(&connection);
    for (idx, (fullscan, _)) in empty_stats.iter().enumerate() {
        assert_eq!(*fullscan, 0, "empty query {idx} performed a fullscan");
    }

    // Seed settled historical rows in both tables; empty pending scans must
    // execute the exact same O(1) VM steps with zero fullscan steps.
    for i in 1_i64..=60 {
        connection
            .execute(
                "INSERT INTO mailbox_relay_notifications(
                    mailbox_id, target_key, through_sequence, record_version,
                    wake_json, peer_json, acknowledged, handed_off, queued
                 ) VALUES(?1, ?2, ?3, 1, '{}', '{}', 1, 1, 1)",
                rusqlite::params![format!("mb-{i}"), "target", i],
            )
            .unwrap();
        let terminal_state = match i % 3 {
            0 => "homeCommitted",
            1 => "refused",
            _ => "abandoned",
        };
        connection
            .execute(
                "INSERT INTO federation_mailbox_intents(
                    sender_session_id, idempotency_key, sender_host_id,
                    owner_session_id, owner_creation_id, target_session_id,
                    canonical_digest, envelope_json, state, payload, payload_bytes
                 ) VALUES(?1, ?2, 'host-1', ?3, 'cr-1', 'target', 'dig', '{}', ?4, NULL, 128)",
                rusqlite::params![
                    format!("sender-{i}"),
                    format!("key-{i:03}"),
                    format!("owner-{i:03}"),
                    terminal_state,
                ],
            )
            .unwrap();
    }

    let settled_stats = measure_empty_scans(&connection);
    assert_eq!(
        settled_stats, empty_stats,
        "settled history must not increase VM or fullscan steps on empty pending queues"
    );

    // Insert 10 pending rows in each table (including `acknowledged=1, handed_off=0`
    // rows that must remain visible to the unhanded scan) and verify ordering,
    // LIMIT 8 pagination, and exact COUNT/SUM behavior.
    for i in 1_i64..=10 {
        let wake_json = if i % 2 == 0 {
            r#"{"typedTestRequestWake":true}"#
        } else {
            r#"{"typedTestRequestWake":false}"#
        };
        let ack = if i <= 3 { 0_i64 } else { 1_i64 };
        connection
            .execute(
                "INSERT INTO mailbox_relay_notifications(
                    mailbox_id, target_key, through_sequence, record_version,
                    wake_json, peer_json, acknowledged, handed_off, queued
                 ) VALUES(?1, 'target', ?2, 1, ?3, '{}', ?4, 0, 0)",
                rusqlite::params![format!("mb-pending-{i:02}"), i, wake_json, ack],
            )
            .unwrap();
        let state = if i % 2 == 0 {
            "appendOutcomeUnknown"
        } else {
            "localIntentDurable"
        };
        connection
            .execute(
                "INSERT INTO federation_mailbox_intents(
                    sender_session_id, idempotency_key, sender_host_id,
                    owner_session_id, owner_creation_id, target_session_id,
                    canonical_digest, envelope_json, state, payload, payload_bytes
                 ) VALUES(?1, ?2, 'host-1', ?3, 'cr-1', 'target', 'dig', '{}', ?4, '{}', ?5)",
                rusqlite::params![
                    format!("pending-sender-{i:02}"),
                    format!("k-{:02}", 11 - i),
                    format!("owner-{:02}", (i % 3) + 1),
                    state,
                    i * 100,
                ],
            )
            .unwrap();
    }

    let page1: Vec<i64> = connection
        .prepare(MAILBOX_RELAY_UNHANDED_PAGE_SQL)
        .unwrap()
        .query_map([0_i64], |r| r.get(0))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    assert_eq!(page1, (61_i64..=68).collect::<Vec<_>>());
    let page2: Vec<i64> = connection
        .prepare(MAILBOX_RELAY_UNHANDED_PAGE_SQL)
        .unwrap()
        .query_map([*page1.last().unwrap()], |r| r.get(0))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    assert_eq!(page2, vec![69, 70]);

    // Boot query returns unacknowledged rows (61, 62, 63) plus acknowledged
    // unhanded typedTestRequestWake=1 rows (64, 66, 68, 70), ordered by rowid.
    let boot_rows: Vec<i64> = connection
        .prepare(MAILBOX_RELAY_BOOT_PAGE_SQL)
        .unwrap()
        .query_map([0_i64, 70_i64], |r| r.get(0))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    assert_eq!(boot_rows, vec![61, 62, 63, 64, 66, 68, 70]);

    let pending_intents: Vec<(String, String)> = connection
        .prepare(FEDERATION_SENDER_RECOVERY_SQL)
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    assert_eq!(pending_intents.len(), 10);
    let mut sorted = pending_intents.clone();
    sorted.sort();
    assert_eq!(pending_intents, sorted);

    let (count, total_bytes): (i64, i64) = connection
        .query_row(FEDERATION_SENDER_CAPACITY_SQL, [], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .unwrap();
    assert_eq!((count, total_bytes), (10, 5_500));

    // Grow both boot-recovery branches beyond one 8-row page, measure page-1
    // statement work, then triple the pending backlog and verify page-1 work
    // stays constant (no quadratic multi-index OR materialization) while full
    // pagination visits every eligible row in strict ascending rowid order.
    let insert_boot_backlog = |start: i64, count: i64| {
        for offset in 0..count {
            let seq = start + offset;
            let (ack, handed, wake_json) = if offset % 2 == 0 {
                (0_i64, 1_i64, r#"{"typedTestRequestWake":false}"#)
            } else {
                (1_i64, 0_i64, r#"{"typedTestRequestWake":true}"#)
            };
            connection
                .execute(
                    "INSERT INTO mailbox_relay_notifications(
                        mailbox_id, target_key, through_sequence, record_version,
                        wake_json, peer_json, acknowledged, handed_off, queued
                     ) VALUES(?1, 'target', ?2, 1, ?3, '{}', ?4, ?5, 0)",
                    rusqlite::params![format!("mb-boot-{seq:03}"), seq, wake_json, ack, handed],
                )
                .unwrap();
        }
    };
    insert_boot_backlog(71, 20);
    let measure_boot_page1 = || -> (Vec<i64>, i32, i32) {
        let mut stmt = connection.prepare(MAILBOX_RELAY_BOOT_PAGE_SQL).unwrap();
        let ids = stmt
            .query_map([0_i64, i64::MAX], |r| r.get::<_, i64>(0))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        (
            ids,
            stmt.get_status(rusqlite::StatementStatus::FullscanStep),
            stmt.get_status(rusqlite::StatementStatus::VmStep),
        )
    };
    let (small_ids, small_fullscan, small_vm) = measure_boot_page1();
    assert_eq!(small_ids, vec![61, 62, 63, 64, 66, 68, 70, 71]);
    assert_eq!(small_fullscan, 0);

    insert_boot_backlog(91, 60);
    let (large_ids, large_fullscan, large_vm) = measure_boot_page1();
    assert_eq!(large_ids, small_ids);
    assert_eq!(large_fullscan, 0);
    assert_eq!(
        large_vm, small_vm,
        "boot recovery page-1 work must stay O(1) as the pending backlog grows beyond one page"
    );

    let mut all_boot_ids = Vec::new();
    let mut after = 0_i64;
    let through = 150_i64;
    loop {
        let page: Vec<i64> = connection
            .prepare(MAILBOX_RELAY_BOOT_PAGE_SQL)
            .unwrap()
            .query_map([after, through], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert!(page.len() <= 8);
        if page.is_empty() {
            break;
        }
        after = *page.last().unwrap();
        all_boot_ids.extend(page);
    }
    let mut expected_boot_ids = vec![61, 62, 63, 64, 66, 68, 70];
    expected_boot_ids.extend(71_i64..=150);
    assert_eq!(all_boot_ids, expected_boot_ids);

    // Verify acknowledged, unhanded *ordinary* notifications (without
    // `typedTestRequestWake:true`) sitting before the next typed match do not
    // increase boot-recovery page work (even when the typed branch has fewer
    // than 8 matches remaining).
    {
        let tail_conn = rusqlite::Connection::open_in_memory().unwrap();
        ensure_sqlite_coordination_schema(&tail_conn).unwrap();
        for id in 1_i64..=10 {
            tail_conn
                .execute(
                    "INSERT INTO mailbox_relay_notifications(
                        rowid, mailbox_id, target_key, through_sequence, record_version,
                        wake_json, peer_json, acknowledged, handed_off, queued
                     ) VALUES(?1, ?2, 'target', ?1, 1, '{}', '{}', 0, 1, 0)",
                    rusqlite::params![id, format!("mb-unack-{id:02}")],
                )
                .unwrap();
        }
        tail_conn
            .execute(
                "INSERT INTO mailbox_relay_notifications(
                    rowid, mailbox_id, target_key, through_sequence, record_version,
                    wake_json, peer_json, acknowledged, handed_off, queued
                 ) VALUES(1000, 'mb-typed-end', 'target', 1000, 1, '{\"typedTestRequestWake\":true}', '{}', 1, 0, 0)",
                [],
            )
            .unwrap();

        let measure_tail_boot = || -> (Vec<i64>, i32, i32) {
            let mut stmt = tail_conn.prepare(MAILBOX_RELAY_BOOT_PAGE_SQL).unwrap();
            let ids = stmt
                .query_map([0_i64, 2000_i64], |r| r.get::<_, i64>(0))
                .unwrap()
                .collect::<rusqlite::Result<Vec<_>>>()
                .unwrap();
            (
                ids,
                stmt.get_status(rusqlite::StatementStatus::FullscanStep),
                stmt.get_status(rusqlite::StatementStatus::VmStep),
            )
        };
        let (before_ids, before_fullscan, before_vm) = measure_tail_boot();
        assert_eq!(before_ids, (1_i64..=8).collect::<Vec<_>>());
        assert_eq!(before_fullscan, 0);

        for id in 101_i64..=160 {
            tail_conn
                .execute(
                    "INSERT INTO mailbox_relay_notifications(
                        rowid, mailbox_id, target_key, through_sequence, record_version,
                        wake_json, peer_json, acknowledged, handed_off, queued
                     ) VALUES(?1, ?2, 'target', ?1, 1, '{}', '{}', 1, 0, 0)",
                    rusqlite::params![id, format!("mb-ordinary-{id:03}")],
                )
                .unwrap();
        }

        let (after_ids, after_fullscan, after_vm) = measure_tail_boot();
        assert_eq!(after_ids, before_ids);
        assert_eq!(after_fullscan, 0);
        assert_eq!(
            after_vm, before_vm,
            "acknowledged unhanded ordinary rows before a typed match must not increase boot page VM steps"
        );

        let mut paginated = Vec::new();
        let mut cursor = 0_i64;
        loop {
            let page: Vec<i64> = tail_conn
                .prepare(MAILBOX_RELAY_BOOT_PAGE_SQL)
                .unwrap()
                .query_map([cursor, 2000_i64], |r| r.get(0))
                .unwrap()
                .collect::<rusqlite::Result<Vec<_>>>()
                .unwrap();
            assert!(page.len() <= 8);
            if page.is_empty() {
                break;
            }
            cursor = *page.last().unwrap();
            paginated.extend(page);
        }
        let mut expected = (1_i64..=10).collect::<Vec<_>>();
        expected.push(1000);
        assert_eq!(paginated, expected);
    }

    // Altering any new partial index must fail closed without repairing.
    for index_name in [
        "mailbox_relay_notifications_unhanded",
        "mailbox_relay_notifications_unacknowledged",
        "mailbox_relay_notifications_typed_unhanded",
        "federation_mailbox_intents_pending",
        "federation_mailbox_wakes_pending",
    ] {
        let check_conn = rusqlite::Connection::open_in_memory().unwrap();
        ensure_sqlite_coordination_schema(&check_conn).unwrap();
        check_conn
            .execute_batch(&format!("DROP INDEX {index_name};"))
            .unwrap();
        let altered = coordination_schema_objects(&check_conn).unwrap();
        assert!(
            ensure_sqlite_coordination_schema(&check_conn).is_err(),
            "missing `{index_name}` must fail closed"
        );
        assert_eq!(coordination_schema_objects(&check_conn).unwrap(), altered);
    }
}
