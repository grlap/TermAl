// Passive writer telemetry regressions. Owns bounded observations and actual
// SQLite/fence/HTTP integration checks, not performance thresholds or retries.
use super::*;

fn finish_at(observer: &Arc<PersistObserver>, base: std::time::Instant, success: bool) {
    let mut scope = observer.begin_at(base);
    observer.finish_at(
        success,
        &PersistTickTimings::default(),
        base + Duration::from_micros(50),
    );
    scope.finished = true;
}

#[test]
fn recent_history_is_bounded_and_failed_ticks_are_counted() {
    let observer = Arc::new(PersistObserver::default());
    let base = std::time::Instant::now();
    for tick in 0..40 {
        finish_at(
            &observer,
            base + Duration::from_micros(tick * 100),
            tick % 2 == 0,
        );
    }
    let snapshot = observer.snapshot_at(base);
    assert_eq!(snapshot.completed_ticks, 40);
    assert_eq!(snapshot.failed_ticks, 20);
    assert_eq!(snapshot.recent.len(), 16);
    assert_eq!(snapshot.recent[0].tick, 25);
    assert_eq!(snapshot.recent[15].tick, 40);
    assert!(snapshot.recent.iter().all(|tick| tick.loop_wall_us == 50));
    assert!(snapshot.current.is_none());
    assert!(snapshot.channel_queue_depth.is_none());
}

#[test]
fn slowest_ticks_remain_bounded_after_the_recent_window_expires() {
    let observer = Arc::new(PersistObserver::default());
    let base = std::time::Instant::now();
    for number in 0..40_u64 {
        let started = base + Duration::from_secs(number * 60);
        let mut scope = observer.begin_at(started);
        observer.update(|tick| tick.counts.changed_sessions = number as usize);
        let elapsed = if number < 12 {
            30_000_000 - number * 100_000
        } else {
            50
        };
        observer.finish_at(
            number != 0,
            &PersistTickTimings::default(),
            started + Duration::from_micros(elapsed),
        );
        scope.finished = true;
    }
    let snapshot =
        serde_json::to_value(observer.snapshot_at(base + Duration::from_secs(2400))).unwrap();
    assert_eq!(snapshot["recent"].as_array().unwrap().len(), 16);
    assert_eq!(snapshot["recent"][0]["tick"], 25);
    assert_eq!(snapshot["slowestLimit"], 8);
    let slowest = snapshot["slowest"]
        .as_array()
        .expect("slow ticks outlive recent history");
    assert_eq!(slowest.len(), 8, "retention has a fixed memory bound");
    for (index, tick) in slowest.iter().enumerate() {
        assert_eq!(tick["tick"], index + 1);
        assert_eq!(tick["loopWallUs"], 30_000_000 - index * 100_000);
        assert_eq!(tick["counts"]["changedSessions"], index);
    }
    assert_eq!(
        slowest[0]["success"], false,
        "failed slow ticks are retained too"
    );
}

