//! The write cut checks a row it has just written from memory and reads every
//! other owner back from the store. Both routes judge a mirror the same way,
//! and as the startup guard will judge it when the store is next opened.
use super::*;

/// How the cut reaches the row under test.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Route {
    /// Serialized, and its savepoint committed in this transaction.
    Committed,
    /// Serialized, but not among the committed ids, as after a rolled-back
    /// savepoint. Here the store holds the same row; the writer test below
    /// rolls a real write back over a different one.
    RolledBack,
    /// Outside the batch; only its ledger entry changed.
    LedgerOwner,
    /// Serialized twice under one id, both writes committed: first a row
    /// without the mirror, then the row the store holds.
    WrittenTwice,
    /// Serialized twice under one id, one of the writes rolled back.
    WrittenTwiceOnceRolledBack,
}

const ROUTES: [Route; 5] = [
    Route::Committed,
    Route::RolledBack,
    Route::LedgerOwner,
    Route::WrittenTwice,
    Route::WrittenTwiceOnceRolledBack,
];

impl Route {
    /// Whether the cut judges the row from memory, reading nothing back.
    fn from_memory(self) -> bool {
        matches!(self, Route::Committed | Route::WrittenTwice)
    }
}

/// What the cut answered: its class, which is all a caller can act on, and
/// the refusal itself, compared between routes and never with a wording.
#[derive(Debug, PartialEq)]
enum Verdict {
    Coherent,
    /// The typed refusal the next coherent collection retries.
    LedgerMismatch,
    /// Any other refusal: an ordinary error.
    Refused,
}

struct CutRow {
    turn: OrdinaryRoot,
    operation: EngramCheckpointOperation,
    /// The id the row is stored under; the checkpoint always names the turn's
    /// own session.
    row_id: String,
    mirror: Option<Value>,
    ledger: Vec<EngramCheckpointOperation>,
    /// Arrays nested this deep beside the mirror, in the same row.
    nesting: usize,
}

/// Arrays nested `depth` deep, each built around the one inside it.
fn nested(depth: usize) -> Value {
    (0..depth).fold(json!(0), |inner, _| Value::Array(vec![inner]))
}

/// Objects nested `depth` deep, built the same way.
fn nested_objects(depth: usize) -> Value {
    (0..depth).fold(json!(0), |inner, _| {
        Value::Object([("k".to_owned(), inner)].into_iter().collect())
    })
}

impl CutRow {
    fn new(label: &str) -> Self {
        let (turn, operation) = passive_checkpoint_turn(label);
        turn.state.shutdown_persist_blocking();
        Self {
            row_id: turn.session.clone(),
            mirror: Some(serde_json::to_value(&operation).unwrap()),
            ledger: vec![operation.clone()],
            turn,
            operation,
            nesting: 0,
        }
    }

    fn serialized(&self, mirror: Option<&Value>) -> SerializedPersistedSession {
        let mut record = self.turn.record(PersistedSessionRecord::from_record);
        record.session.id = self.row_id.clone();
        match mirror {
            Some(mirror) => record
                .historical_control
                .insert("engramCheckpointOperation".into(), mirror.clone()),
            None => record
                .historical_control
                .remove("engramCheckpointOperation"),
        };
        if self.nesting > 0 {
            record
                .historical_control
                .insert("nestedBesideTheMirror".into(), nested(self.nesting));
        }
        serialize_persisted_session(&record).unwrap()
    }

    /// The verdict by `route`, the refusal it came with, and how many rows
    /// the cut read back for it.
    fn cut(&self, route: Route) -> (Verdict, String, usize) {
        let mut connection =
            rusqlite::Connection::open(self.turn.state.persistence_path.as_path()).unwrap();
        // Left uncommitted: the cut runs inside the writing transaction.
        let transaction = connection.transaction().unwrap();
        let row = self.serialized(self.mirror.as_ref());
        write_serialized_persisted_session(&transaction, &row).unwrap();
        let ledger = EngramSessionObligationLedger {
            schema_version: 1,
            entries: Vec::new(),
            checkpoint_operations: self.ledger.clone(),
        };
        let units =
            metadata_value_to_units(json!({ "engramSessionObligations": &ledger })).unwrap();
        let sessions = match route {
            Route::Committed | Route::RolledBack => vec![row],
            Route::LedgerOwner => Vec::new(),
            Route::WrittenTwice | Route::WrittenTwiceOnceRolledBack => {
                vec![self.serialized(None), row]
            }
        };
        let committed = match route {
            Route::Committed | Route::WrittenTwiceOnceRolledBack => vec![self.row_id.as_str()],
            Route::WrittenTwice => vec![self.row_id.as_str(); 2],
            Route::RolledBack | Route::LedgerOwner => Vec::new(),
        };
        let mut metadata = PersistMetadataUnitCache {
            generation: 0,
            fence_index: None,
            fence_metadata_version: None,
            cold_history_index_synced: false,
            checkpoint_index: checkpoint_index_from_units(&units).unwrap(),
            deferred_checkpoint_ledger: None,
            field_totals: compute_metadata_unit_field_totals(&units),
            units: summarize_metadata_units(&units),
            changed_checkpoint_owners: match route {
                Route::LedgerOwner => BTreeSet::from([self.row_id.clone()]),
                _ => BTreeSet::new(),
            },
        };
        TEST_CHECKPOINT_WRITE_CUT_WORK.with(|work| work.set((0, 0)));
        let (verdict, refusal) = match validate_sqlite_checkpoint_write_cut(
            &transaction,
            &mut metadata,
            &sessions,
            &committed,
        ) {
            Ok(()) => (Verdict::Coherent, String::new()),
            Err(error) if error.is::<PersistCheckpointMirrorLedgerMismatch>() => {
                (Verdict::LedgerMismatch, format!("{error:#}"))
            }
            Err(error) => (Verdict::Refused, format!("{error:#}")),
        };
        // What the cut passes is a store the startup guard opens, and the
        // cut refuses nothing that guard would open but a mirror stored as a
        // string, which that guard reads without its quotes.
        if !matches!(self.mirror, Some(Value::String(_))) {
            assert_eq!(
                validate_sqlite_checkpoint_mirrors(&transaction, &ledger).is_ok(),
                verdict == Verdict::Coherent,
                "the startup guard and the cut by {route:?}"
            );
        }
        (
            verdict,
            refusal,
            TEST_CHECKPOINT_WRITE_CUT_WORK.with(|work| work.get()).1,
        )
    }

    /// Requires `expected` by every route, with the refusal the store route
    /// gives, and returns that refusal.
    fn assert_every_route(&self, expected: Verdict, case: &str) -> String {
        let (_, from_the_store, _) = self.cut(Route::LedgerOwner);
        for route in ROUTES {
            let (verdict, refusal, readbacks) = self.cut(route);
            assert_eq!(verdict, expected, "{case} by {route:?}");
            assert_eq!(
                refusal, from_the_store,
                "{case} by {route:?}: the refusal the store route gives"
            );
            assert_eq!(
                readbacks,
                usize::from(!route.from_memory()),
                "{case} by {route:?}: only a session whose every write committed is not read back"
            );
        }
        from_the_store
    }
}

