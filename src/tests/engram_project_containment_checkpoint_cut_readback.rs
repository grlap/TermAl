//! The write cut checks a row it has just written from memory and reads every
//! other owner back from the store. Both routes judge a mirror the same way.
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
    /// Serialized twice under one id.
    WrittenTwice,
}

const ROUTES: [Route; 4] = [
    Route::Committed,
    Route::RolledBack,
    Route::LedgerOwner,
    Route::WrittenTwice,
];

#[derive(Debug, PartialEq)]
enum Verdict {
    Coherent,
    /// Retried by the next coherent collection.
    LedgerMismatch,
    Unprotected,
    Malformed,
}

struct CutRow {
    turn: OrdinaryRoot,
    operation: EngramCheckpointOperation,
    /// The id the row is stored under; the checkpoint always names the turn's
    /// own session.
    row_id: String,
    mirror: Option<Value>,
    ledger: Vec<EngramCheckpointOperation>,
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
        }
    }

    fn serialized(&self) -> SerializedPersistedSession {
        let mut record = self.turn.record(PersistedSessionRecord::from_record);
        record.session.id = self.row_id.clone();
        match &self.mirror {
            Some(mirror) => record
                .historical_control
                .insert("engramCheckpointOperation".into(), mirror.clone()),
            None => record
                .historical_control
                .remove("engramCheckpointOperation"),
        };
        serialize_persisted_session(&record).unwrap()
    }

    /// The verdict by `route`, and how many rows the cut read back for it.
    fn cut(&self, route: Route) -> (Verdict, usize) {
        let mut connection =
            rusqlite::Connection::open(self.turn.state.persistence_path.as_path()).unwrap();
        // Left uncommitted: the cut runs inside the writing transaction.
        let transaction = connection.transaction().unwrap();
        let row = self.serialized();
        write_serialized_persisted_session(&transaction, &row).unwrap();
        let ledger = metadata_value_to_units(json!({"engramSessionObligations":
        EngramSessionObligationLedger {
            schema_version: 1,
            entries: Vec::new(),
            checkpoint_operations: self.ledger.clone(),
        }}))
        .unwrap();
        let sessions = match route {
            Route::Committed | Route::RolledBack => vec![row],
            Route::LedgerOwner => Vec::new(),
            Route::WrittenTwice => vec![row, self.serialized()],
        };
        let committed = match route {
            Route::Committed | Route::WrittenTwice => HashSet::from([self.row_id.as_str()]),
            Route::RolledBack | Route::LedgerOwner => HashSet::new(),
        };
        let metadata = PersistMetadataUnitCache {
            generation: 0,
            checkpoint_index: checkpoint_index_from_units(&ledger).unwrap(),
            units: ledger,
            changed_checkpoint_owners: match route {
                Route::LedgerOwner => BTreeSet::from([self.row_id.clone()]),
                _ => BTreeSet::new(),
            },
        };
        TEST_CHECKPOINT_WRITE_CUT_WORK.with(|work| work.set((0, 0)));
        let verdict = match validate_sqlite_checkpoint_write_cut(
            &transaction,
            &metadata,
            &sessions,
            &committed,
        ) {
            Ok(()) => Verdict::Coherent,
            Err(error) if error.is::<PersistCheckpointMirrorLedgerMismatch>() => {
                Verdict::LedgerMismatch
            }
            Err(error) => {
                let detail = error.to_string();
                if detail.contains("lacks its exact metadata protection") {
                    Verdict::Unprotected
                } else if detail.contains("does not match the current metadata shape") {
                    Verdict::Malformed
                } else {
                    panic!("unexpected cut refusal: {detail}")
                }
            }
        };
        (
            verdict,
            TEST_CHECKPOINT_WRITE_CUT_WORK.with(|work| work.get()).1,
        )
    }

    fn assert_every_route(&self, expected: Verdict, case: &str) {
        for route in ROUTES {
            let (verdict, readbacks) = self.cut(route);
            assert_eq!(verdict, expected, "{case} by {route:?}");
            assert_eq!(
                readbacks,
                usize::from(route != Route::Committed),
                "{case} by {route:?}: only a row this transaction wrote once is not read back"
            );
        }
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
    row.assert_every_route(Verdict::Unprotected, "a mirror stored on another session");
    row.row_id = row.turn.session.clone();

    let mut unrecorded = canonical.clone();
    unrecorded["unrecordedField"] = json!(true);
    row.mirror = Some(unrecorded);
    row.assert_every_route(
        Verdict::Malformed,
        "a mirror with a field outside its shape",
    );

    let mut omitted = canonical;
    omitted["original"]
        .as_object_mut()
        .unwrap()
        .remove("checkpointOwnerGeneration")
        .unwrap();
    row.mirror = Some(omitted);
    row.assert_every_route(Verdict::Malformed, "a mirror that is not in canonical form");

    row.mirror = Some(json!({"original": 7}));
    row.assert_every_route(Verdict::Malformed, "a mirror of the wrong shape");
    row.turn.assert_no_control();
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