#[test]
fn slowest_equal_duration_ticks_prefer_newest_and_exclude_active_ticks() {
    let observer = Arc::new(PersistObserver::default());
    let base = std::time::Instant::now();
    for tick in 0..40 {
        finish_at(&observer, base + Duration::from_micros(tick * 100), true);
    }
    let scope = observer.begin_at(base + Duration::from_secs(1));
    let snapshot =
        serde_json::to_value(observer.snapshot_at(base + Duration::from_secs(30))).unwrap();
    let ticks = snapshot["slowest"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tick| tick["tick"].as_u64().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(ticks, (33..=40).rev().collect::<Vec<_>>());
    assert_eq!(snapshot["current"]["sample"]["tick"], 41);
    scope.finish(true, &PersistTickTimings::default());
}

#[test]
fn commit_call_and_cleanup_are_observed_without_claiming_internal_io_timings() {
    for fail_commit in [false, true] {
        let mut connection = rusqlite::Connection::open_in_memory().unwrap();
        connection
            .execute_batch(
                "PRAGMA foreign_keys=ON;
            CREATE TABLE parent(id INTEGER PRIMARY KEY);
            CREATE TABLE child(id INTEGER REFERENCES parent(id) DEFERRABLE INITIALLY DEFERRED);",
            )
            .unwrap();
        let observer = Arc::new(PersistObserver::default());
        let scope = observer.begin_at(std::time::Instant::now());
        let initial =
            serde_json::to_value(observer.snapshot_at(std::time::Instant::now())).unwrap();
        assert_eq!(
            initial["current"]["sample"]["commit"]["sqliteCallUs"]["status"],
            "unavailable"
        );
        let tx = connection.transaction().unwrap();
        if fail_commit {
            tx.execute("INSERT INTO child VALUES(1)", []).unwrap();
        } else {
            tx.execute("INSERT INTO parent VALUES(1)", []).unwrap();
        }
        let result = persist_commit_transaction_observed(tx);
        if fail_commit {
            assert_eq!(
                result.unwrap_err().sqlite_error_code(),
                Some(rusqlite::ErrorCode::ConstraintViolation)
            );
        } else {
            result.unwrap();
        }
        assert!(
            connection.is_autocommit(),
            "failed COMMIT still drops and rolls back the transaction"
        );
        let rows: i64 = connection
            .query_row("SELECT count(*) FROM parent", [], |row| row.get(0))
            .unwrap();
        assert_eq!(rows, i64::from(!fail_commit));
        let child_rows: i64 = connection
            .query_row("SELECT count(*) FROM child", [], |row| row.get(0))
            .unwrap();
        assert_eq!(
            child_rows, 0,
            "failed transaction must not leave partial data"
        );
        scope.finish(!fail_commit, &PersistTickTimings::default());
        let snapshot =
            serde_json::to_value(observer.snapshot_at(std::time::Instant::now())).unwrap();
        let commit = &snapshot["recent"][0]["commit"];
        let attempts = &snapshot["recent"][0]["attempts"]["commit"];
        assert_eq!(attempts["attempts"], 1);
        if fail_commit {
            let code = rusqlite::ffi::SQLITE_CONSTRAINT_FOREIGNKEY.to_string();
            assert_eq!(attempts["sqliteErrors"][code.as_str()], 1);
        } else {
            assert_eq!(attempts["succeeded"], 1);
        }
        for field in ["sqliteCallUs", "transactionCleanupUs"] {
            assert_eq!(commit[field]["status"], "measured");
            assert!(commit[field]["value"].is_u64());
        }
        for field in [
            "walWriteUs",
            "fsyncUs",
            "checkpointUs",
            "walFrames",
            "checkpointedFrames",
        ] {
            assert_eq!(commit[field], json!({"status":"unavailable"}));
        }
    }
}

#[test]
fn observed_autocheckpoint_matches_sqlite_default_with_and_without_a_reader() {
    let root = crate::test_support::temp_root::TestTempRoot::create("persist-wal-observer");
    let paths = [
        root.path().join("default.sqlite"),
        root.path().join("observed.sqlite"),
    ];
    let open = |path: &std::path::Path| {
        let connection = rusqlite::Connection::open(path).unwrap();
        connection
            .execute_batch(
                "PRAGMA journal_mode = WAL;
                 PRAGMA synchronous = NORMAL;
                 PRAGMA busy_timeout = 5000;
                 CREATE TABLE state(value INTEGER NOT NULL);
                 INSERT INTO state VALUES(0);
                 PRAGMA wal_checkpoint(TRUNCATE);
                 PRAGMA wal_autocheckpoint = 2;",
            )
            .unwrap();
        connection
    };
    let mut default = open(&paths[0]);
    let mut observed = open(&paths[1]);
    crate::persist::install_test_wal_observation(&observed);

    let readers = paths.map(|path| {
        let reader = rusqlite::Connection::open(path).unwrap();
        reader.execute_batch("BEGIN").unwrap();
        let value: i64 = reader
            .query_row("SELECT value FROM state", [], |row| row.get(0))
            .unwrap();
        assert_eq!(value, 0);
        reader
    });
    let observer = Arc::new(PersistObserver::default());
    let write = |connection: &mut rusqlite::Connection, value, observe| {
        let tx = connection.transaction().unwrap();
        tx.execute("UPDATE state SET value = ?1", [value]).unwrap();
        if observe {
            let scope = observer.begin_at(std::time::Instant::now());
            persist_commit_transaction_observed(tx).unwrap();
            scope.finish(true, &PersistTickTimings::default());
        } else {
            tx.commit().unwrap();
        }
    };

    let mut readers = Some(readers);
    for value in 1..=4 {
        if value == 4 {
            drop(readers.take());
        }
        write(&mut default, value, false);
        write(&mut observed, value, true);

        for connection in [&default, &observed] {
            let busy_timeout: i64 = connection
                .pragma_query_value(None, "busy_timeout", |row| row.get(0))
                .unwrap();
            assert_eq!(busy_timeout, 5000, "the original busy handler is preserved");
            let persisted: i64 = connection
                .query_row("SELECT value FROM state", [], |row| row.get(0))
                .unwrap();
            assert_eq!(persisted, value);
        }
        assert_eq!(
            std::fs::read(root.path().join("default.sqlite")).unwrap(),
            std::fs::read(root.path().join("observed.sqlite")).unwrap(),
            "both checkpoints update the main database at the same commits",
        );
        let wal_len = |name| std::fs::metadata(root.path().join(name)).unwrap().len();
        assert_eq!(
            wal_len("default.sqlite-wal"),
            wal_len("observed.sqlite-wal")
        );

        let snapshot =
            serde_json::to_value(observer.snapshot_at(std::time::Instant::now())).unwrap();
        let commit = &snapshot["recent"].as_array().unwrap().last().unwrap()["commit"];
        assert_eq!(commit["checkpointAttempts"]["value"], u64::from(value >= 2));
        assert_eq!(
            commit["sqliteCallExcludingCheckpointUs"]["status"],
            "measured"
        );
        if value == 1 {
            assert_eq!(commit["checkpointUs"]["status"], "unavailable");
            assert_eq!(commit["checkpointResultCode"]["status"], "unavailable");
        } else {
            assert_eq!(commit["checkpointUs"]["status"], "measured");
            assert_eq!(
                commit["checkpointResultCode"]["value"],
                rusqlite::ffi::SQLITE_OK
            );
            let log = commit["checkpointLogFrames"]["value"].as_u64().unwrap();
            let backfilled = commit["checkpointedFrames"]["value"].as_u64().unwrap();
            assert_eq!(commit["walFrames"]["value"], log);
            if value < 4 {
                assert!(
                    backfilled < log,
                    "the reader prevents a complete checkpoint"
                );
            } else {
                assert_eq!(
                    backfilled, log,
                    "the next checkpoint completes after release"
                );
            }
        }
    }

    let scope = observer.begin_at(std::time::Instant::now());
    persist_commit_transaction_observed(observed.transaction().unwrap()).unwrap();
    scope.finish(true, &PersistTickTimings::default());
    let snapshot = serde_json::to_value(observer.snapshot_at(std::time::Instant::now())).unwrap();
    let empty_tick = snapshot["recent"].as_array().unwrap().last().unwrap();
    assert_eq!(empty_tick["commit"]["walFrames"]["status"], "unavailable");
    assert_eq!(
        empty_tick["commit"]["checkpointAttempts"]["status"],
        "unavailable"
    );
    assert_eq!(empty_tick["attempts"]["commit"]["attempts"], 1);
    assert_eq!(empty_tick["attempts"]["commit"]["succeeded"], 1);

    observed.close().unwrap();
    let mut disabled = rusqlite::Connection::open(root.path().join("observed.sqlite")).unwrap();
    disabled
        .pragma_update(None, "wal_autocheckpoint", 0)
        .unwrap();
    crate::persist::install_test_wal_observation(&disabled);
    write(&mut disabled, 5, true);
    let snapshot = serde_json::to_value(observer.snapshot_at(std::time::Instant::now())).unwrap();
    let disabled_tick = snapshot["recent"].as_array().unwrap().last().unwrap();
    for field in ["walFrames", "checkpointAttempts", "checkpointUs"] {
        assert_eq!(disabled_tick["commit"][field]["status"], "unavailable");
    }
    disabled.close().unwrap();
    let reopened = rusqlite::Connection::open(root.path().join("observed.sqlite")).unwrap();
    let persisted: i64 = reopened
        .query_row("SELECT value FROM state", [], |row| row.get(0))
        .unwrap();
    assert_eq!(persisted, 5);
}

#[test]
fn live_phase_and_age_remain_available_before_a_tick_completes() {
    let observer = Arc::new(PersistObserver::default());
    let base = std::time::Instant::now();
    let scope = observer.begin_at(base);
    persist_observe_phase("commit");
    observer.update(|tick| tick.counts.metadata_bytes = 123);
    let snapshot = observer.snapshot_at(base + Duration::from_micros(10_000));
    let current = snapshot.current.unwrap();
    assert_eq!(current.phase, "commit");
    assert_eq!(current.age_us, 10_000);
    assert!(current.phase_age_us <= current.age_us);
    assert_eq!(current.sample.counts.metadata_bytes, 123);
    assert_eq!(snapshot.completed_ticks, 0);
    scope.finish(true, &PersistTickTimings::default());
}

#[test]
fn collection_wait_and_hold_are_separate_and_accumulate() {
    let observer = Arc::new(PersistObserver::default());
    let scope = observer.begin_at(std::time::Instant::now());
    observer.collection_lock(Duration::from_micros(13), Duration::from_micros(71));
    observer.collection_lock(Duration::from_micros(5), Duration::from_micros(17));
    let phases = &observer
        .snapshot_at(std::time::Instant::now())
        .current
        .unwrap()
        .sample
        .phases;
    assert_eq!(phases.collect_wait_us, 18);
    assert_eq!(phases.collect_hold_us, 88);
    assert_eq!(phases.collect_lock_count, 2);
    scope.finish(true, &PersistTickTimings::default());
}

#[test]
fn all_existing_phase_durations_are_preserved_in_microseconds() {
    let observer = Arc::new(PersistObserver::default());
    let scope = observer.begin_at(std::time::Instant::now());
    let timings = PersistTickTimings {
        collect: Duration::from_micros(1),
        serialize: Duration::from_micros(2),
        open: Duration::from_micros(3),
        ticket_wait: Duration::from_micros(4),
        statements: Duration::from_micros(5),
        commit: Duration::from_micros(6),
        post_commit: Duration::from_micros(7),
        acknowledge: Duration::from_micros(8),
    };
    scope.finish(true, &timings);
    let sample = observer
        .snapshot_at(std::time::Instant::now())
        .recent
        .pop()
        .unwrap();
    assert_eq!(
        [
            sample.phases.collect_us,
            sample.phases.serialize_us,
            sample.phases.open_us,
            sample.phases.ticket_wait_us,
            sample.phases.statements_us,
            sample.phases.commit_us,
            sample.phases.post_commit_us,
            sample.phases.acknowledge_us
        ],
        [1, 2, 3, 4, 5, 6, 7, 8]
    );
}

#[test]
fn scope_is_thread_local_and_restores_the_previous_observer() {
    let outer = Arc::new(PersistObserver::default());
    let inner = Arc::new(PersistObserver::default());
    let outer_scope = outer.begin_at(std::time::Instant::now());
    {
        let inner_scope = inner.begin_at(std::time::Instant::now());
        persist_observe_phase("serialize");
        inner_scope.finish(true, &PersistTickTimings::default());
    }
    std::thread::spawn(|| persist_observe_phase("foreign_thread"))
        .join()
        .unwrap();
    persist_observe_phase("open");
    assert_eq!(
        outer
            .snapshot_at(std::time::Instant::now())
            .current
            .unwrap()
            .phase,
        "open"
    );
    assert_eq!(
        inner.snapshot_at(std::time::Instant::now()).completed_ticks,
        1
    );
    outer_scope.finish(true, &PersistTickTimings::default());
    PERSIST_OBSERVATION.with(|slot| assert!(slot.borrow().is_none()));
}

#[test]
fn abandoned_scope_records_failure_and_clears_live_state() {
    let observer = Arc::new(PersistObserver::default());
    {
        let _scope = observer.begin_at(std::time::Instant::now());
        persist_observe_phase("serialize");
    }
    let snapshot = observer.snapshot_at(std::time::Instant::now());
    assert_eq!(snapshot.failed_ticks, 1);
    assert!(snapshot.current.is_none());
    PERSIST_OBSERVATION.with(|slot| assert!(slot.borrow().is_none()));
}

#[test]
fn drain_counts_and_fence_age_do_not_change_shutdown_or_expiry() {
    let now = std::time::Instant::now();
    let (mut fence, waiter) =
        PersistFence::new(PersistFenceTarget::TestRunCardsEpoch("e".into()), now);
    fence.observed_created_at = now - Duration::from_micros(500);
    let (tx, rx) = mpsc::channel();
    tx.send(PersistRequest::Delta).unwrap();
    tx.send(PersistRequest::Fence(Box::new(fence))).unwrap();
    tx.send(PersistRequest::Shutdown).unwrap();
    let mut batch = PersistFenceBatch::default();
    assert_eq!(batch.drain_observed(&rx, false), (true, 3));
    let (accepted, age) = batch.take_observer_acceptance();
    assert_eq!(accepted, 1);
    assert!(age >= 500);
    assert_eq!(batch.take_observer_acceptance(), (0, 0));
    assert_eq!(
        waiter.wait_until(now),
        Some(Err(PersistFenceError::Deadline))
    );
    batch.expire_resolved();
    assert!(!batch.has_pending());
}

#[test]
fn real_sql_write_reports_bytes_without_leaking_content_or_changing_ack() {
    let state = test_app_state();
    let id = test_session_id(&state, Agent::Codex);
    {
        let mut inner = state.inner.lock().unwrap();
        let index = inner.find_session_index(&id).unwrap();
        inner.sessions[index].session.preview = "PRIVATE-PREVIEW-🦀".into();
        let record = &mut inner.sessions[index];
        push_message_on_record(
            record,
            Message::Text {
                id: "private-message-id".into(),
                timestamp: "now".into(),
                author: Author::Assistant,
                text: "PRIVATE-TRANSCRIPT-界".into(),
                expanded_text: None,
                source: None,
                attachments: vec![],
            },
        );
        *inner.test_run_cards_epoch = Some("private-epoch".into());
    }
    let observer = Arc::new(PersistObserver::default());
    let scope = observer.begin_at(std::time::Instant::now());
    persist_observe_phase("collect");
    let started = std::time::Instant::now();
    let delta = collect_persist_delta_from_shared_state(&state.inner, 0);
    let mut timings = PersistTickTimings {
        collect: started.elapsed(),
        ..Default::default()
    };
    persist_observe_delta(&delta);
    let (fence, waiter) = PersistFence::new(
        PersistFenceTarget::TestRunCardsEpoch("private-epoch".into()),
        std::time::Instant::now() + TEST_PHASE_DEADLOCK_GUARD,
    );
    let lock = Arc::clone(&state.inner);
    let fence = fence.on_acknowledged(move || assert!(lock.try_lock_now().is_some()));
    let mut batch = PersistFenceBatch::default();
    batch.accept(PersistRequest::Fence(Box::new(fence)));
    let mut cache = SqlitePersistConnectionCache::new();
    cache.connection_for(state.persistence_path.as_path()).unwrap().execute_batch(
        "CREATE TEMP TABLE metadata_write_payload(bytes INTEGER NOT NULL);
         CREATE TEMP TRIGGER observe_metadata_insert AFTER INSERT ON main.state_metadata_units
         BEGIN INSERT INTO metadata_write_payload VALUES(length(CAST(new.value_json AS BLOB))); END;
         CREATE TEMP TRIGGER observe_metadata_update AFTER UPDATE ON main.state_metadata_units
         BEGIN INSERT INTO metadata_write_payload VALUES(length(CAST(new.value_json AS BLOB))); END;"
    ).unwrap();
    persist_delta_with_fences_timed(
        &mut cache,
        state.persistence_path.as_path(),
        &delta,
        &mut batch,
        &mut timings,
    )
    .unwrap();
    assert_eq!(waiter.wait(), Ok(()));
    scope.finish(true, &timings);
    let snapshot = observer.snapshot_at(std::time::Instant::now());
    let sample = &snapshot.recent[0];
    let connection = cache.connection.as_ref().unwrap();
    let metadata_bytes: usize = connection
        .query_row(
            "SELECT coalesce(sum(bytes),0) FROM metadata_write_payload",
            [],
            |row| row.get(0),
        )
        .unwrap();
    let message_bytes: usize = connection.query_row("SELECT length(CAST(value_json AS BLOB)) FROM messages WHERE session_id=?1 AND message_id=?2", [id.as_str(), "private-message-id"], |row| row.get(0)).unwrap();
    assert!(sample.success);
    assert!(sample.counts.payload_measured);
    assert_eq!(sample.counts.metadata_bytes, metadata_bytes);
    assert_eq!(sample.counts.message_bytes, message_bytes);
    assert_eq!(sample.counts.retained_messages, 1);
    assert_eq!(sample.counts.changed_sessions, 1);
    assert!(sample.phases.collect_lock_count >= 2);
    let encoded = serde_json::to_string(&snapshot).unwrap();
    let commit = serde_json::to_value(&sample.commit).unwrap();
    assert_eq!(
        commit["sqliteCallUs"]["status"], "measured",
        "the production delta writer uses the observed COMMIT boundary"
    );
    assert_eq!(commit["transactionCleanupUs"]["status"], "measured");
    assert_eq!(commit["walFrames"]["status"], "measured");
    let sample_json = serde_json::to_value(sample).unwrap();
    for operation in ["open", "begin", "commit", "acknowledge"] {
        let attempts = &sample_json["attempts"][operation];
        assert_eq!(attempts["attempts"], 1, "{operation}");
        assert_eq!(attempts["succeeded"], 1, "{operation}");
    }
    for secret in [
        "PRIVATE-PREVIEW",
        "PRIVATE-TRANSCRIPT",
        "private-message-id",
        "private-epoch",
        &id,
    ] {
        assert!(!encoded.contains(secret), "observer leaked content");
    }
}

#[test]
fn failed_sql_write_still_records_observations_and_preserves_the_error() {
    let root = TestTempRoot::create("persist-observer-failure");
    let blocker = root.path().join("file-not-directory");
    fs::write(&blocker, "block").unwrap();
    let invalid_database = root.path().join("invalid.sqlite");
    fs::write(&invalid_database, [b'x'; 512]).unwrap();
    let state = test_app_state();
    let delta = collect_persist_delta_from_shared_state(&state.inner, 0);
    for (path, expected_opens) in [(blocker.join("state.sqlite"), 0), (invalid_database, 1)] {
        let observer = Arc::new(PersistObserver::default());
        let scope = observer.begin_at(std::time::Instant::now());
        let mut cache = SqlitePersistConnectionCache::new();
        let mut timings = PersistTickTimings::default();
        let error =
            persist_delta_via_cache_timed(&mut cache, &path, &delta, &mut timings).unwrap_err();
        if expected_opens == 1 {
            let failure = error
                .downcast_ref::<rusqlite::Error>()
                .and_then(rusqlite::Error::sqlite_error)
                .unwrap();
            assert_eq!(failure.extended_code.get(), rusqlite::ffi::SQLITE_NOTADB);
        }
        assert!(cache.connection.is_none());
        scope.finish(false, &timings);
        let snapshot = observer.snapshot_at(std::time::Instant::now());
        assert_eq!(snapshot.failed_ticks, 1);
        let sample = &snapshot.recent[0];
        assert!(!sample.success);
        assert!(sample.counts.payload_measured);
        let sample_json = serde_json::to_value(sample).unwrap();
        let open = &sample_json["attempts"]["open"];
        assert_eq!(open["attempts"], expected_opens);
        assert_eq!(open["succeeded"], expected_opens);
        assert_eq!(open["sqliteErrors"], json!({}));
    }
}

#[test]
fn connection_reopen_failure_does_not_report_metadata_commit() {
    let root = TestTempRoot::create("persist-observer-reopen-failure");
    let path = root.path().join("state.sqlite");
    let mut inner = StateInner::new();
    persist_state(&path, &inner).unwrap();
    let delta = inner.collect_persist_delta(0);
    assert_eq!(delta.metadata.federation.version, 0);
    let mut cache = SqlitePersistConnectionCache::new();
    let connection = cache.connection_for(&path).unwrap();
    let before = read_metadata_units_unchecked(connection).unwrap();
    let generation = metadata_unit_generation(connection).unwrap();
    // Fail before the units writer starts. A units SQL fault would reset the
    // observation itself and hide a spurious COMMIT from reopen-time setup.
    connection
        .execute(
            "INSERT INTO meta(key,value) VALUES('federation_state_version','1')",
            [],
        )
        .unwrap();
    cache.invalidate();

    let observer = Arc::new(PersistObserver::default());
    let scope = observer.begin_at(std::time::Instant::now());
    let mut timings = PersistTickTimings::default();
    let error = persist_delta_via_cache_timed(&mut cache, &path, &delta, &mut timings).unwrap_err();
    assert!(
        error
            .to_string()
            .contains("stale federation content in state write")
    );
    assert!(cache.connection.is_none());
    scope.finish(false, &timings);

    let snapshot = observer.snapshot_at(std::time::Instant::now());
    assert_eq!(snapshot.completed_ticks, 1);
    assert_eq!(snapshot.failed_ticks, 1);
    let sample = &snapshot.recent[0];
    assert!(!sample.success);
    assert!(!sample.counts.metadata_transaction_committed);
    assert_eq!(sample.counts.metadata_bytes, 0);
    assert!(sample.counts.metadata_fields.is_empty());
    let connection = open_sqlite_state_connection_unconfigured(&path).unwrap();
    assert_eq!(read_metadata_units_unchecked(&connection).unwrap(), before);
    assert_eq!(metadata_unit_generation(&connection).unwrap(), generation);
    assert_eq!(federation_meta_version(&connection).unwrap(), 1);
}

#[tokio::test]
async fn diagnostics_http_is_bounded_read_only_and_does_not_enqueue_work() {
    let mut state = test_app_state();
    let (tx, rx) = mpsc::channel();
    state.persist_tx = tx;
    let revision = state.inner.lock().unwrap().revision;
    let app = app_router(state.clone());
    for _ in 0..2 {
        let (status, body): (StatusCode, Value) = request_json(
            &app,
            Request::builder()
                .uri("/api/diagnostics/persistence")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["serverInstanceId"], state.server_instance_id);
        assert_eq!(body["writer"]["version"], 1);
        assert_eq!(body["writer"]["recentLimit"], 16);
        assert_eq!(body["writer"]["slowestLimit"], 8);
        assert_eq!(body["writer"]["slowest"], json!([]));
        assert_eq!(body["writer"]["completedTicks"], 0);
        assert!(body["writer"]["channelQueueDepth"].is_null());
        assert!(body["writer"]["current"].is_null());
    }
    assert_eq!(state.inner.lock().unwrap().revision, revision);
    assert!(matches!(rx.try_recv(), Err(mpsc::TryRecvError::Empty)));
    let response = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/diagnostics/persistence")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
}

#[test]
fn diagnostics_http_completes_while_state_inner_is_held_elsewhere() {
    let state = test_app_state();
    let app = app_router(state.clone());
    let held = state.inner.lock().unwrap();
    let (tx, rx) = mpsc::channel();
    let worker = std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let result: (StatusCode, Value) = runtime.block_on(request_json(
            &app,
            Request::builder()
                .uri("/api/diagnostics/persistence")
                .body(Body::empty())
                .unwrap(),
        ));
        tx.send(result).unwrap();
    });
    // This is the suite's existing deadlock guard, not a performance bound.
    // Release the mutex before joining even if a future regression blocks GET.
    let result = rx.recv_timeout(TEST_PHASE_DEADLOCK_GUARD);
    drop(held);
    worker.join().unwrap();
    assert_eq!(
        result.expect("diagnostics must not acquire StateInner").0,
        StatusCode::OK
    );
}