#[test]
fn checkpoint_cut_reads_back_only_rows_this_transaction_did_not_write() {
    let mut row = CutRow::new("checkpoint-cut-coherent");
    row.assert_every_route(Verdict::Coherent, "a mirror its ledger selects");
    row.mirror = None;
    row.assert_every_route(Verdict::Coherent, "a row without a mirror");
    row.turn.assert_no_control();
}

#[test]
fn checkpoint_cut_judges_a_mirror_the_same_from_memory_and_from_the_store() {
    let mut row = CutRow::new("checkpoint-cut-refusals");
    let canonical = serde_json::to_value(&row.operation).unwrap();

    let mut newer = row.operation.clone();
    accepted_history(&mut newer);
    row.ledger = vec![newer];
    row.assert_every_route(
        Verdict::LedgerMismatch,
        "a canonical mirror its ledger has moved past",
    );
    row.ledger = Vec::new();
    row.assert_every_route(
        Verdict::LedgerMismatch,
        "a canonical mirror its ledger no longer holds",
    );
    row.ledger = vec![row.operation.clone()];

    row.row_id = "session-holding-anothers-mirror".into();
    let misowned = row.assert_every_route(Verdict::Refused, "a mirror stored on another session");
    row.row_id = row.turn.session.clone();

    let mut unrecorded = canonical.clone();
    unrecorded["unrecordedField"] = json!(true);
    row.mirror = Some(unrecorded);
    let malformed =
        row.assert_every_route(Verdict::Refused, "a mirror with a field outside its shape");
    // Told apart by the cut, whatever each refusal says.
    assert_ne!(misowned, malformed);

    let mut omitted = canonical;
    omitted["original"]
        .as_object_mut()
        .unwrap()
        .remove("checkpointOwnerGeneration")
        .unwrap();
    row.mirror = Some(omitted);
    let noncanonical =
        row.assert_every_route(Verdict::Refused, "a mirror that is not in canonical form");
    assert_ne!(misowned, noncanonical);

    row.mirror = Some(json!({"original": 7}));
    let misshapen = row.assert_every_route(Verdict::Refused, "a mirror of the wrong shape");
    assert_ne!(misowned, misshapen);
    row.turn.assert_no_control();
}

// A reader cannot decode a row nested past its own limit and quarantines it
// at startup, but the startup guard still reads the row's mirror and refuses
// the store over it. So the cut judges that mirror by every route. Past what
// SQLite reads as JSON the guard finds no mirror, and neither does the cut.
#[test]
fn checkpoint_cut_judges_the_mirror_of_a_row_no_reader_decodes_whole() {
    let mut row = CutRow::new("checkpoint-cut-undecodable");
    row.ledger = Vec::new();
    row.nesting = 200;
    row.assert_every_route(
        Verdict::LedgerMismatch,
        "a mirror its ledger no longer holds, in a row nested past what a reader decodes",
    );
    row.nesting = 1001;
    row.assert_every_route(
        Verdict::Coherent,
        "the same mirror in a row nested past what SQLite reads",
    );
    row.nesting = 0;
    row.ledger = vec![row.operation.clone()];
    let mut undecodable = serde_json::to_value(&row.operation).unwrap();
    undecodable["unrecordedField"] = nested(200);
    row.mirror = Some(undecodable);
    row.assert_every_route(
        Verdict::Refused,
        "a mirror nested past what a reader decodes",
    );
    // A mirror stored as a string is not a mirror, whether the row is
    // decoded whole or its mirror is taken out by SQLite.
    let quoted = json!(serde_json::to_string(&row.operation).unwrap());
    row.mirror = Some(quoted);
    for nesting in [0, 200] {
        row.nesting = nesting;
        row.assert_every_route(Verdict::Refused, "a mirror stored as a string");
    }
    row.turn.assert_no_control();
}

// The nesting counted while a row is written is the nesting SQLite counts,
// on both sides of its limit and for both kinds of nesting, and the text is
// the text an uncounted write gives.
#[test]
fn persisted_json_nesting_is_counted_as_sqlite_counts_it() {
    let connection = rusqlite::Connection::open_in_memory().unwrap();
    for depth in [1, 999, 1000, 1001, 1002] {
        for value in [nested(depth), nested_objects(depth)] {
            let (json, nesting) = persisted_json_with_nesting(&value).unwrap();
            assert_eq!(nesting, depth);
            assert_eq!(json, serde_json::to_string(&value).unwrap());
            let reads: bool = connection
                .query_row("SELECT json_valid(?1)", [&json], |row| row.get(0))
                .unwrap();
            assert_eq!(nesting <= SQLITE_JSON_NESTING, reads, "{depth} deep");
        }
    }
    // A bracket in a string opens nothing, and siblings do not add up.
    let (_, nesting) = persisted_json_with_nesting(&json!([["[{"], [{ "k": "{[" }]])).unwrap();
    assert_eq!(nesting, 3);
}

fn stored_message(id: &str) -> Message {
    Message::Text {
        id: id.to_owned(),
        timestamp: "2026-11-01T00:00:00Z".into(),
        author: Author::Assistant,
        text: format!("retained {id}"),
        expanded_text: None,
        source: None,
        attachments: Vec::new(),
    }
}

#[test]
fn checkpoint_cut_judges_the_stored_row_when_its_write_rolls_back() {
    let (mut turn, operation) = passive_checkpoint_turn("checkpoint-cut-rolled-back");
    turn.edit(|record| {
        for id in ["body-0", "body-1", "body-2"] {
            push_message_on_record(record, stored_message(id));
        }
    });
    let mut writer = CheckpointDeltaWriter::attach(&mut turn.state);
    assert_checkpoint_row_matches_ledger(&turn);
    // In memory the mirror and its ledger entry move on together, while the
    // row's transcript now repeats a stored message id at another position.
    let mut newer = operation.clone();
    accepted_history(&mut newer);
    {
        let mut inner = turn.state.inner.lock().unwrap();
        install_historical_checkpoint(&mut inner, &turn.session, &newer);
        let record = inner.session_mut(&turn.session).unwrap();
        record.session.messages.remove(0);
        record.session.messages.remove(0);
        record.message_start_index = 2;
        record.session.messages_loaded = false;
        record.session.messages[0] = stored_message("body-0");
        record.message_positions = build_message_positions(&record.session.messages);
        turn.state.commit_locked(&mut inner).unwrap();
    }
    let before = checkpoint_sql_cut(&writer.path);
    let delta = collect_persist_delta_from_shared_state(&writer.inner, writer.watermark);
    let target = selected_row_fence(&turn);
    let clock = turn.state.engram_budget_clock();
    let (fence, waiter) =
        PersistFence::new_with_clock(target, clock.now() + Duration::from_secs(20), clock);
    writer.batch.accept(PersistRequest::Fence(Box::new(fence)));
    reset_test_checkpoint_write_cut_stats();
    let error =
        persist_delta_with_fences(&mut writer.cache, &writer.path, &delta, &mut writer.batch)
            .unwrap_err();
    // Only the store knows the row the rollback kept. Judged from memory, the
    // newer mirror would agree with the newer ledger and the cut would pass.
    assert!(
        error.is::<PersistCheckpointMirrorLedgerMismatch>(),
        "the kept row's older mirror meets the newer ledger: {error:#}"
    );
    let stats = test_checkpoint_write_cut_stats();
    assert_eq!(stats.fast_path_skips, 0);
    assert_eq!(stats.full_validations, 1);
    assert_eq!(stats.committed_id_collections, 1);
    assert_eq!(stats.statements_prepared, 1);
    assert_eq!(stats.row_probes, 1, "the rolled-back row is read back");
    assert_eq!(
        TEST_CHECKPOINT_WRITE_CUT_WORK.with(|work| work.get()).1,
        1,
        "the rolled-back row is read back"
    );
    assert!(
        waiter.completion.poll_at(waiter.now()).is_none(),
        "a refused cut must not advance acknowledgements"
    );
    assert_eq!(
        delta
            .metadata
            .metadata_capture
            .applied
            .load(std::sync::atomic::Ordering::Acquire),
        0
    );
    assert_eq!(
        checkpoint_sql_cut(&writer.path),
        before,
        "the refused cut leaves the store as it was"
    );
    turn.assert_no_control();
}

