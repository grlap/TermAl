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
        let metadata = PersistMetadataUnitCache {
            generation: 0,
            checkpoint_index: checkpoint_index_from_units(&units).unwrap(),
            field_totals: compute_metadata_unit_field_totals(&units),
            units,
            changed_checkpoint_owners: match route {
                Route::LedgerOwner => BTreeSet::from([self.row_id.clone()]),
                _ => BTreeSet::new(),
            },
        };
        TEST_CHECKPOINT_WRITE_CUT_WORK.with(|work| work.set((0, 0)));
        let (verdict, refusal) = match validate_sqlite_checkpoint_write_cut(
            &transaction,
            &metadata,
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
    TEST_CHECKPOINT_WRITE_CUT_WORK.with(|work| work.set((0, 0)));
    let error =
        persist_delta_with_fences(&mut writer.cache, &writer.path, &delta, &mut writer.batch)
            .unwrap_err();
    // Only the store knows the row the rollback kept. Judged from memory, the
    // newer mirror would agree with the newer ledger and the cut would pass.
    assert!(
        error.is::<PersistCheckpointMirrorLedgerMismatch>(),
        "the kept row's older mirror meets the newer ledger: {error:#}"
    );
    assert_eq!(
        TEST_CHECKPOINT_WRITE_CUT_WORK.with(|work| work.get()).1,
        1,
        "the rolled-back row is read back"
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