#[tokio::test]
async fn diagnostics_http_reports_per_collection_update_counters() {
    let state = test_app_state();
    let app = app_router(state.clone());
    let project_id = state
        .create_project(CreateProjectRequest {
            name: Some("Observer".to_owned()),
            root_path: state.default_workdir.clone(),
            remote_id: LOCAL_REMOTE_ID.to_owned(),
        })
        .unwrap()
        .project_id;
    let session_id = create_test_project_session(
        &state,
        Agent::Codex,
        &project_id,
        std::path::Path::new(&state.default_workdir),
    );
    state.note_engram_command_started(
        &session_id,
        &EngramObservationProvenance::Ambient,
        "observer-seed",
        Some("cargo test"),
        Some(&state.default_workdir),
    );
    let obs_key = state
        .inner
        .lock()
        .unwrap()
        .test_run_observations
        .keys()
        .next()
        .unwrap()
        .clone();

    {
        let mut inner = state.inner.lock().unwrap();
        assert!(
            inner
                .test_run_observations
                .update("missing", |_| ())
                .is_none()
        );
        assert!(
            inner
                .test_run_observations
                .update(&obs_key, |_| ())
                .is_some()
        );
        assert!(
            inner
                .test_run_observations
                .update_unindexed_fields(&obs_key, |row| {
                    row.validated_unbound = !row.validated_unbound;
                })
                .is_some()
        );
        assert!(
            inner
                .test_run_registrations
                .update("missing-reg", |_| ())
                .is_none()
        );
    }

    let (status, body): (StatusCode, Value) = request_json(
        &app,
        Request::builder()
            .uri("/api/diagnostics/persistence")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body["writer"]["collectionUpdates"]["testRunObservations"],
        json!({
            "updateCalls": 3,
            "keyMissing": 1,
            "rowUnchanged": 1,
            "rowChanged": 1,
        })
    );
    assert_eq!(
        body["writer"]["collectionUpdates"]["testRunRegistrations"],
        json!({
            "updateCalls": 1,
            "keyMissing": 1,
            "rowUnchanged": 0,
            "rowChanged": 0,
        })
    );
    assert_eq!(
        body["writer"]["collectionUpdates"]["testRunCompacted"],
        json!({
            "updateCalls": 0,
            "keyMissing": 0,
            "rowUnchanged": 0,
            "rowChanged": 0,
        })
    );
}