/// Takes the row of `session` out of a snapshot.
fn take_row(snapshot: &mut PersistedState, session: &str) -> PersistedSessionRecord {
    let index = snapshot
        .sessions
        .iter()
        .position(|record| record.session.id == session)
        .unwrap();
    snapshot.sessions.remove(index)
}

// One session written twice by the full writer, as two rows that differ in
// their mirror. Where both writes commit the store holds the second row, and
// the cut judges that one from memory. Where the second write rolls back the
// store keeps the first, and the cut reads it back.
#[test]
fn checkpoint_cut_judges_the_row_the_store_holds_for_a_session_written_twice() {
    let (mut turn, operation) = passive_checkpoint_turn("checkpoint-cut-written-twice");
    turn.edit(|record| {
        for id in ["body-0", "body-1", "body-2"] {
            push_message_on_record(record, stored_message(id));
        }
    });
    let writer = CheckpointDeltaWriter::attach(&mut turn.state);
    let path = writer.path.as_path();
    let session = turn.session.clone();
    let snapshot = || PersistedState::from_inner(&turn.state.inner.lock().unwrap());
    let stored_mirror = || {
        let connection = rusqlite::Connection::open(path).unwrap();
        let row: String = connection
            .query_row(
                "SELECT value_json FROM sessions WHERE id=?1",
                [&session],
                |row| row.get(0),
            )
            .unwrap();
        serde_json::from_str::<Value>(&row).unwrap()["engramCheckpointOperation"].take()
    };
    let write = |snapshot: &PersistedState| {
        TEST_CHECKPOINT_WRITE_CUT_WORK.with(|work| work.set((0, 0)));
        let written = persist_persisted_state_to_sqlite(path, snapshot);
        (
            written,
            TEST_CHECKPOINT_WRITE_CUT_WORK.with(|work| work.get()).1,
        )
    };

    // The row as stored, with the mirror the ledger held then.
    let older = take_row(&mut snapshot(), &session);
    // The ledger and the mirror move on together.
    let mut moved = operation.clone();
    accepted_history(&mut moved);
    {
        let mut inner = turn.state.inner.lock().unwrap();
        install_historical_checkpoint(&mut inner, &session, &moved);
        turn.state.commit_locked(&mut inner).unwrap();
    }
    let newer = take_row(&mut snapshot(), &session);
    let before = checkpoint_sql_cut(path);

    // Both commit, the older row last: that is the row the store would hold.
    let mut twice = snapshot();
    twice.sessions.push(older.clone());
    let (written, readbacks) = write(&twice);
    assert!(
        written
            .unwrap_err()
            .is::<PersistCheckpointMirrorLedgerMismatch>(),
        "the older mirror, written last, meets the newer ledger"
    );
    assert_eq!(readbacks, 0, "both writes committed");
    assert_eq!(checkpoint_sql_cut(path), before);

    // The second write rolls back: its transcript repeats a stored message
    // id at another position. The store keeps the first, older row. Judged
    // from memory, the second row's newer mirror would pass.
    {
        let mut inner = turn.state.inner.lock().unwrap();
        let record = inner.session_mut(&session).unwrap();
        record.session.messages.remove(0);
        record.session.messages.remove(0);
        record.message_start_index = 2;
        record.session.messages_loaded = false;
        record.session.messages[0] = stored_message("body-0");
        record.message_positions = build_message_positions(&record.session.messages);
        turn.state.commit_locked(&mut inner).unwrap();
    }
    let mut twice = snapshot();
    let rolled_back = take_row(&mut twice, &session);
    twice.sessions.push(older.clone());
    twice.sessions.push(rolled_back);
    let (written, readbacks) = write(&twice);
    assert!(
        written
            .unwrap_err()
            .is::<PersistCheckpointMirrorLedgerMismatch>(),
        "the kept row's older mirror meets the newer ledger"
    );
    assert_eq!(
        readbacks, 1,
        "the session with a rolled-back write is read back"
    );
    assert_eq!(checkpoint_sql_cut(path), before);

    // Both commit, the newer row last.
    let mut twice = snapshot();
    take_row(&mut twice, &session);
    twice.sessions.push(older);
    twice.sessions.push(newer);
    let (written, readbacks) = write(&twice);
    written.unwrap();
    assert_eq!(readbacks, 0, "both writes committed");
    assert_eq!(stored_mirror(), serde_json::to_value(&moved).unwrap());
    turn.assert_no_control();
}