#[test]
fn slowest_and_recent_ticks_retain_wall_clock_started_at() {
    let observer = Arc::new(PersistObserver::default());
    let base = std::time::Instant::now();
    let wall_base = chrono::DateTime::parse_from_rfc3339("2026-12-15T20:00:00.125Z")
        .unwrap()
        .with_timezone(&chrono::Utc);
    for number in 0..24_u64 {
        let started = base + Duration::from_secs(number * 60);
        let wall_started = wall_base + chrono::Duration::seconds((number * 60) as i64);
        let mut scope = observer.begin_at_wall(started, wall_started);
        if number == 0 {
            let active = serde_json::to_value(observer.snapshot_at(started)).unwrap();
            assert_eq!(
                active["current"]["sample"]["startedAt"],
                "2026-12-15T20:00:00.125Z"
            );
        }
        let elapsed = if number < 4 {
            30_000_000 - number * 100_000
        } else {
            50
        };
        observer.finish_at(
            true,
            &PersistTickTimings::default(),
            started + Duration::from_micros(elapsed),
        );
        scope.finished = true;
    }
    let snapshot =
        serde_json::to_value(observer.snapshot_at(base + Duration::from_secs(1500))).unwrap();
    let slowest = snapshot["slowest"].as_array().unwrap();
    assert_eq!(slowest[0]["tick"], 1);
    assert_eq!(slowest[0]["startedAt"], "2026-12-15T20:00:00.125Z");
    assert_eq!(slowest[1]["tick"], 2);
    assert_eq!(slowest[1]["startedAt"], "2026-12-15T20:01:00.125Z");
    let recent = snapshot["recent"].as_array().unwrap();
    assert_eq!(recent[0]["tick"], 9);
    assert_eq!(recent[0]["startedAt"], "2026-12-15T20:08:00.125Z");
    assert_eq!(recent.last().unwrap()["tick"], 24);
    assert_eq!(
        recent.last().unwrap()["startedAt"],
        "2026-12-15T20:23:00.125Z"
    );
}

#[test]
fn open_phase_split_reports_reopen_reuse_and_open_failure() {
    let state = test_app_state();
    let mut cache = SqlitePersistConnectionCache::new();

    let run_tick = |cache: &mut SqlitePersistConnectionCache, path: &std::path::Path| {
        let observer = Arc::new(PersistObserver::default());
        let scope = observer.begin_at(std::time::Instant::now());
        let delta = collect_persist_delta_from_shared_state(&state.inner, 0);
        let mut timings = PersistTickTimings::default();
        let result = persist_delta_via_cache_timed(cache, path, &delta, &mut timings);
        scope.finish(result.is_ok(), &timings);
        let snapshot =
            serde_json::to_value(observer.snapshot_at(std::time::Instant::now())).unwrap();
        (result, snapshot["recent"][0].clone())
    };

    let (first_res, first_tick) = run_tick(&mut cache, state.persistence_path.as_path());
    first_res.unwrap();
    assert_eq!(first_tick["phases"]["openReusedConnection"], false);
    assert!(first_tick["phases"]["openConnectionUs"].is_u64());
    assert!(first_tick["phases"]["openPathChecksUs"].is_u64());
    assert_eq!(first_tick["statements"]["measured"], true);

    let (second_res, second_tick) = run_tick(&mut cache, state.persistence_path.as_path());
    second_res.unwrap();
    assert_eq!(second_tick["phases"]["openReusedConnection"], true);
    assert!(second_tick["phases"]["openConnectionUs"].is_u64());
    assert!(second_tick["phases"]["openPathChecksUs"].is_u64());

    cache.invalidate();
    let (reopened_res, reopened_tick) = run_tick(&mut cache, state.persistence_path.as_path());
    reopened_res.unwrap();
    assert_eq!(reopened_tick["phases"]["openReusedConnection"], false);
    assert!(reopened_tick["phases"]["openConnectionUs"].is_u64());
    assert!(reopened_tick["phases"]["openPathChecksUs"].is_u64());

    let root = TestTempRoot::create("persist-observer-open-split-failure");
    let blocker = root.path().join("not-a-directory");
    fs::write(&blocker, "block").unwrap();
    let mut failed_cache = SqlitePersistConnectionCache::new();
    let (failed_res, failed_tick) = run_tick(&mut failed_cache, &blocker.join("state.sqlite"));
    assert!(failed_res.is_err());
    assert_eq!(failed_tick["phases"]["openReusedConnection"], false);
    assert!(failed_tick["phases"]["openConnectionUs"].is_u64());
    assert!(failed_tick["phases"]["openPathChecksUs"].is_null());
    assert_eq!(failed_tick["statements"]["measured"], false);
    for field in ["cacheHits", "cacheMisses", "cacheWrites", "fullscanSteps"] {
        assert_eq!(
            failed_tick["statements"]["sqlite"][field],
            json!({"status": "unavailable"})
        );
    }
}