#[test]
fn checkpoint_cut_fast_path_skips_validation_work_on_clean_full_and_delta_writes() {
    let (mut turn, operation) = passive_checkpoint_turn("checkpoint-cut-fast-path");
    let sibling = create_test_project_session(&turn.state, Agent::Codex, &turn.project, &turn.root);
    // Clear the legacy mirror and ledger so the store holds an ordinary empty ledger.
    {
        let mut inner = turn.state.inner.lock().unwrap();
        inner
            .session_mut(&turn.session)
            .unwrap()
            .engram
            .historical_control
            .remove("engramCheckpointOperation");
        inner
            .engram_session_obligations
            .checkpoint_operations
            .clear();
        turn.state.commit_locked(&mut inner).unwrap();
    }
    let mut writer = CheckpointDeltaWriter::attach(&mut turn.state);

    // Clean delta writes (both warm and cold cache) take the fast path and acknowledge fences.
    for cold_cache in [false, true] {
        if cold_cache {
            writer.cache.invalidate();
        }
        {
            let mut inner = turn.state.inner.lock().unwrap();
            enqueue_selected_row(&mut inner, &turn.session);
            inner.session_mut(&sibling).unwrap().session.preview =
                format!("clean-delta-cold-{cold_cache}");
            turn.state.commit_locked(&mut inner).unwrap();
        }
        let target = selected_row_fence(&turn);
        let clock = turn.state.engram_budget_clock();
        let (fence, waiter) =
            PersistFence::new_with_clock(target, clock.now() + Duration::from_secs(20), clock);
        writer.batch.accept(PersistRequest::Fence(Box::new(fence)));
        reset_test_checkpoint_write_cut_stats();
        writer.write();
        waiter.wait().unwrap();
        assert_eq!(
            test_checkpoint_write_cut_stats(),
            TestCheckpointWriteCutStats {
                fast_path_skips: 1,
                ledger_parses: usize::from(cold_cache),
                ..Default::default()
            },
            "clean delta write (cold_cache={cold_cache}) skips write-cut work"
        );
    }

    // Clean full write takes the fast path with zero maps, owner traversal, prepares or digests.
    {
        let mut inner = turn.state.inner.lock().unwrap();
        inner.session_mut(&sibling).unwrap().session.preview = "clean-full-write".into();
        turn.state.commit_locked(&mut inner).unwrap();
        reset_test_checkpoint_write_cut_stats();
        persist_locked_state_to_sqlite(&writer.path, &inner).unwrap();
    }
    assert_eq!(
        test_checkpoint_write_cut_stats(),
        TestCheckpointWriteCutStats {
            fast_path_skips: 1,
            ledger_parses: 1,
            ..Default::default()
        },
        "clean full write skips write-cut work"
    );
    let loaded = load_state(&writer.path).unwrap().unwrap();
    assert_eq!(
        loaded
            .sessions
            .iter()
            .find(|row| row.session.id == sibling)
            .unwrap()
            .session
            .preview,
        "clean-full-write"
    );

    // A row nested past SQLite's JSON depth limit carries no SQLite-visible mirror,
    // so both full and delta writers take the fast path even when historical_control
    // contains the field.
    let mirror = serde_json::to_value(&operation).unwrap();
    {
        let mut inner = turn.state.inner.lock().unwrap();
        let record = inner.session_mut(&turn.session).unwrap();
        record
            .engram
            .historical_control
            .insert("engramCheckpointOperation".into(), mirror);
        record.engram.historical_control.insert(
            "nestedBesideTheMirror".into(),
            nested(SQLITE_JSON_NESTING + 1),
        );
        turn.state.commit_locked(&mut inner).unwrap();
        reset_test_checkpoint_write_cut_stats();
        persist_locked_state_to_sqlite(&writer.path, &inner).unwrap();
    }
    assert_eq!(
        test_checkpoint_write_cut_stats(),
        TestCheckpointWriteCutStats {
            fast_path_skips: 1,
            ledger_parses: 1,
            ..Default::default()
        },
        "full write with nesting past SQLite JSON limit has no visible mirror"
    );

    writer.cache.invalidate();
    {
        let mut inner = turn.state.inner.lock().unwrap();
        enqueue_selected_row(&mut inner, &turn.session);
        turn.state.commit_locked(&mut inner).unwrap();
    }
    reset_test_checkpoint_write_cut_stats();
    writer.write();
    assert_eq!(
        test_checkpoint_write_cut_stats(),
        TestCheckpointWriteCutStats {
            fast_path_skips: 1,
            ledger_parses: 1,
            ..Default::default()
        },
        "delta write with nesting past SQLite JSON limit has no visible mirror"
    );
    let connection = rusqlite::Connection::open(&writer.path).unwrap();
    validate_sqlite_checkpoint_mirrors(&connection, &EngramSessionObligationLedger::empty())
        .unwrap();
    turn.assert_no_control();
}