#[test]
fn statements_split_by_group_and_sqlite_counters_reflect_actual_writer_work() {
    let state = test_app_state();
    let session_id = test_session_id(&state, Agent::Codex);
    let delegation_id = "delegation-observer-s2".to_owned();
    let now_stamp = "2026-12-15T20:30:00.000Z".to_owned();
    {
        let mut inner = state.inner.lock().unwrap();
        let index = inner.find_session_index(&session_id).unwrap();
        let record = &mut inner.sessions[index];
        push_message_on_record(
            record,
            Message::Text {
                id: "msg-observer-s2-1".into(),
                timestamp: "now".into(),
                author: Author::Assistant,
                text: "SECRET-S2-TRANSCRIPT".into(),
                expanded_text: None,
                source: None,
                attachments: vec![],
            },
        );
        *inner.test_run_cards_epoch = Some("epoch-observer-s2-1".into());
        let delegation_index = inner.delegations.len();
        inner.delegations.push(DelegationRecord {
            original_project_id: None,
            project_basis_recorded: false,
            id: delegation_id.clone(),
            parent_session_id: session_id.clone(),
            child_session_id: "child-observer-s2".into(),
            mode: DelegationMode::Reviewer,
            status: DelegationStatus::Running,
            title: "Reviewer".into(),
            prompt: "SECRET-S2-DELEGATION-PROMPT".into(),
            cwd: state.default_workdir.clone(),
            agent: Agent::Codex,
            model: None,
            write_policy: DelegationWritePolicy::ReadOnly,
            created_at: now_stamp.clone(),
            started_at: Some(now_stamp.clone()),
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
        });
        inner.mark_delegation_mutated(delegation_index);
        inner.revision = inner.revision.saturating_add(1);
    }

    let mut cache = SqlitePersistConnectionCache::new();
    let run_delta = |cache: &mut SqlitePersistConnectionCache, watermark: u64| {
        let observer = Arc::new(PersistObserver::default());
        let scope = observer.begin_at(std::time::Instant::now());
        let delta = collect_persist_delta_from_shared_state(&state.inner, watermark);
        let next_watermark = delta.watermark;
        let mut timings = PersistTickTimings::default();
        persist_delta_via_cache_timed(
            cache,
            state.persistence_path.as_path(),
            &delta,
            &mut timings,
        )
        .unwrap();
        scope.finish(true, &timings);
        let snapshot =
            serde_json::to_value(observer.snapshot_at(std::time::Instant::now())).unwrap();
        (next_watermark, snapshot)
    };

    // Tick 1: metadata units + session + transcript row + delegation.
    let (watermark, snap1) = run_delta(&mut cache, 0);
    let tick1 = &snap1["recent"][0];
    let stmts1 = &tick1["statements"];
    assert_eq!(stmts1["measured"], true);
    assert!(
        stmts1["metadataUnits"]["statements"].as_u64().unwrap() > 0,
        "metadata units group must record its SQL statements: {stmts1}"
    );
    assert!(
        stmts1["sessions"]["statements"].as_u64().unwrap() >= 3,
        "session group must record SAVEPOINT, INSERT INTO sessions, and RELEASE: {stmts1}"
    );
    assert!(
        stmts1["transcriptRows"]["statements"].as_u64().unwrap() >= 2,
        "transcript rows group must record message remove/upsert statements: {stmts1}"
    );
    assert_eq!(
        stmts1["delegations"]["statements"].as_u64().unwrap(),
        1,
        "one delegation upsert must be attributed to delegations: {stmts1}"
    );
    assert!(
        stmts1["other"]["statements"].as_u64().unwrap() > 0,
        "transaction preamble/validation statements belong to other: {stmts1}"
    );
    let sqlite1 = &stmts1["sqlite"];
    for field in ["cacheHits", "cacheMisses", "cacheWrites", "fullscanSteps"] {
        assert_eq!(sqlite1[field]["status"], "measured", "{field}: {sqlite1}");
    }
    let hits1 = sqlite1["cacheHits"]["value"].as_u64().unwrap();
    let misses1 = sqlite1["cacheMisses"]["value"].as_u64().unwrap();
    let writes1 = sqlite1["cacheWrites"]["value"].as_u64().unwrap();
    assert!(hits1 + misses1 > 0, "SQLite page cache must be accessed");
    assert!(
        writes1 > 0,
        "committed delta must record SQLite cache writes"
    );
    let encoded = serde_json::to_string(&snap1).unwrap();
    assert!(!encoded.contains("SECRET-S2-TRANSCRIPT"));
    assert!(!encoded.contains("SECRET-S2-DELEGATION-PROMPT"));

    // Tick 2: metadata-only change leaves sessions, transcript rows, and delegations at 0.
    {
        let mut inner = state.inner.lock().unwrap();
        *inner.test_run_cards_epoch = Some("epoch-observer-s2-2".into());
        inner.revision = inner.revision.saturating_add(1);
    }
    let (watermark, snap2) = run_delta(&mut cache, watermark);
    let stmts2 = &snap2["recent"][0]["statements"];
    assert!(stmts2["metadataUnits"]["statements"].as_u64().unwrap() > 0);
    assert_eq!(stmts2["sessions"]["statements"], 0);
    assert_eq!(stmts2["transcriptRows"]["statements"], 0);
    assert_eq!(stmts2["delegations"]["statements"], 0);
    assert_eq!(stmts2["sqlite"]["cacheHits"]["status"], "measured");
    assert_eq!(stmts2["sqlite"]["cacheWrites"]["status"], "measured");

    // Tick 3: removing one session and one delegation attributes 1 statement to each group.
    {
        let mut inner = state.inner.lock().unwrap();
        inner
            .sessions
            .retain(|record| record.session.id != session_id);
        inner.removed_session_ids.push(session_id.clone());
        let delegation_index = inner
            .delegations
            .iter()
            .position(|record| record.id == delegation_id)
            .unwrap();
        inner.remove_delegation_at(delegation_index);
        inner.revision = inner.revision.saturating_add(1);
    }
    let (_, snap3) = run_delta(&mut cache, watermark);
    let stmts3 = &snap3["recent"][0]["statements"];
    assert_eq!(stmts3["sessions"]["statements"], 1);
    assert_eq!(stmts3["transcriptRows"]["statements"], 0);
    assert_eq!(stmts3["delegations"]["statements"], 1);
}