#[test]
fn checkpoint_cut_fallback_distinguishes_zero_probe_mirrors_and_deep_row_mismatch() {
    let (mut turn, operation) = passive_checkpoint_turn("checkpoint-cut-fallback-mirrors");
    let mut writer = CheckpointDeltaWriter::attach(&mut turn.state);

    // Coherent visible mirror: zero SQLite SELECT probes, yet full validation work still runs
    // (proving operation counts distinguish the fast path from merely zero probes).
    {
        let mut inner = turn.state.inner.lock().unwrap();
        enqueue_selected_row(&mut inner, &turn.session);
        turn.state.commit_locked(&mut inner).unwrap();
    }
    let target = selected_row_fence(&turn);
    let clock = turn.state.engram_budget_clock();
    let (fence, waiter) =
        PersistFence::new_with_clock(target, clock.now() + Duration::from_secs(20), clock);
    writer.batch.accept(PersistRequest::Fence(Box::new(fence)));
    reset_test_checkpoint_write_cut_stats();
    writer.write();
    waiter.wait().unwrap();
    let delta_stats = test_checkpoint_write_cut_stats();
    assert_eq!(delta_stats.fast_path_skips, 0);
    assert_eq!(delta_stats.full_validations, 1);
    assert_eq!(delta_stats.ledger_parses, 0);
    assert_eq!(delta_stats.index_builds, 0);
    assert_eq!(delta_stats.committed_id_collections, 0);
    assert!(delta_stats.written_map_entries >= 1);
    assert!(delta_stats.owners_visited >= 1);
    assert_eq!(delta_stats.statements_prepared, 1);
    assert_eq!(delta_stats.mirror_decodes, 1);
    assert_eq!(delta_stats.digest_checks, 1);
    assert_eq!(delta_stats.row_probes, 0);

    {
        let inner = turn.state.inner.lock().unwrap();
        reset_test_checkpoint_write_cut_stats();
        persist_locked_state_to_sqlite(&writer.path, &inner).unwrap();
    }
    let full_stats = test_checkpoint_write_cut_stats();
    assert_eq!(full_stats.fast_path_skips, 0);
    assert_eq!(full_stats.full_validations, 1);
    assert_eq!(
        full_stats.ledger_parses, 1,
        "cold full write with visible mirror must parse the unchanged ledger only once"
    );
    assert_eq!(full_stats.index_builds, 1);
    assert_eq!(full_stats.committed_id_collections, 0);
    assert!(full_stats.written_map_entries >= 1);
    assert!(full_stats.owners_visited >= 1);
    assert_eq!(full_stats.statements_prepared, 1);
    assert_eq!(full_stats.mirror_decodes, 1);
    assert_eq!(full_stats.digest_checks, 2);
    assert_eq!(full_stats.row_probes, 0);

    // Cold-cache delta write with a visible mirror and unchanged ledger also parses
    // the ledger only once and clears the transient carrier before caching.
    writer.cache.invalidate();
    {
        let mut inner = turn.state.inner.lock().unwrap();
        enqueue_selected_row(&mut inner, &turn.session);
        turn.state.commit_locked(&mut inner).unwrap();
    }
    reset_test_checkpoint_write_cut_stats();
    writer.write();
    let cold_delta_stats = test_checkpoint_write_cut_stats();
    assert_eq!(cold_delta_stats.fast_path_skips, 0);
    assert_eq!(cold_delta_stats.full_validations, 1);
    assert_eq!(
        cold_delta_stats.ledger_parses, 1,
        "cold delta write with visible mirror must parse the unchanged ledger only once"
    );
    assert_eq!(cold_delta_stats.index_builds, 1);
    assert_eq!(cold_delta_stats.mirror_decodes, 1);
    assert_eq!(cold_delta_stats.digest_checks, 2);
    assert_eq!(cold_delta_stats.row_probes, 0);
    let cached_after_cold_delta = writer.cache.metadata_units.as_ref().unwrap();
    assert!(cached_after_cold_delta.checkpoint_index.is_some());
    assert!(cached_after_cold_delta.deferred_checkpoint_ledger.is_none());

    // Deep-row visible historical mirror (nesting == 200) disagreeing with ledger
    // must still roll back with PersistCheckpointMirrorLedgerMismatch on both writers
    // and never advance delta acknowledgements.
    let before = checkpoint_sql_cut(&writer.path);
    let mut moved = operation.clone();
    accepted_history(&mut moved);
    let mut deep_mismatch_full = PersistedState::from_inner(&turn.state.inner.lock().unwrap());
    deep_mismatch_full
        .engram_session_obligations
        .checkpoint_operations = vec![moved.clone()];
    deep_mismatch_full
        .sessions
        .iter_mut()
        .find(|row| row.session.id == turn.session)
        .unwrap()
        .historical_control
        .insert("nestedBesideTheMirror".into(), nested(200));
    reset_test_checkpoint_write_cut_stats();
    let full_err =
        persist_persisted_state_to_sqlite(&writer.path, &deep_mismatch_full).unwrap_err();
    assert!(
        full_err.is::<PersistCheckpointMirrorLedgerMismatch>(),
        "full deep-row mismatch error class: {full_err:#}"
    );
    let full_deep_stats = test_checkpoint_write_cut_stats();
    assert_eq!(full_deep_stats.fast_path_skips, 0);
    assert_eq!(full_deep_stats.full_validations, 1);
    assert_eq!(full_deep_stats.index_builds, 2);
    assert_eq!(full_deep_stats.statements_prepared, 1);
    assert_eq!(full_deep_stats.mirror_decodes, 1);
    assert_eq!(full_deep_stats.digest_checks, 3);
    assert_eq!(full_deep_stats.row_probes, 0);
    assert_eq!(checkpoint_sql_cut(&writer.path), before);
    assert_eq!(
        deep_mismatch_full
            .metadata_capture
            .applied
            .load(std::sync::atomic::Ordering::Acquire),
        0
    );

    // Same deep-row visible mirror mismatch via the delta writer with an active fence.
    {
        let mut inner = turn.state.inner.lock().unwrap();
        inner
            .session_mut(&turn.session)
            .unwrap()
            .engram
            .historical_control
            .insert("nestedBesideTheMirror".into(), nested(200));
        inner.engram_session_obligations.checkpoint_operations = vec![moved];
        enqueue_selected_row(&mut inner, &turn.session);
        turn.state.commit_locked(&mut inner).unwrap();
    }
    let delta = collect_persist_delta_from_shared_state(&writer.inner, writer.watermark);
    let target = selected_row_fence(&turn);
    let clock = turn.state.engram_budget_clock();
    let (fence, waiter) =
        PersistFence::new_with_clock(target, clock.now() + Duration::from_secs(20), clock);
    writer.batch.accept(PersistRequest::Fence(Box::new(fence)));
    reset_test_checkpoint_write_cut_stats();
    let delta_err =
        persist_delta_with_fences(&mut writer.cache, &writer.path, &delta, &mut writer.batch)
            .unwrap_err();
    assert!(
        delta_err.is::<PersistCheckpointMirrorLedgerMismatch>(),
        "delta deep-row mismatch error class: {delta_err:#}"
    );
    let delta_deep_stats = test_checkpoint_write_cut_stats();
    assert_eq!(delta_deep_stats.fast_path_skips, 0);
    assert_eq!(delta_deep_stats.full_validations, 1);
    assert_eq!(delta_deep_stats.ledger_parses, 1);
    assert_eq!(delta_deep_stats.index_builds, 1);
    assert_eq!(delta_deep_stats.statements_prepared, 1);
    assert_eq!(delta_deep_stats.mirror_decodes, 1);
    assert_eq!(delta_deep_stats.digest_checks, 2);
    assert_eq!(delta_deep_stats.row_probes, 0);
    assert!(
        waiter.completion.poll_at(waiter.now()).is_none(),
        "failed delta deep-row write must not advance acknowledgements"
    );
    assert_eq!(checkpoint_sql_cut(&writer.path), before);
    assert_eq!(
        delta
            .metadata
            .metadata_capture
            .applied
            .load(std::sync::atomic::Ordering::Acquire),
        0
    );

    // Non-canonical mirror stays an ordinary (non-LedgerMismatch) refusal on the full writer.
    let mut bad_full = PersistedState::from_inner(&turn.state.inner.lock().unwrap());
    bad_full.engram_session_obligations.checkpoint_operations = vec![operation.clone()];
    bad_full
        .sessions
        .iter_mut()
        .find(|row| row.session.id == turn.session)
        .unwrap()
        .historical_control
        .insert("engramCheckpointOperation".into(), json!({"original": 7}));
    reset_test_checkpoint_write_cut_stats();
    let bad_err = persist_persisted_state_to_sqlite(&writer.path, &bad_full).unwrap_err();
    assert!(
        !bad_err.is::<PersistCheckpointMirrorLedgerMismatch>(),
        "malformed mirror must remain an ordinary error: {bad_err:#}"
    );
    assert_eq!(test_checkpoint_write_cut_stats().fast_path_skips, 0);
    assert_eq!(test_checkpoint_write_cut_stats().full_validations, 1);
    assert_eq!(checkpoint_sql_cut(&writer.path), before);
    turn.assert_no_control();
}