#[test]
fn sqlite_fullscan_steps_distinguishes_scan_from_indexed_lookup_and_resets_between_ticks() {
    let mut connection = rusqlite::Connection::open_in_memory().unwrap();
    connection
        .execute_batch(
            "CREATE TABLE items(id INTEGER PRIMARY KEY, label TEXT NOT NULL);
             INSERT INTO items VALUES (1, 'a'), (2, 'b'), (3, 'c'), (4, 'd'), (5, 'e');",
        )
        .unwrap();
    let scan_sql = "SELECT count(*) FROM items WHERE label = ?1";

    // Tick 1: measure the exact single-execution full-scan step count for the cached SQL.
    let observer1 = Arc::new(PersistObserver::default());
    let scope1 = observer1.begin_at(std::time::Instant::now());
    crate::persist::observe_sqlite_tick_on_connection(&mut connection, |conn| {
        let _group = crate::persist::persist_statement_group_scope(
            crate::persist::PersistStatementGroup::TranscriptRows,
        );
        let mut scan = conn.prepare_cached(scan_sql).unwrap();
        let count: i64 = scan.query_row(["e"], |row| row.get(0)).unwrap();
        assert_eq!(count, 1);
    });
    scope1.finish(true, &PersistTickTimings::default());
    let tick1 = serde_json::to_value(observer1.snapshot_at(std::time::Instant::now())).unwrap();
    let stmts1 = &tick1["recent"][0]["statements"];
    let single_scan_steps = stmts1["transcriptRows"]["fullscanSteps"].as_u64().unwrap();
    assert_eq!(stmts1["measured"], true);
    assert_eq!(stmts1["transcriptRows"]["statements"], 1);
    assert!(
        single_scan_steps >= 4,
        "5-row unindexed scan must report positive fullscan_steps, got {single_scan_steps}"
    );
    assert_eq!(
        stmts1["sqlite"]["fullscanSteps"],
        json!({"status": "measured", "value": single_scan_steps})
    );

    // Execute the exact same cached statement outside any observed tick to prime
    // its unreset SQLITE_STMTSTATUS_FULLSCAN_STEP counter.
    {
        let mut pre_scan = connection.prepare_cached(scan_sql).unwrap();
        let count: i64 = pre_scan.query_row(["e"], |row| row.get(0)).unwrap();
        assert_eq!(count, 1);
    }

    // Tick 2: nested TranscriptRows group inside Sessions runs the same primed
    // cached SQL once. Its counter must equal the exact single-execution count
    // (not 2 * single_scan_steps), proving pre-tick cached counters were reset.
    let observer2 = Arc::new(PersistObserver::default());
    let scope2 = observer2.begin_at(std::time::Instant::now());
    crate::persist::observe_sqlite_tick_on_connection(&mut connection, |conn| {
        let _outer = crate::persist::persist_statement_group_scope(
            crate::persist::PersistStatementGroup::Sessions,
        );
        let _inner = crate::persist::persist_statement_group_scope(
            crate::persist::PersistStatementGroup::TranscriptRows,
        );
        let mut scan = conn.prepare_cached(scan_sql).unwrap();
        let count: i64 = scan.query_row(["e"], |row| row.get(0)).unwrap();
        assert_eq!(count, 1);
    });
    scope2.finish(true, &PersistTickTimings::default());
    let tick2 = serde_json::to_value(observer2.snapshot_at(std::time::Instant::now())).unwrap();
    let stmts2 = &tick2["recent"][0]["statements"];
    assert_eq!(stmts2["measured"], true);
    assert_eq!(stmts2["sessions"]["statements"], 0);
    assert_eq!(stmts2["sessions"]["fullscanSteps"], 0);
    assert_eq!(stmts2["transcriptRows"]["statements"], 1);
    assert_eq!(stmts2["transcriptRows"]["fullscanSteps"], single_scan_steps);
    assert_eq!(
        stmts2["sqlite"]["fullscanSteps"],
        json!({"status": "measured", "value": single_scan_steps})
    );

    // Tick 3: indexed PK lookup only -> 0 full-scan steps.
    let observer3 = Arc::new(PersistObserver::default());
    let scope3 = observer3.begin_at(std::time::Instant::now());
    crate::persist::observe_sqlite_tick_on_connection(&mut connection, |conn| {
        let _group = crate::persist::persist_statement_group_scope(
            crate::persist::PersistStatementGroup::Delegations,
        );
        let label: String = conn
            .query_row("SELECT label FROM items WHERE id = ?1", [1], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(label, "a");
    });
    scope3.finish(true, &PersistTickTimings::default());
    let tick3 = serde_json::to_value(observer3.snapshot_at(std::time::Instant::now())).unwrap();
    let stmts3 = &tick3["recent"][0]["statements"];
    assert_eq!(stmts3["measured"], true);
    assert_eq!(stmts3["delegations"]["statements"], 1);
    assert_eq!(stmts3["delegations"]["fullscanSteps"], 0);
    assert_eq!(
        stmts3["sqlite"]["fullscanSteps"],
        json!({"status": "measured", "value": 0})
    );
}

#[tokio::test]
async fn diagnostics_http_projects_s2_tick_attribution_fields() {
    let state = test_app_state();
    let app = app_router(state.clone());
    let wall_start = chrono::DateTime::parse_from_rfc3339("2026-12-15T21:00:00.250Z")
        .unwrap()
        .with_timezone(&chrono::Utc);
    let mut cache = SqlitePersistConnectionCache::new();
    let delta = collect_persist_delta_from_shared_state(&state.inner, 0);
    let mut timings = PersistTickTimings::default();
    let scope = state
        .persist_observer
        .begin_at_wall(std::time::Instant::now(), wall_start);
    persist_delta_via_cache_timed(
        &mut cache,
        state.persistence_path.as_path(),
        &delta,
        &mut timings,
    )
    .unwrap();
    scope.finish(true, &timings);

    let (status, body): (StatusCode, Value) = request_json(
        &app,
        Request::builder()
            .uri("/api/diagnostics/persistence")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    for window in ["recent", "slowest"] {
        let tick = &body["writer"][window][0];
        assert_eq!(tick["startedAt"], "2026-12-15T21:00:00.250Z");
        assert_eq!(tick["phases"]["openReusedConnection"], false);
        assert!(tick["phases"]["openConnectionUs"].is_u64());
        assert!(tick["phases"]["openPathChecksUs"].is_u64());
        assert_eq!(tick["statements"]["measured"], true);
        assert!(
            tick["statements"]["metadataUnits"]["statements"]
                .as_u64()
                .unwrap()
                > 0
        );
        for field in ["cacheHits", "cacheMisses", "cacheWrites", "fullscanSteps"] {
            assert_eq!(tick["statements"]["sqlite"][field]["status"], "measured");
        }
    }
}