#[test]
fn checkpoint_cut_fallback_preserves_changed_retired_rejected_repeated_and_missing_metadata() {
    let (mut turn, operation) = passive_checkpoint_turn("checkpoint-cut-fallback-edges");
    let sibling = create_test_project_session(&turn.state, Agent::Codex, &turn.project, &turn.root);
    turn.edit(|record| {
        for id in ["body-0", "body-1", "body-2"] {
            push_message_on_record(record, stored_message(id));
        }
    });
    let mut writer = CheckpointDeltaWriter::attach(&mut turn.state);
    let before = checkpoint_sql_cut(&writer.path);

    // 1. Out-of-batch changed and retired ledger owners while only a clean no-mirror sibling writes.
    for (case, next_ops) in [
        ("changed owner", {
            let mut moved = operation.clone();
            accepted_history(&mut moved);
            vec![moved]
        }),
        ("retired owner", Vec::new()),
    ] {
        let delta = {
            let mut inner = turn.state.inner.lock().unwrap();
            inner.session_mut(&sibling).unwrap().session.preview = format!("clean-{case}");
            turn.state.commit_locked(&mut inner).unwrap();
            let mut d = inner.collect_persist_delta(writer.watermark);
            d.changed_sessions.retain(|row| row.session.id == sibling);
            d.metadata.engram_session_obligations.checkpoint_operations = next_ops;
            d
        };
        assert_eq!(delta.changed_sessions.len(), 1);
        assert_eq!(delta.changed_sessions[0].session.id, sibling);
        let clock = turn.state.engram_budget_clock();
        let sibling_target = {
            let inner = turn.state.inner.lock().unwrap();
            let record = &inner.sessions[inner.find_session_index(&sibling).unwrap()];
            PersistFenceTarget::OrdinarySessionRow {
                session_id: sibling.clone(),
                content: ordinary_session_row_persisted_content(
                    &PersistedSessionRecord::from_record(record),
                ),
            }
        };
        let (fence, waiter) = PersistFence::new_with_clock(
            sibling_target,
            clock.now() + Duration::from_secs(20),
            clock,
        );
        writer.batch.accept(PersistRequest::Fence(Box::new(fence)));
        reset_test_checkpoint_write_cut_stats();
        let error =
            persist_delta_with_fences(&mut writer.cache, &writer.path, &delta, &mut writer.batch)
                .unwrap_err();
        assert!(
            error.is::<PersistCheckpointMirrorLedgerMismatch>(),
            "delta {case}: {error:#}"
        );
        let stats = test_checkpoint_write_cut_stats();
        assert_eq!(stats.fast_path_skips, 0, "delta {case}");
        assert_eq!(stats.full_validations, 1, "delta {case}");
        assert_eq!(stats.statements_prepared, 1, "delta {case}");
        assert_eq!(
            stats.row_probes, 1,
            "delta {case} must probe out-of-batch owner"
        );
        assert!(
            waiter.completion.poll_at(waiter.now()).is_none(),
            "delta {case} failure must not acknowledge fence"
        );
        assert_eq!(
            delta
                .metadata
                .metadata_capture
                .applied
                .load(std::sync::atomic::Ordering::Acquire),
            0
        );
        assert_eq!(checkpoint_sql_cut(&writer.path), before);
    }

    // 2. Serialization-rejected row (duplicate message ID) alongside a clean no-mirror sibling
    // triggers fallback (committed_id_collections == 1) on both full and delta writers,
    // and still catches a retired ledger mismatch on the rejected row's preserved SQLite image.
    let mut bad_full = PersistedState::from_inner(&turn.state.inner.lock().unwrap());
    let bad_row = bad_full
        .sessions
        .iter_mut()
        .find(|row| row.session.id == turn.session)
        .unwrap();
    bad_row.session.messages =
        MessageSequence::from(vec![stored_message("dup-id"), stored_message("dup-id")]);
    bad_row.session.message_count = 2;
    bad_row.session.messages_loaded = true;
    bad_row.message_start_index = 0;
    bad_full
        .engram_session_obligations
        .checkpoint_operations
        .clear();
    reset_test_checkpoint_write_cut_stats();
    let rejected_full_err = persist_persisted_state_to_sqlite(&writer.path, &bad_full).unwrap_err();
    assert!(
        rejected_full_err.is::<PersistCheckpointMirrorLedgerMismatch>(),
        "full rejected row with retired ledger: {rejected_full_err:#}"
    );
    let stats = test_checkpoint_write_cut_stats();
    assert_eq!(stats.fast_path_skips, 0);
    assert_eq!(stats.full_validations, 1);
    assert_eq!(stats.committed_id_collections, 1);
    assert_eq!(stats.statements_prepared, 1);
    assert_eq!(stats.row_probes, 1);
    assert_eq!(checkpoint_sql_cut(&writer.path), before);

    // Same serialization-rejected row with unchanged ledger on delta writer:
    // clean sibling persists, rejected row keeps its prior SQLite image, fallback runs.
    let mut delta_with_rejected = {
        let mut inner = turn.state.inner.lock().unwrap();
        inner.session_mut(&sibling).unwrap().session.preview = "clean-sibling-persists".into();
        turn.state.commit_locked(&mut inner).unwrap();
        inner.collect_persist_delta(writer.watermark)
    };
    let mut invalid_owner = PersistedState::from_inner(&turn.state.inner.lock().unwrap())
        .sessions
        .into_iter()
        .find(|row| row.session.id == turn.session)
        .unwrap();
    invalid_owner.session.messages = MessageSequence::from(vec![
        stored_message("dup-delta"),
        stored_message("dup-delta"),
    ]);
    invalid_owner.session.message_count = 2;
    invalid_owner.session.messages_loaded = true;
    invalid_owner.message_start_index = 0;
    delta_with_rejected.changed_sessions.push(invalid_owner);
    reset_test_checkpoint_write_cut_stats();
    let persisted_ids = persist_delta_with_fences(
        &mut writer.cache,
        &writer.path,
        &delta_with_rejected,
        &mut writer.batch,
    )
    .unwrap();
    let stats = test_checkpoint_write_cut_stats();
    assert_eq!(stats.fast_path_skips, 0);
    assert_eq!(stats.full_validations, 1);
    assert_eq!(stats.committed_id_collections, 1);
    assert_eq!(stats.statements_prepared, 1);
    assert!(persisted_ids.iter().any(|id| id == &sibling));
    assert!(!persisted_ids.iter().any(|id| id == &turn.session));
    writer.watermark = delta_with_rejected.watermark;

    // 3. Repeated session IDs with mixed outcomes in the delta writer:
    // first row commits with the older mirror, second row rolls back its savepoint
    // with the newer mirror while the ledger moved to newer -> readback catches the kept row.
    let before_repeated = checkpoint_sql_cut(&writer.path);
    let older_row = PersistedState::from_inner(&turn.state.inner.lock().unwrap())
        .sessions
        .into_iter()
        .find(|row| row.session.id == turn.session)
        .unwrap();
    let mut moved = operation.clone();
    accepted_history(&mut moved);
    let mut rolled_back_row = older_row.clone();
    rolled_back_row.historical_control.insert(
        "engramCheckpointOperation".into(),
        serde_json::to_value(&moved).unwrap(),
    );
    rolled_back_row.session.messages = MessageSequence::from(vec![stored_message("body-0")]);
    rolled_back_row.message_start_index = 2;
    rolled_back_row.session.messages_loaded = false;
    let mut repeated_delta = {
        let mut inner = turn.state.inner.lock().unwrap();
        enqueue_selected_row(&mut inner, &turn.session);
        turn.state.commit_locked(&mut inner).unwrap();
        inner.collect_persist_delta(writer.watermark)
    };
    repeated_delta.changed_sessions = vec![older_row, rolled_back_row];
    repeated_delta
        .metadata
        .engram_session_obligations
        .checkpoint_operations = vec![moved];
    let target = selected_row_fence(&turn);
    let clock = turn.state.engram_budget_clock();
    let (fence, waiter) =
        PersistFence::new_with_clock(target, clock.now() + Duration::from_secs(20), clock);
    writer.batch.accept(PersistRequest::Fence(Box::new(fence)));
    reset_test_checkpoint_write_cut_stats();
    let repeated_err = persist_delta_with_fences(
        &mut writer.cache,
        &writer.path,
        &repeated_delta,
        &mut writer.batch,
    )
    .unwrap_err();
    assert!(
        repeated_err.is::<PersistCheckpointMirrorLedgerMismatch>(),
        "delta repeated IDs with mixed outcomes: {repeated_err:#}"
    );
    let stats = test_checkpoint_write_cut_stats();
    assert_eq!(stats.fast_path_skips, 0);
    assert_eq!(stats.full_validations, 1);
    assert_eq!(stats.committed_id_collections, 1);
    assert_eq!(stats.statements_prepared, 1);
    assert_eq!(stats.row_probes, 1);
    assert!(waiter.completion.poll_at(waiter.now()).is_none());
    assert_eq!(checkpoint_sql_cut(&writer.path), before_repeated);

    // 4. Missing mandatory obligation ledger still fails even on AllCommitted { any_visible_mirror: false }.
    let connection = rusqlite::Connection::open(&writer.path).unwrap();
    let mut missing_metadata = PersistMetadataUnitCache {
        generation: 0,
        fence_index: None,
        fence_metadata_version: None,
        cold_history_index_synced: false,
        units: PersistMetadataUnitSummaries::new(),
        checkpoint_index: None,
        deferred_checkpoint_ledger: None,
        changed_checkpoint_owners: BTreeSet::new(),
        field_totals: BTreeMap::new(),
    };
    reset_test_checkpoint_write_cut_stats();
    let missing_err = validate_sqlite_checkpoint_write_cut_with_writes(
        &connection,
        &mut missing_metadata,
        &[],
        CheckpointWriteCutWrites::AllCommitted {
            any_visible_mirror: false,
        },
    )
    .unwrap_err();
    assert!(
        missing_err
            .to_string()
            .contains("missing mandatory Engram session obligation ledger"),
        "missing metadata error: {missing_err:#}"
    );
    assert_eq!(
        test_checkpoint_write_cut_stats(),
        TestCheckpointWriteCutStats::default()
    );
    turn.assert_no_control();
}

#[test]
fn checkpoint_cut_fast_path_defers_index_digests_on_unchanged_nonempty_ledger() {
    let (mut turn, operation) = passive_checkpoint_turn("checkpoint-cut-retained-ledger-fast-path");
    let sibling = create_test_project_session(&turn.state, Agent::Codex, &turn.project, &turn.root);
    let mut writer = CheckpointDeltaWriter::attach(&mut turn.state);

    let sibling_fence = |state: &AppState, session_id: &str| {
        let inner = state.inner.lock().unwrap();
        let record = &inner.sessions[inner.find_session_index(session_id).unwrap()];
        PersistFenceTarget::OrdinarySessionRow {
            session_id: session_id.to_owned(),
            content: ordinary_session_row_persisted_content(&PersistedSessionRecord::from_record(
                record,
            )),
        }
    };

    // 1. Cold-cache and warm-cache delta writes of a clean no-mirror sibling while a
    // retained checkpoint operation stays unchanged in the ledger: zero index builds
    // and zero digest hashes at both index construction and mirror verification.
    for cold_cache in [true, false] {
        if cold_cache {
            writer.cache.invalidate();
        }
        {
            let mut inner = turn.state.inner.lock().unwrap();
            assert_eq!(
                inner.engram_session_obligations.checkpoint_operations.len(),
                1
            );
            inner.session_mut(&sibling).unwrap().session.preview =
                format!("retained-delta-cold-{cold_cache}");
            turn.state.commit_locked(&mut inner).unwrap();
        }
        let target = sibling_fence(&turn.state, &sibling);
        let clock = turn.state.engram_budget_clock();
        let (fence, waiter) =
            PersistFence::new_with_clock(target, clock.now() + Duration::from_secs(20), clock);
        writer.batch.accept(PersistRequest::Fence(Box::new(fence)));
        reset_test_checkpoint_write_cut_stats();
        writer.write();
        waiter.wait().unwrap();
        assert_eq!(
            test_checkpoint_write_cut_stats(),
            TestCheckpointWriteCutStats {
                fast_path_skips: 1,
                ledger_parses: usize::from(cold_cache),
                ..Default::default()
            },
            "clean delta write with unchanged retained operation (cold_cache={cold_cache}) must not build or hash index"
        );
        let cached = writer.cache.metadata_units.as_ref().unwrap();
        assert!(
            cached.checkpoint_index.is_none(),
            "clean unchanged delta write keeps checkpoint_index deferred"
        );
        assert!(
            cached.deferred_checkpoint_ledger.is_none(),
            "transient parsed ledger must not remain retained in cache"
        );
    }

    // 2. A subsequent warm-cache delta write that retires the retained operation while
    // `checkpoint_index` was deferred still rebuilds the predecessor index from
    // `previous_units`, detects the retired out-of-batch owner, probes SQLite, rolls
    // back with PersistCheckpointMirrorLedgerMismatch, and never advances fences.
    let before_retire = checkpoint_sql_cut(&writer.path);
    let retire_delta = {
        let mut inner = turn.state.inner.lock().unwrap();
        inner.session_mut(&sibling).unwrap().session.preview = "retire-after-deferred".into();
        turn.state.commit_locked(&mut inner).unwrap();
        let mut delta = inner.collect_persist_delta(writer.watermark);
        delta
            .changed_sessions
            .retain(|row| row.session.id == sibling);
        delta
            .metadata
            .engram_session_obligations
            .checkpoint_operations
            .clear();
        delta
    };
    let target = sibling_fence(&turn.state, &sibling);
    let clock = turn.state.engram_budget_clock();
    let (fence, waiter) =
        PersistFence::new_with_clock(target, clock.now() + Duration::from_secs(20), clock);
    writer.batch.accept(PersistRequest::Fence(Box::new(fence)));
    reset_test_checkpoint_write_cut_stats();
    let retire_err = persist_delta_with_fences(
        &mut writer.cache,
        &writer.path,
        &retire_delta,
        &mut writer.batch,
    )
    .unwrap_err();
    assert!(
        retire_err.is::<PersistCheckpointMirrorLedgerMismatch>(),
        "retiring retained operation after deferred clean write must still refuse: {retire_err:#}"
    );
    let retire_stats = test_checkpoint_write_cut_stats();
    assert_eq!(retire_stats.fast_path_skips, 0);
    assert_eq!(retire_stats.full_validations, 1);
    assert_eq!(retire_stats.index_builds, 2);
    assert_eq!(retire_stats.statements_prepared, 1);
    assert_eq!(retire_stats.row_probes, 1);
    assert_eq!(retire_stats.digest_checks, 2);
    assert!(waiter.completion.poll_at(waiter.now()).is_none());
    assert_eq!(checkpoint_sql_cut(&writer.path), before_retire);

    // 3. Delete the historical checkpoint session while retaining its ledger operation:
    // both a full write and a cold-cache delta write over the remaining clean sibling
    // take the fast path with zero index builds and zero digest hashes.
    {
        let mut inner = turn.state.inner.lock().unwrap();
        let index = inner.find_session_index(&turn.session).unwrap();
        inner.remove_session_at(index).unwrap();
        inner.session_mut(&sibling).unwrap().session.preview = "after-owner-deleted-full".into();
        turn.state.commit_locked(&mut inner).unwrap();
        assert_eq!(
            inner.engram_session_obligations.checkpoint_operations.len(),
            1
        );
        reset_test_checkpoint_write_cut_stats();
        persist_locked_state_to_sqlite(&writer.path, &inner).unwrap();
    }
    assert_eq!(
        test_checkpoint_write_cut_stats(),
        TestCheckpointWriteCutStats {
            fast_path_skips: 1,
            ledger_parses: 1,
            ..Default::default()
        },
        "full write with unchanged retained operation and no visible mirrors must skip index digests"
    );

    writer.cache.invalidate();
    {
        let mut inner = turn.state.inner.lock().unwrap();
        inner.session_mut(&sibling).unwrap().session.preview = "after-owner-deleted-delta".into();
        turn.state.commit_locked(&mut inner).unwrap();
    }
    let target = sibling_fence(&turn.state, &sibling);
    let clock = turn.state.engram_budget_clock();
    let (fence, waiter) =
        PersistFence::new_with_clock(target, clock.now() + Duration::from_secs(20), clock);
    writer.batch.accept(PersistRequest::Fence(Box::new(fence)));
    reset_test_checkpoint_write_cut_stats();
    writer.write();
    waiter.wait().unwrap();
    assert_eq!(
        test_checkpoint_write_cut_stats(),
        TestCheckpointWriteCutStats {
            fast_path_skips: 1,
            ledger_parses: 1,
            ..Default::default()
        },
        "cold delta write after deleting mirror owner with retained operation must skip index digests"
    );
    assert!(
        writer
            .cache
            .metadata_units
            .as_ref()
            .unwrap()
            .deferred_checkpoint_ledger
            .is_none(),
        "transient parsed ledger must be cleared after fast-path return"
    );

    // 3b. Changing only ledger `entries` while retaining identical nonempty
    // `checkpointOperations` still skips index building, digest hashing, owner
    // traversal, per-batch maps, statement preparation, and probes on full,
    // cold-delta, and warm-delta no-mirror writes; a visible-mirror write on
    // the same entries-only change falls back once without re-decoding `desired`.
    let make_obligation_entry = |tag: &str| {
        let mut entry = operation.protection.clone();
        entry.id = format!("entries-only-{tag}");
        entry.grant_id = format!("grant-{tag}");
        entry.routing_token = format!("token-{tag}");
        entry.frozen_request["id"] = json!(entry.id);
        entry.frozen_request["request"]["grant_id"] = json!(entry.grant_id);
        entry.frozen_request["request"]["routing_token"] = json!(entry.routing_token);
        entry.frozen_request["request"]["idempotency_key"] = json!(format!("key-{tag}"));
        entry
    };
    {
        let mut inner = turn.state.inner.lock().unwrap();
        inner
            .engram_session_obligations
            .entries
            .push(make_obligation_entry("full"));
        inner.session_mut(&sibling).unwrap().session.preview = "entries-only-full".into();
        turn.state.commit_locked(&mut inner).unwrap();
        reset_test_checkpoint_write_cut_stats();
        persist_locked_state_to_sqlite(&writer.path, &inner).unwrap();
    }
    assert_eq!(
        test_checkpoint_write_cut_stats(),
        TestCheckpointWriteCutStats {
            fast_path_skips: 1,
            ledger_parses: 2,
            ..Default::default()
        },
        "full write changing only ledger entries with identical nonempty checkpointOperations must skip index and digest work"
    );
    let loaded_entries = load_state(writer.path.as_path())
        .unwrap()
        .unwrap()
        .engram_session_obligations
        .entries
        .clone();
    assert_eq!(loaded_entries.len(), 1);
    assert_eq!(loaded_entries[0].id, "entries-only-full");

    for (cold_cache, tag, expected_parses) in
        [(true, "cold-delta", 2usize), (false, "warm-delta", 1usize)]
    {
        if cold_cache {
            writer.cache.invalidate();
        }
        {
            let mut inner = turn.state.inner.lock().unwrap();
            inner
                .engram_session_obligations
                .entries
                .push(make_obligation_entry(tag));
            inner.session_mut(&sibling).unwrap().session.preview = format!("entries-only-{tag}");
            turn.state.commit_locked(&mut inner).unwrap();
        }
        let target = sibling_fence(&turn.state, &sibling);
        let clock = turn.state.engram_budget_clock();
        let (fence, waiter) =
            PersistFence::new_with_clock(target, clock.now() + Duration::from_secs(20), clock);
        writer.batch.accept(PersistRequest::Fence(Box::new(fence)));
        reset_test_checkpoint_write_cut_stats();
        writer.write();
        waiter.wait().unwrap();
        assert_eq!(
            test_checkpoint_write_cut_stats(),
            TestCheckpointWriteCutStats {
                fast_path_skips: 1,
                ledger_parses: expected_parses,
                ..Default::default()
            },
            "delta write (cold_cache={cold_cache}) changing only ledger entries with identical nonempty checkpointOperations must skip index and digest work"
        );
        let cached = writer.cache.metadata_units.as_ref().unwrap();
        assert!(cached.checkpoint_index.is_none());
        assert!(cached.deferred_checkpoint_ledger.is_none());
    }
    let loaded_after_deltas = load_state(writer.path.as_path())
        .unwrap()
        .unwrap()
        .engram_session_obligations
        .entries
        .clone();
    assert_eq!(loaded_after_deltas.len(), 3);

    // 3c. Entries-only ledger change combined with a mismatched visible mirror on
    // a warm deferred cache still falls back once (single parse of desired, single
    // index build), refuses with PersistCheckpointMirrorLedgerMismatch, and rolls back.
    let before_entries_mismatch = checkpoint_sql_cut(&writer.path);
    let mut bad_mirror = passive_checkpoint(&turn.root, &sibling);
    bad_mirror.protection.project_id = turn.project.clone();
    let entries_mismatch_delta = {
        let mut inner = turn.state.inner.lock().unwrap();
        inner.session_mut(&sibling).unwrap().session.preview = "entries-only-mismatch".into();
        turn.state.commit_locked(&mut inner).unwrap();
        let mut delta = inner.collect_persist_delta(writer.watermark);
        *delta.metadata.engram_session_obligations = (*inner.engram_session_obligations).clone();
        delta
            .metadata
            .engram_session_obligations
            .entries
            .push(make_obligation_entry("mismatch"));
        let row = delta
            .changed_sessions
            .iter_mut()
            .find(|row| row.session.id == sibling)
            .unwrap();
        row.historical_control.insert(
            "engramCheckpointOperation".into(),
            serde_json::to_value(&bad_mirror).unwrap(),
        );
        delta
    };
    reset_test_checkpoint_write_cut_stats();
    let mismatch_err = persist_delta_with_fences(
        &mut writer.cache,
        &writer.path,
        &entries_mismatch_delta,
        &mut writer.batch,
    )
    .unwrap_err();
    assert!(
        mismatch_err.is::<PersistCheckpointMirrorLedgerMismatch>(),
        "mismatched visible mirror during entries-only ledger change must still roll back: {mismatch_err:#}"
    );
    let mismatch_stats = test_checkpoint_write_cut_stats();
    assert_eq!(mismatch_stats.fast_path_skips, 0);
    assert_eq!(mismatch_stats.full_validations, 1);
    assert_eq!(mismatch_stats.ledger_parses, 1);
    assert_eq!(mismatch_stats.index_builds, 1);
    assert_eq!(mismatch_stats.digest_checks, 2);
    assert_eq!(checkpoint_sql_cut(&writer.path), before_entries_mismatch);

    // 4. Unchanged malformed ledger on a cold cache preserves exact ledger validation errors.
    let mut malformed = metadata_value_to_units(json!({
        "engramSessionObligations": EngramSessionObligationLedger {
            schema_version: 1,
            entries: Vec::new(),
            checkpoint_operations: vec![operation],
        }
    }))
    .unwrap();
    malformed.remove(&(
        "engramSessionObligations".to_owned(),
        "/checkpointOperations".to_owned(),
    ));
    assert!(
        checkpoint_write_cut_index_with_previous(&malformed, &malformed, None, false).is_err(),
        "cold unchanged malformed ledger must still fail validation"
    );
    let connection = rusqlite::Connection::open(&writer.path).unwrap();
    let ledger = turn
        .state
        .inner
        .lock()
        .unwrap()
        .engram_session_obligations
        .clone();
    validate_sqlite_checkpoint_mirrors(&connection, &ledger).unwrap();
}
