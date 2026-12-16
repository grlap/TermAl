//! Content-fence persistence contracts on a connected receiver and temp SQLite.
//! New coverage beside persist.rs; no delegation admission, HTTP, or provider
//! fixtures live here. The worker steps are driven explicitly, never by sleeps.

use super::*;

#[path = "persist_metadata_units.rs"]
pub(super) mod metadata_units;

#[path = "test_run_registration_fence.rs"]
mod test_run_registration;

#[path = "durability_pending_registration.rs"]
mod durability_pending_registration;

#[path = "persist_fence_checkpoint_race.rs"]
mod checkpoint_race;

#[path = "engram_import_reconciliation_persist.rs"]
mod import_reconciliation;

#[path = "persist_transcript_conflict.rs"]
mod transcript_conflict;

struct FenceFixture {
    cache: SqlitePersistConnectionCache,
    root: TestTempRoot,
    inner: Arc<StateMutex<StateInner>>,
    tx: mpsc::Sender<PersistRequest>,
    rx: mpsc::Receiver<PersistRequest>,
    batch: PersistFenceBatch,
}

impl FenceFixture {
    fn app_state(&self) -> AppState {
        let mut state = test_app_state();
        // Bind the store before any helper can synchronously commit a session
        // or project. A source predecessor belongs to exactly that store.
        state.persistence_path = Arc::new(self.root.path().join("termal.sqlite"));
        state
    }

    fn new() -> Self {
        Self::new_with_encoding("UTF-8")
    }

    fn new_with_encoding(encoding: &str) -> Self {
        let (tx, rx) = mpsc::channel();
        let root = TestTempRoot::create("persist-fence");
        let path = root.path().join("termal.sqlite");
        let connection = open_sqlite_state_connection_unconfigured(&path).unwrap();
        connection
            .pragma_update(None, "encoding", encoding)
            .unwrap();
        // Keep the chosen connection through schema creation: an encoding
        // selected on a still-empty database does not survive its last close.
        ensure_sqlite_state_schema_for_load_path(&connection, &path).unwrap();
        let actual: String = connection
            .pragma_query_value(None, "encoding", |row| row.get(0))
            .unwrap();
        assert_eq!(actual, encoding);
        let inner = StateInner::new();
        inner.metadata_predecessor.store(
            metadata_unit_generation(&connection).unwrap(),
            std::sync::atomic::Ordering::Release,
        );
        let cache =
            SqlitePersistConnectionCache::from_validated_connection(Some((path, connection)));
        Self {
            cache,
            root,
            inner: Arc::new(StateMutex::new(inner)),
            tx,
            rx,
            batch: PersistFenceBatch::default(),
        }
    }

    fn wait_record(&self, id: &str) -> DelegationWaitRecord {
        let record = DelegationWaitRecord {
            id: id.to_owned(),
            parent_session_id: "parent".to_owned(),
            delegation_ids: vec!["child-delegation".to_owned()],
            mode: DelegationWaitMode::All,
            created_at: stamp_now(),
            title: None,
        };
        self.inner
            .lock()
            .unwrap()
            .delegation_waits
            .push(record.clone());
        record
    }

    fn enqueue(&self, target: PersistFenceTarget) -> PersistFenceWaiter {
        let (fence, waiter) = PersistFence::new(
            target,
            std::time::Instant::now() + phase_sync::DEADLOCK_GUARD,
        );
        assert!(self.tx.send(PersistRequest::Fence(Box::new(fence))).is_ok());
        waiter
    }

    fn receive(&mut self, retry: bool) -> PersistWorkerWaitOutcome {
        PersistWorkerRetryState {
            retry_after_failure: retry,
            retry_delay: phase_sync::DEADLOCK_GUARD,
            ..PersistWorkerRetryState::default()
        }
        .wait_for_next_tick(&self.rx, &mut self.batch)
    }

    fn collect(&self) -> PersistDelta {
        collect_persist_delta_from_shared_state(&self.inner, 0)
    }

    fn write(&mut self, delta: &PersistDelta) -> Result<Vec<String>> {
        persist_delta_with_fences(
            &mut self.cache,
            &self.root.path().join("termal.sqlite"),
            delta,
            &mut self.batch,
        )
    }
}

fn poll(waiter: &PersistFenceWaiter) -> Option<PersistFenceResult> {
    waiter.completion.poll_at(std::time::Instant::now())
}

// The production serializer writes the transcript separately and clears the
// metadata's messages. The recovery keys are historical control data that an
// earlier build saved; they load as raw data and take part in no proof.
fn historical_row_fixture() -> (FenceFixture, String, Value, Value, PersistDelta) {
    let mut fixture = FenceFixture::new();
    let id = {
        let mut inner = fixture.inner.lock().unwrap();
        inner
            .create_session(
                Agent::Codex,
                None,
                fixture.root.path().to_string_lossy().into_owned(),
                None,
                None,
            )
            .session
            .id
    };
    let messages = {
        let mut inner = fixture.inner.lock().unwrap();
        let index = inner.find_session_index(&id).unwrap();
        let record = inner.session_mut_by_index(index).unwrap();
        queue_prompt_on_record(
            record,
            PendingPrompt {
                id: "head".to_owned(),
                timestamp: "2026-10-01T01:02:03Z".to_owned(),
                text: "first\nżółw 🐢".to_owned(),
                expanded_text: None,
                attachments: Vec::new(),
                source: None,
                engram_interrupted: false,
                is_engram_retained: false,
            },
            Vec::new(),
        );
        record.session.messages = (0..130)
            .map(|position| Message::Text {
                attachments: Vec::new(),
                id: if position == 0 {
                    "cancel".to_owned()
                } else {
                    format!("after-cancel-{position}")
                },
                timestamp: "2026-10-01T01:02:03Z".to_owned(),
                author: Author::Assistant,
                text: if position == 0 {
                    "entire first line\nsecond line\nżółw 🐢".to_owned()
                } else {
                    format!("later message {position}")
                },
                expanded_text: None,
                source: None,
            })
            .collect();
        record.session.message_count = 130;
        record.session.messages_loaded = true;
        record.message_start_index = 0;
        record.message_positions = build_message_positions(&record.session.messages);
        json!(record.session.messages)
    };
    let delta = fixture.collect();
    fixture.write(&delta).unwrap();
    let connection = fixture.cache.connection.as_ref().unwrap();
    let encoded: String = connection
        .query_row(
            "SELECT value_json FROM sessions WHERE id = ?1",
            [&id],
            |row| row.get(0),
        )
        .unwrap();
    let mut row: Value = serde_json::from_str(&encoded).unwrap();
    assert_eq!(row["queuedPrompts"].as_array().unwrap().len(), 1);
    assert_eq!(row["queuedPrompts"][0]["source"], json!("user"));
    assert_eq!(
        row["queuedPrompts"][0]["pending_prompt"]["text"],
        json!("first\nżółw 🐢")
    );
    row["engramBeginRecovery"] = json!({"operation":"original", "revision":41});
    row["engramBeginRecoveryAudit"] = json!([{"decision":"unknown"}]);
    assert_eq!(
        row["session"]["messages"],
        json!([]),
        "real serializer clears metadata transcript"
    );
    row["engramDispatchGeneration"] = json!(97);
    row["engramUncertainGrantId"] = json!("original-grant");
    row["engramBeginCancelAudit"] = json!({"decision":"operator_cancelled"});
    row["engramBeginRecoveryFormat"] = json!(true);
    row["engramBeginOperationId"] = json!("original");
    row["engramBeginCancelCapture"] = json!({"originalHead":"head"});
    connection
        .execute(
            "UPDATE sessions SET value_json = ?1 WHERE id = ?2",
            rusqlite::params![serde_json::to_string(&row).unwrap(), &id],
        )
        .unwrap();
    let empty = collect_persist_delta_from_shared_state(&fixture.inner, delta.watermark);
    assert!(empty.changed_sessions.is_empty());
    (fixture, id, row, messages, empty)
}

/// The ordinary own-row image of a stored session row: its queue, deliveries,
/// holds and choices. Historical control keys in the row are not part of it.
fn ordinary_row_image(row: &Value) -> Value {
    let record: PersistedSessionRecord = serde_json::from_value(row.clone()).unwrap();
    ordinary_session_row_persisted_content(&record)
}

// The begin-recovery image fence, which also proved the transcript, was
// removed with turn gating. The own-row fence proves the session row's
// ordinary content on the writer connection; transcript rows are not part of
// it, so a full transcript is neither required nor able to fake its proof.
#[test]
fn own_row_fence_proof_is_independent_of_the_transcript() {
    let (fixture, id, row, _messages, _) = historical_row_fixture();
    let connection = fixture.cache.connection.as_ref().unwrap();
    let mut resident: PersistedSessionRecord = serde_json::from_value(row.clone()).unwrap();
    load_persisted_session_tail(
        connection,
        &fixture.root.path().join("termal.sqlite"),
        &mut resident,
    )
    .unwrap();
    assert_eq!(resident.session.messages.len(), 64);
    assert!(
        !resident
            .session
            .messages
            .iter()
            .any(|message| message.id() == "cancel")
    );
    let target = PersistFenceTarget::OrdinarySessionRow {
        session_id: id.clone(),
        content: ordinary_row_image(&row),
    };
    assert!(
        target.is_already_durable(connection).unwrap(),
        "the committed row ACKs despite an empty metadata transcript and a resident tail without the old message"
    );
    connection
        .execute(
            "DELETE FROM messages WHERE session_id = ?1 AND message_id = 'cancel'",
            [&id],
        )
        .unwrap();
    assert!(
        target.is_already_durable(connection).unwrap(),
        "transcript rows are not part of the own-row proof"
    );
}

#[test]
fn own_row_fence_requires_every_ordinary_component_on_the_same_writer_connection() {
    let (mut fixture, id, row, _messages, empty) = historical_row_fixture();
    // Every ordinary component of the row image must match; a historical
    // control key is raw data and cannot hold or grant the acknowledgement.
    for (pointer, value, ordinary) in [
        (
            "/queuedPrompts/0/pending_prompt/text",
            json!("different queued intent"),
            true,
        ),
        (
            "/humanQueueChoices",
            json!({"head": {"different": true}}),
            true,
        ),
        ("/engramBeginRecovery", json!({"different": true}), false),
        (
            "/engramBeginRecoveryAudit",
            json!({"different": true}),
            false,
        ),
        (
            "/engramDispatchGeneration",
            json!({"different": true}),
            false,
        ),
        ("/engramUncertainGrantId", json!({"different": true}), false),
        ("/engramBeginCancelAudit", json!({"different": true}), false),
        (
            "/engramBeginRecoveryFormat",
            json!({"different": true}),
            false,
        ),
        ("/engramBeginOperationId", json!({"different": true}), false),
        (
            "/engramBeginCancelCapture",
            json!({"different": true}),
            false,
        ),
    ] {
        let waiter = fixture.enqueue(PersistFenceTarget::OrdinarySessionRow {
            session_id: id.clone(),
            content: ordinary_row_image(&row),
        });
        fixture.receive(false);
        let mut changed = row.clone();
        match changed.pointer_mut(pointer) {
            Some(slot) => *slot = value,
            None => {
                let key = pointer.trim_start_matches('/');
                changed
                    .as_object_mut()
                    .unwrap()
                    .insert(key.to_owned(), value);
            }
        }
        fixture
            .cache
            .connection
            .as_ref()
            .unwrap()
            .execute(
                "UPDATE sessions SET value_json = ?1 WHERE id = ?2",
                rusqlite::params![serde_json::to_string(&changed).unwrap(), &id],
            )
            .unwrap();
        fixture.write(&empty).unwrap();
        if ordinary {
            assert_eq!(poll(&waiter), None, "partial image must not ACK: {pointer}");
            assert!(fixture.batch.has_pending());
        } else {
            assert_eq!(
                poll(&waiter),
                Some(Ok(())),
                "historical control data does not take part in the proof: {pointer}"
            );
        }
        fixture
            .cache
            .connection
            .as_ref()
            .unwrap()
            .execute(
                "UPDATE sessions SET value_json = ?1 WHERE id = ?2",
                rusqlite::params![serde_json::to_string(&row).unwrap(), &id],
            )
            .unwrap();
        fixture.write(&empty).unwrap();
        assert_eq!(
            poll(&waiter),
            Some(Ok(())),
            "exact image must ACK: {pointer}"
        );
    }
}

#[test]
fn own_row_fence_is_neither_blocked_nor_faked_by_a_corrupt_transcript() {
    let (mut fixture, id, row, _messages, empty) = historical_row_fixture();
    fixture.cache.connection.as_ref().unwrap().execute(
        "UPDATE messages SET value_json = '{invalid-json' WHERE session_id = ?1 AND message_id = 'cancel'", [&id]
    ).unwrap();
    let waiter = fixture.enqueue(PersistFenceTarget::OrdinarySessionRow {
        session_id: id,
        content: ordinary_row_image(&row),
    });
    fixture.receive(false);
    fixture.write(&empty).unwrap();
    // A corrupt transcript row neither blocks nor fakes the row's own proof;
    // a corrupt session row is a read-back failure (below).
    assert_eq!(poll(&waiter), Some(Ok(())));
}

#[test]
fn own_row_fence_without_durable_proof_remains_unknown_until_budget_expiry() {
    let (mut fixture, id, row, _messages, empty) = historical_row_fixture();
    let waiter = fixture.enqueue(PersistFenceTarget::OrdinarySessionRow {
        session_id: id.clone(),
        content: ordinary_row_image(&row),
    });
    fixture.receive(false);
    fixture.batch.finish_write(&empty, &Ok(vec![]), None);
    assert_eq!(
        poll(&waiter),
        None,
        "successful SQL without readback is insufficient"
    );
    fixture
        .cache
        .connection
        .as_ref()
        .unwrap()
        .execute("DELETE FROM sessions WHERE id = ?1", [&id])
        .unwrap();
    fixture.write(&empty).unwrap();
    assert_eq!(poll(&waiter), None, "absent row cannot ACK");
    assert_eq!(
        waiter.completion.poll_at(waiter.completion.deadline),
        Some(Err(PersistFenceError::Deadline))
    );
    fixture.batch.expire_resolved();
    assert!(!fixture.batch.has_pending());
    assert_eq!(waiter.wait(), Err(PersistFenceError::Deadline));
}

#[test]
fn own_row_fence_reports_readback_corruption_and_actual_sql_failure() {
    let (mut fixture, id, row, _messages, empty) = historical_row_fixture();
    let target = PersistFenceTarget::OrdinarySessionRow {
        session_id: id.clone(),
        content: ordinary_row_image(&row),
    };
    let waiter = fixture.enqueue(target.clone());
    fixture.receive(false);
    fixture
        .cache
        .connection
        .as_ref()
        .unwrap()
        .execute(
            "UPDATE sessions SET value_json = ?1 WHERE id = ?2",
            ["{invalid-json", id.as_str()],
        )
        .unwrap();
    // The metadata commit succeeds, but the target's readback cannot prove it.
    fixture.write(&empty).unwrap();
    assert!(matches!(
        poll(&waiter),
        Some(Err(PersistFenceError::WriteFailed(_)))
    ));

    fixture
        .cache
        .connection
        .as_ref()
        .unwrap()
        .execute(
            "UPDATE sessions SET value_json = ?1 WHERE id = ?2",
            rusqlite::params![serde_json::to_string(&row).unwrap(), &id],
        )
        .unwrap();
    fixture
        .cache
        .connection
        .as_ref()
        .unwrap()
        .execute_batch(
            "CREATE TRIGGER fail_recovery_metadata_write BEFORE INSERT ON state_metadata_units
         BEGIN SELECT RAISE(ABORT, 'recovery-write-failure'); END;",
        )
        .unwrap();
    let waiter = fixture.enqueue(target);
    fixture.receive(false);
    fixture.wait_record("recovery-write-trigger");
    let empty = collect_persist_delta_from_shared_state(&fixture.inner, empty.watermark);
    let error = fixture.write(&empty).unwrap_err();
    assert!(format!("{error:#}").contains("recovery-write-failure"));
    assert_eq!(
        poll(&waiter),
        Some(Err(PersistFenceError::WriteFailed(format!("{error:#}"))))
    );
}

// The source-observation gate, its admission image and the finalization
// mirror were removed with turn gating. What remains is the coupled proof of
// a retained sighting history (metadata) and the session's own observation
// content (its row), both committed on the same writer connection.
#[test]
fn source_observation_fence_requires_the_exact_history_and_observation_after_restart() {
    let mut fixture = FenceFixture::new();
    let (owner, session_id, session_content) = {
        let mut inner = fixture.inner.lock().unwrap();
        let created = inner.create_session(
            Agent::Codex,
            None,
            fixture.root.path().to_string_lossy().into_owned(),
            None,
            None,
        );
        let session_id = created.session.id.clone();
        let index = inner.find_session_index(&session_id).unwrap();
        let record = inner.session_mut_by_index(index).unwrap();
        record.active_turn_generation = 1;
        record.engram.unadmitted_active_turn = Some(EngramRuntimeObservedTurn::started(
            "held-head".to_owned(),
            record.active_turn_generation,
        ));
        let session_content =
            engram_observation_persisted_content(&PersistedSessionRecord::from_record(record));
        // A sighting history an earlier build saved: raw data, kept exactly.
        let owner: EngramSourceSightingOwner = serde_json::from_value(json!({
            "scope": {
                "workspace_id": fixture.root.path().to_string_lossy(),
                "work_id": "work",
                "run_id": "run",
                "claim_id": "claim",
                "source_root_generation": 1,
                "source_root_state": "named",
            },
            "version": 1,
            "latest": { "basis": { "source_revision": "content-v1:measured" } },
            "pending_close": null,
            "observations": [{
                "id": "original-observation",
                "session_id": session_id,
                "prompt_id": "held-head",
                "phase": { "phase": "prepared", "request": {
                    "operation": "execution_observe", "idempotency_key": "original-key",
                } },
            }],
        }))
        .unwrap();
        inner.engram_source_sightings.push(owner.clone());
        (owner, session_id, session_content)
    };
    let target = PersistFenceTarget::EngramSourceObservation {
        owner: Box::new(owner.clone()),
        session_id: session_id.clone(),
        session_content: session_content.clone(),
    };
    let matching = fixture.enqueue(target.clone());
    let mut later_owner = serde_json::to_value(&owner).unwrap();
    later_owner["version"] = json!(2);
    let later_owner: EngramSourceSightingOwner = serde_json::from_value(later_owner).unwrap();
    let different_owner = fixture.enqueue(PersistFenceTarget::EngramSourceObservation {
        owner: Box::new(later_owner.clone()),
        session_id: session_id.clone(),
        session_content: session_content.clone(),
    });
    let mut later_content = session_content.clone();
    later_content["activeTurn"]["generation"] = json!(2);
    let different_content = fixture.enqueue(PersistFenceTarget::EngramSourceObservation {
        owner: Box::new(owner.clone()),
        session_id: session_id.clone(),
        session_content: later_content,
    });
    let history = fixture.enqueue(PersistFenceTarget::EngramSourceSightingHistory(Box::new(
        owner.clone(),
    )));
    let wrong_history = fixture.enqueue(PersistFenceTarget::EngramSourceSightingHistory(Box::new(
        later_owner,
    )));
    fixture.receive(false);
    assert!(!fixture.batch.drain(&fixture.rx, false));
    assert_eq!(
        fixture.batch.pending.len(),
        5,
        "exercise every queued target in the same actual writer batch"
    );
    let delta = fixture.collect();
    assert!(!target.is_in_delta(&delta));
    assert_eq!(
        poll(&matching),
        None,
        "an in-memory intent is not an acknowledgement"
    );
    fixture.write(&delta).unwrap();
    assert_eq!(poll(&matching), Some(Ok(())));
    assert_eq!(poll(&history), Some(Ok(())));
    assert_eq!(
        poll(&wrong_history),
        None,
        "only the exact committed history proves itself"
    );
    assert_eq!(
        poll(&different_owner),
        None,
        "an older committed owner cannot ACK a successor"
    );
    assert_eq!(
        poll(&different_content),
        None,
        "matching history alone cannot ACK another session observation"
    );
    let restored = load_state(&fixture.root.path().join("termal.sqlite"))
        .unwrap()
        .unwrap();
    assert_eq!(restored.engram_source_sightings, vec![owner]);
    let restored_session = &restored.sessions[0];
    assert!(
        restored_session.engram.unadmitted_active_turn.is_none(),
        "persisted observation content is not a live trace after restart"
    );
    assert!(
        serde_json::to_string(&restored_session.session.messages)
            .unwrap()
            .contains("was not reported to Engram because the host restarted"),
        "the restored trace is archived in the recovery notice, never resumed"
    );
    let persisted = PersistedState::from_inner(&restored);
    let mut old_metadata = serde_json::to_value(persisted.metadata_only()).unwrap();
    old_metadata
        .as_object_mut()
        .unwrap()
        .remove("engramSourceSightings");
    let old: PersistedState = serde_json::from_value(old_metadata).unwrap();
    assert!(
        old.engram_source_sightings.is_empty(),
        "absent persisted measurements stay absent"
    );
    fixture.batch.fail(PersistFenceError::Shutdown);
}

#[test]
fn source_sighting_fence_cost_is_independent_of_unrelated_history() {
    let mut fixture = FenceFixture::new();
    let owner = EngramSourceSightingOwner(json!({"scope": "target", "version": 1}));
    let unrelated = EngramSourceSightingOwner(json!({"scope": "other", "version": 1}));
    let (session_id, session_content) = {
        let mut inner = fixture.inner.lock().unwrap();
        inner
            .engram_source_sightings
            .extend([owner.clone(), unrelated]);
        let session = inner.create_session(
            Agent::Codex,
            None,
            fixture.root.path().to_string_lossy().into_owned(),
            None,
            None,
        );
        let session_content =
            engram_observation_persisted_content(&PersistedSessionRecord::from_record(&session));
        (session.session.id, session_content)
    };
    fixture.write(&fixture.collect()).unwrap();

    let sighting = PersistFenceTarget::EngramSourceSightingHistory(Box::new(owner.clone()));
    let observation = PersistFenceTarget::EngramSourceObservation {
        owner: Box::new(owner),
        session_id,
        session_content,
    };
    let before_sighting = measure_fence_acknowledgement(&mut fixture, &sighting);
    let before_observation = measure_fence_acknowledgement(&mut fixture, &observation);
    fixture
        .inner
        .lock()
        .unwrap()
        .engram_source_sightings
        .push(EngramSourceSightingOwner(
            json!({"scope": "another", "version": 1}),
        ));
    fixture.write(&fixture.collect()).unwrap();
    let after_sighting = measure_fence_acknowledgement(&mut fixture, &sighting);
    let after_observation = measure_fence_acknowledgement(&mut fixture, &observation);
    assert_same_metadata_read_work("sighting", before_sighting, after_sighting);
    assert_same_metadata_read_work("source observation", before_observation, after_observation);

    // Another connection can commit between the writer's commit and its
    // readback. A saved ordinal must not prove the former content or absence
    // in that new snapshot, even when the metadata generation is unchanged.
    let replaced = EngramSourceSightingOwner(json!({"scope": "target", "version": 2}));
    let replacement_json = serde_json::to_string(&replaced.0).unwrap();
    let path = fixture.root.path().join("termal.sqlite");
    crate::persist::PERSIST_MESSAGE_COMMIT_HOOK.with(|hook| {
        hook.replace(Some(Box::new(move || {
            let foreign = open_sqlite_state_connection_unconfigured(&path).unwrap();
            assert_eq!(
                foreign
                    .execute(
                        "UPDATE state_metadata_units SET value_json=?1
                     WHERE field_name='engramSourceSightings' AND item_key='/00000000000000000000'",
                        [replacement_json],
                    )
                    .unwrap(),
                1
            );
        })));
    });
    let old = fixture.enqueue(sighting);
    let new = PersistFenceTarget::EngramSourceSightingHistory(Box::new(replaced));
    let found = fixture.enqueue(new.clone());
    fixture.receive(false);
    assert!(!fixture.batch.drain(&fixture.rx, false));
    fixture.write(&fixture.collect()).unwrap();
    assert_eq!(poll(&old), None);
    assert_eq!(poll(&found), Some(Ok(())));
    fixture.batch.fail(PersistFenceError::Shutdown);

    let revalidated = measure_fence_acknowledgement(&mut fixture, &new);
    eprintln!("after a foreign commit, including cold validation: {revalidated:?}");
    assert!(revalidated.rows_decoded > after_sighting.rows_decoded);
    assert!(revalidated.vm_steps > after_sighting.vm_steps);
    let warm = measure_fence_acknowledgement(&mut fixture, &new);
    assert_same_metadata_read_work("sighting after revalidation", after_sighting, warm);
}

// The admission fence was removed with turn gating; the ordinary own-row
// fence keeps the same exact-content proof for the session's queue.
#[test]
fn own_row_fence_requires_exact_committed_session_content() {
    let mut fixture = FenceFixture::new();
    let (session_id, content) = {
        let mut inner = fixture.inner.lock().expect("state mutex poisoned");
        let created = inner.create_session(
            Agent::Codex,
            None,
            fixture.root.path().to_string_lossy().into_owned(),
            None,
            None,
        );
        let index = inner.find_session_index(&created.session.id).unwrap();
        let record = inner.session_mut_by_index(index).unwrap();
        queue_prompt_on_record(
            record,
            PendingPrompt {
                id: "exact-head".to_owned(),
                timestamp: stamp_now(),
                text: "exact queued intent".to_owned(),
                expanded_text: None,
                attachments: Vec::new(),
                source: None,
                engram_interrupted: false,
                is_engram_retained: false,
            },
            Vec::new(),
        );
        (
            record.session.id.clone(),
            ordinary_session_row_persisted_content(&PersistedSessionRecord::from_record(record)),
        )
    };
    let target = PersistFenceTarget::OrdinarySessionRow {
        session_id: session_id.clone(),
        content: content.clone(),
    };
    let waiter = fixture.enqueue(target.clone());
    fixture.receive(false);
    let delta = fixture.collect();
    assert!(
        !target.is_in_delta(&delta),
        "an in-memory row is not a durable receipt"
    );
    assert_eq!(poll(&waiter), None);
    fixture.write(&delta).unwrap();
    assert_eq!(poll(&waiter), Some(Ok(())));
    let mut changed = content;
    changed["choices"] = json!({"exact-head": {"different": true}});
    let mismatch = fixture.enqueue(PersistFenceTarget::OrdinarySessionRow {
        session_id,
        content: changed,
    });
    fixture.receive(false);
    fixture.write(&fixture.collect()).unwrap();
    assert_eq!(
        poll(&mismatch),
        None,
        "row existence or other queue content cannot acknowledge the row"
    );
    fixture.batch.fail(PersistFenceError::Shutdown);
}

#[test]
fn held_fence_keeps_the_state_lock_free_and_completes_only_after_sql_write() {
    let mut fixture = FenceFixture::new();
    let expected = fixture.wait_record("held");
    let waiter = fixture.enqueue(PersistFenceTarget::WaitRegistration(expected));
    assert_eq!(fixture.receive(false), PersistWorkerWaitOutcome::Process);
    assert_eq!(poll(&waiter), None);
    // The actual waiter runs on another thread while this thread takes the
    // state lock and commits. Scoped join plus the fence deadline bounds unwind.
    std::thread::scope(|scope| {
        let (entered_tx, entered_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();
        let handle = scope.spawn(move || {
            entered_tx.send(()).unwrap();
            done_tx.send(waiter.wait()).unwrap();
        });
        phase_sync::receive(&entered_rx, "fence waiter entered");
        fixture.inner.lock().unwrap().revision += 1;
        assert!(matches!(done_rx.try_recv(), Err(mpsc::TryRecvError::Empty)));
        let delta = fixture.collect();
        fixture.write(&delta).unwrap();
        // Assert before a blocking receive so an absent ack fails immediately;
        // dropping the batch releases the waiter even on the RED path.
        let proof = fixture
            .batch
            .pending
            .first()
            .map(|fence| fence.completion.poll_at(std::time::Instant::now()));
        fixture.batch.fail(PersistFenceError::WorkerStopped);
        let result = phase_sync::receive(&done_rx, "fence receipt after SQL commit");
        handle.join().unwrap();
        assert_eq!(
            result,
            Ok(()),
            "SQL success must resolve the content fence: {proof:?}"
        );
    });
}

#[test]
fn small_write_after_board_commit_does_not_decode_validated_global_history() {
    let mut fixture = FenceFixture::new();
    let id = {
        let mut inner = fixture.inner.lock().unwrap();
        inner
            .ignored_discovered_codex_thread_ids
            .insert("unrelated-retired-thread".to_owned());
        inner
            .create_session(
                Agent::Codex,
                None,
                fixture.root.path().to_string_lossy().into_owned(),
                None,
                None,
            )
            .session
            .id
    };
    fixture.write(&fixture.collect()).unwrap();
    let path = fixture.root.path().join("termal.sqlite");
    let board = open_sqlite_state_connection_unconfigured(&path).unwrap();
    let edit_board = |name: &str| {
        assert_eq!(
            board
                .execute(
                    "UPDATE response_board_tabs SET name = ?1 WHERE id = ?2",
                    rusqlite::params![name, crate::response_board::RESPONSE_BOARD_DEFAULT_TAB_ID],
                )
                .unwrap(),
            1
        );
    };
    edit_board("First board edit");
    let first = measure_metadata_unit_query(|| {
        fixture.write(&fixture.collect())?;
        Ok(true)
    });
    assert!(first.collection_values_decoded > 0);

    edit_board("Second board edit");
    {
        let mut inner = fixture.inner.lock().unwrap();
        let index = inner.find_session_index(&id).unwrap();
        push_message_on_record(
            inner.session_mut_by_index(index).unwrap(),
            Message::Text {
                id: "small-update".into(),
                timestamp: "2026-10-01T01:02:03Z".into(),
                author: Author::Assistant,
                text: "durable reply".into(),
                expanded_text: None,
                source: None,
                attachments: Vec::new(),
            },
        );
    }
    let delta = fixture.collect();
    assert_eq!(delta.changed_sessions.len(), 1);
    assert!(delta.removed_session_ids.is_empty());
    let repeated = measure_metadata_unit_query(|| {
        fixture.write(&delta)?;
        Ok(true)
    });
    eprintln!("metadata revalidation after board commits: {first:?} -> {repeated:?}");
    assert!(
        repeated.rows_decoded > 0,
        "the second edit still requires a fresh metadata cut"
    );
    assert_eq!(
        repeated.collection_values_decoded, 0,
        "the isolated board commit changed none of the validated collection values"
    );

    let restored = load_state(&path).unwrap().unwrap();
    assert!(
        restored
            .ignored_discovered_codex_thread_ids
            .contains("unrelated-retired-thread")
    );
    let index = restored.find_session_index(&id).unwrap();
    assert!(matches!(
        &restored.sessions[index].session.messages[0],
        Message::Text { id, text, .. } if id == "small-update" && text == "durable reply"
    ));

    // A different predecessor can also carry new metadata bytes. An unchanged
    // generation and descriptor cannot vouch for a changed collection member.
    assert_eq!(
        board
            .execute(
                "UPDATE state_metadata_units SET value_json = 'malformed'
                 WHERE field_name = 'ignoredDiscoveredCodexThreadIds' AND item_key <> ''",
                [],
            )
            .unwrap(),
        1
    );
    let error = fixture.write(&fixture.collect()).unwrap_err();
    assert!(error.downcast_ref::<serde_json::Error>().is_some());
}

#[test]
fn predecessor_change_keeps_the_same_fences_pending_until_retry_commits() {
    let mut fixture = FenceFixture::new();
    let id = {
        let mut inner = fixture.inner.lock().unwrap();
        let id = inner
            .create_session(
                Agent::Codex,
                None,
                fixture.root.path().to_string_lossy().into_owned(),
                None,
                None,
            )
            .session
            .id;
        let index = inner.find_session_index(&id).unwrap();
        push_message_on_record(
            inner.session_mut_by_index(index).unwrap(),
            Message::Text {
                id: "retained-body".to_owned(),
                timestamp: "2026-10-01T01:02:03Z".to_owned(),
                author: Author::Assistant,
                text: "original body".to_owned(),
                expanded_text: None,
                source: None,
                attachments: Vec::new(),
            },
        );
        id
    };
    let baseline = fixture.collect();
    fixture.write(&baseline).unwrap();
    assert!(!fixture.cache.transcripts.is_empty());
    {
        let mut inner = fixture.inner.lock().unwrap();
        let index = inner.find_session_index(&id).unwrap();
        let record = inner.session_mut_by_index(index).unwrap();
        push_message_on_record(
            record,
            Message::Text {
                id: "retry-message".into(),
                timestamp: "2026-10-01T01:02:04Z".into(),
                author: Author::Assistant,
                text: "new body".into(),
                expanded_text: None,
                source: None,
                attachments: Vec::new(),
            },
        );
        record.session.preview = "preview from the retried write".into();
    }

    let targets = ["first-predecessor-retry", "second-predecessor-retry"]
        .map(|id| PersistFenceTarget::WaitRegistration(fixture.wait_record(id)));
    let waiters = targets.clone().map(|target| fixture.enqueue(target));
    fixture.receive(false);
    fixture.batch.drain(&fixture.rx, false);
    let completions = fixture
        .batch
        .pending
        .iter()
        .map(|fence| Arc::clone(&fence.completion))
        .collect::<Vec<_>>();
    let deadlines = completions
        .iter()
        .map(|completion| completion.deadline)
        .collect::<Vec<_>>();
    let delta = fixture.collect();
    let path = fixture.root.path().join("termal.sqlite");
    let external_path = path.clone();
    let external_id = id.clone();
    // Commit through another real connection after the cached predecessor
    // is sampled, before the writer acquires its transaction. No timing race.
    PERSIST_MESSAGE_SERIALIZE_HOOK.with(|slot| {
        assert!(slot.borrow().is_none());
        *slot.borrow_mut() = Some(Box::new(move |_| {
            let other = rusqlite::Connection::open(external_path).unwrap();
            assert_eq!(
                other
                    .execute(
                        "UPDATE messages SET value_json = json_set(value_json, '$.text', 'external body') WHERE session_id = ?1 AND message_id = 'retained-body'",
                        [external_id],
                    )
                    .unwrap(),
                1
            );
        }));
    });
    let result = fixture.write(&delta);
    assert!(
        result
            .as_ref()
            .is_err_and(|error| format!("{error:#}").contains("transcript predecessor changed")),
        "the safety refusal must still reject the stale sparse write"
    );
    assert!(fixture.cache.connection.is_none());
    assert!(
        fixture
            .cache
            .transcripts
            .values()
            .all(|row| !row.transcript_valid && row.identities.is_empty())
    );
    let stored = rusqlite::Connection::open(&path).unwrap();
    for target in &targets {
        assert!(!target.is_already_durable(&stored).unwrap());
    }
    let body = |connection: &rusqlite::Connection| -> String {
        let json: String = connection
            .query_row(
                "SELECT value_json FROM messages WHERE session_id = ?1 AND message_id = 'retained-body'",
                [&id],
                |row| row.get(0),
            )
            .unwrap();
        serde_json::from_str::<Value>(&json).unwrap()["text"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    assert_eq!(body(&stored), "external body");
    let old_count: usize = stored
        .query_row(
            "SELECT count(*) FROM messages WHERE session_id = ?1",
            [&id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        old_count, 1,
        "the stale write cannot append its new message"
    );
    for waiter in &waiters {
        assert_eq!(
            poll(waiter),
            None,
            "a retryable refusal must leave the waiter pending"
        );
    }
    let mut retry = PersistWorkerRetryState::default();
    assert!(!retry.finish_fenced_tick(&result.map(|_| ()), false, &mut fixture.batch));
    assert!(retry.retry_after_failure);
    assert_eq!(fixture.batch.pending.len(), 2);
    for ((fence, completion), deadline) in fixture
        .batch
        .pending
        .iter()
        .zip(&completions)
        .zip(&deadlines)
    {
        assert!(Arc::ptr_eq(&fence.completion, completion));
        assert_eq!(fence.completion.deadline, *deadline);
        assert!(matches!(
            fence.completion.progress().phase,
            PersistFencePhase::Accepted
        ));
    }

    let retry_delta = fixture.collect();
    fixture.write(&retry_delta).unwrap();
    assert!(fixture.batch.pending.is_empty());
    for waiter in &waiters {
        assert_eq!(poll(waiter), Some(Ok(())));
    }
    for target in &targets {
        assert!(
            target
                .is_already_durable(fixture.cache.connection.as_ref().unwrap())
                .unwrap()
        );
    }
    drop(stored);
    let restored = load_state(&path).unwrap().unwrap();
    let index = restored.find_session_index(&id).unwrap();
    let saved = &restored.sessions[index].session;
    assert_eq!(saved.preview, "preview from the retried write");
    assert_eq!(saved.messages.len(), 2);
    for (message, (expected_id, expected_text)) in saved.messages.iter().zip([
        ("retained-body", "original body"),
        ("retry-message", "new body"),
    ]) {
        assert!(matches!(
            message,
            Message::Text { id, text, .. } if id == expected_id && text == expected_text
        ));
    }
}

#[test]
fn write_failure_is_reported_to_the_fence_not_only_the_worker() {
    for message in [
        "injected transaction failure",
        // Matching diagnostic text alone must never authorize a retry.
        "transcript predecessor changed while preparing persistence",
    ] {
        let mut fixture = FenceFixture::new();
        let expected = fixture.wait_record("failed-write");
        let waiter = fixture.enqueue(PersistFenceTarget::WaitRegistration(expected));
        fixture.receive(false);
        let delta = fixture.collect();
        let result = persist_delta_with_fences_using(&delta, &mut fixture.batch, || {
            Err(anyhow!("{message}"))
        });
        assert!(result.is_err());
        assert_eq!(
            poll(&waiter),
            Some(Err(PersistFenceError::WriteFailed(message.to_owned())))
        );
    }
}

#[test]
fn acknowledgement_waits_for_post_commit_integrity_and_preserves_its_failure() {
    let mut fixture = FenceFixture::new();
    let expected = fixture.wait_record("post-commit");
    let waiter = fixture.enqueue(PersistFenceTarget::WaitRegistration(expected));
    fixture.receive(false);
    let delta = fixture.collect();
    let path = fixture.root.path().join("termal.sqlite");
    let result = persist_delta_with_fences_using(&delta, &mut fixture.batch, || {
        assert_eq!(poll(&waiter), None, "no pre-write success");
        persist_delta_via_cache(&mut fixture.cache, &path, &delta)?;
        assert_eq!(poll(&waiter), None, "no success before integrity outcome");
        Err(anyhow!("injected post-commit integrity failure"))
    });
    assert!(result.is_err());
    assert_eq!(
        poll(&waiter),
        Some(Err(PersistFenceError::WriteFailed(
            "injected post-commit integrity failure".to_owned()
        )))
    );
}

#[test]
fn a_deadline_is_terminal_even_if_the_commit_acknowledgement_arrives_late() {
    let mut fixture = FenceFixture::new();
    let expected = fixture.wait_record("deadline");
    let waiter = fixture.enqueue(PersistFenceTarget::WaitRegistration(expected));
    fixture.receive(false);
    // Advance the completion's clock explicitly, not the wall clock. This is
    // the deadline/COMMIT race oracle; no sleep is involved.
    assert_eq!(
        waiter.completion.poll_at(waiter.completion.deadline),
        Some(Err(PersistFenceError::Deadline))
    );
    let delta = fixture.collect();
    fixture.write(&delta).unwrap();
    assert_eq!(waiter.wait(), Err(PersistFenceError::Deadline));
}

fn delegation(id: &str) -> DelegationRecord {
    DelegationRecord {
        original_project_id: None,
        project_basis_recorded: false,
        id: id.to_owned(),
        parent_session_id: "parent".to_owned(),
        child_session_id: "child".to_owned(),
        mode: DelegationMode::Reviewer,
        status: DelegationStatus::Running,
        title: "Fence".to_owned(),
        prompt: "review".to_owned(),
        cwd: "/tmp".to_owned(),
        agent: Agent::Codex,
        model: None,
        write_policy: DelegationWritePolicy::ReadOnly,
        created_at: stamp_now(),
        started_at: None,
        completed_at: None,
        result: None,
        submitted_review_result: None,
        post_submission_transport_error: None,
        base_revision: None,
        review_result_recovery_probe_attempt: None,
        review_result_recovery_error: None,
        review_result_schema_version: None,
        queued_followup_prompt_id: None,
        review_result_submission_attempt: 2,
        acceptance_evaluation: None,
        attempt: DelegationAttemptState::default(),
    }
}

#[test]
fn split_lock_omission_and_newer_revision_do_not_prove_the_target_was_written() {
    let mut fixture = FenceFixture::new();
    let expected = delegation("deferred");
    {
        let mut inner = fixture.inner.lock().unwrap();
        inner.delegations.push(expected.clone());
        inner.mark_delegation_mutated(0);
    }
    let waiter = fixture.enqueue(PersistFenceTarget::Delegation(Box::new(expected.clone())));
    fixture.receive(false);
    // Use the real split-lock one-pass seam to force omission. Both passes of
    // production collection use this same materialization contract.
    let delta =
        collect_persist_delta_pass_from_shared_state(&fixture.inner, 0, &BTreeSet::new(), || {
            let mut inner = fixture.inner.lock().unwrap();
            inner.mark_delegation_mutated(0);
            inner.revision += 100;
        });
    assert!(
        delta
            .changed_delegations
            .as_deref()
            .unwrap_or_default()
            .is_empty()
    );
    fixture.write(&delta).unwrap();
    assert_eq!(
        poll(&waiter),
        None,
        "watermark/revision alone cannot acknowledge"
    );
    assert!(
        fixture.batch.has_pending(),
        "deferred target remains a retry demand"
    );
    let delta = fixture.collect();
    fixture.write(&delta).unwrap();
    assert_eq!(poll(&waiter), Some(Ok(())));
}

#[test]
fn changed_content_with_the_same_id_cannot_satisfy_a_fence() {
    let mut fixture = FenceFixture::new();
    let expected = fixture.wait_record("same-id");
    let waiter = fixture.enqueue(PersistFenceTarget::WaitRegistration(expected.clone()));
    fixture.receive(false);
    fixture.inner.lock().unwrap().delegation_waits[0].title = Some("different".to_owned());
    let delta = fixture.collect();
    fixture.write(&delta).unwrap();
    assert_eq!(poll(&waiter), None);
    fixture.inner.lock().unwrap().delegation_waits[0] = expected;
    let delta = fixture.collect();
    fixture.write(&delta).unwrap();
    assert_eq!(poll(&waiter), Some(Ok(())));
}

#[test]
fn delta_fence_fence_shutdown_drain_preserves_both_acknowledgements() {
    for retry in [false, true] {
        let mut fixture = FenceFixture::new();
        assert!(fixture.tx.send(PersistRequest::Delta).is_ok());
        let first = fixture.wait_record("first");
        let first = fixture.enqueue(PersistFenceTarget::WaitRegistration(first));
        assert!(fixture.tx.send(PersistRequest::Delta).is_ok());
        let second = fixture.wait_record("second");
        let second = fixture.enqueue(PersistFenceTarget::WaitRegistration(second));
        assert!(fixture.tx.send(PersistRequest::Shutdown).is_ok());
        assert_eq!(fixture.receive(retry), PersistWorkerWaitOutcome::Process);
        assert!(fixture.batch.drain(&fixture.rx, false));
        assert_eq!(fixture.batch.pending.len(), 2);
        assert_eq!(poll(&first), None);
        assert_eq!(poll(&second), None);
        let delta = fixture.collect();
        fixture.write(&delta).unwrap();
        assert_eq!(poll(&first), Some(Ok(())));
        assert_eq!(poll(&second), Some(Ok(())));
    }
}

#[test]
fn shutdown_and_disconnection_resolve_unproven_waiters_explicitly() {
    let mut fixture = FenceFixture::new();
    let expected = fixture.wait_record("shutdown");
    let waiter = fixture.enqueue(PersistFenceTarget::WaitRegistration(expected));
    fixture.receive(false);
    fixture.batch.fail(PersistFenceError::Shutdown);
    assert_eq!(waiter.wait(), Err(PersistFenceError::Shutdown));

    let expected = fixture.wait_record("disconnect");
    let waiter = fixture.enqueue(PersistFenceTarget::WaitRegistration(expected));
    drop(fixture.rx);
    assert_eq!(waiter.wait(), Err(PersistFenceError::WorkerStopped));
}

#[test]
fn late_fence_reads_already_durable_content_without_rewriting_the_delegation() {
    let mut fixture = FenceFixture::new();
    let expected = delegation("late-arrival");
    {
        let mut inner = fixture.inner.lock().unwrap();
        inner.delegations.push(expected.clone());
        inner.mark_delegation_mutated(0);
    }
    assert!(fixture.tx.send(PersistRequest::Delta).is_ok());
    fixture.receive(false);
    assert!(!fixture.batch.drain(&fixture.rx, false));
    let delta = fixture.collect();
    let watermark = delta.watermark;
    let (fence, waiter) = PersistFence::new(
        PersistFenceTarget::Delegation(Box::new(expected)),
        std::time::Instant::now() + phase_sync::DEADLOCK_GUARD,
    );
    // Drive the write phase explicitly after drain, with the fence arriving
    // inside it. Its receiver cannot see this request until the next tick.
    persist_delta_with_fences_using(&delta, &mut fixture.batch, || {
        assert!(
            fixture
                .tx
                .send(PersistRequest::Fence(Box::new(fence)))
                .is_ok()
        );
        persist_delta_via_cache(
            &mut fixture.cache,
            &fixture.root.path().join("termal.sqlite"),
            &delta,
        )
    })
    .unwrap();
    assert_eq!(poll(&waiter), None);
    fixture.receive(false);
    let next = collect_persist_delta_from_shared_state(&fixture.inner, watermark);
    assert!(
        next.changed_delegations
            .as_deref()
            .unwrap_or_default()
            .is_empty()
    );
    // A trigger turns any redundant delegation write into a test failure.
    fixture
        .cache
        .connection
        .as_ref()
        .unwrap()
        .execute_batch(
            "CREATE TRIGGER reject_redundant_delegation_write BEFORE UPDATE ON delegations
         BEGIN SELECT RAISE(ABORT, 'delegation must not be rewritten'); END;",
        )
        .unwrap();
    fixture.write(&next).unwrap();
    assert_eq!(
        poll(&waiter),
        Some(Ok(())),
        "late fence needs committed content proof"
    );
}

#[test]
fn cached_readback_requires_exact_content_not_just_the_bound_id() {
    let mut fixture = FenceFixture::new();
    let stored = delegation("different-durable-content");
    {
        let mut inner = fixture.inner.lock().unwrap();
        inner.delegations.push(stored.clone());
        inner.mark_delegation_mutated(0);
    }
    let delta = fixture.collect();
    fixture.write(&delta).unwrap();
    let mut requested = stored.clone();
    requested.prompt = "not the durable prompt".to_owned();
    let waiter = fixture.enqueue(PersistFenceTarget::Delegation(Box::new(requested)));
    fixture.receive(false);
    let empty = collect_persist_delta_from_shared_state(&fixture.inner, delta.watermark);
    fixture.write(&empty).unwrap();
    assert_eq!(
        poll(&waiter),
        None,
        "row existence cannot prove different content"
    );
    fixture.batch.fail(PersistFenceError::Shutdown);
    assert_eq!(waiter.wait(), Err(PersistFenceError::Shutdown));

    let waiter = fixture.enqueue(PersistFenceTarget::Delegation(Box::new(stored)));
    fixture.receive(false);
    fixture.write(&empty).unwrap();
    assert_eq!(
        poll(&waiter),
        Some(Ok(())),
        "exact durable content does prove it"
    );
}

#[test]
fn real_sql_failure_completes_fences_and_preserves_the_writer_error() {
    let mut fixture = FenceFixture::new();
    let delta = fixture.collect();
    fixture.write(&delta).unwrap();
    fixture
        .cache
        .connection
        .as_ref()
        .unwrap()
        .execute_batch(
            "CREATE TRIGGER fail_metadata_write BEFORE INSERT ON state_metadata_units
         BEGIN SELECT RAISE(ABORT, 'injected-fence-write-failure'); END;",
        )
        .unwrap();
    let expected = fixture.wait_record("sql-error");
    let waiter = fixture.enqueue(PersistFenceTarget::WaitRegistration(expected));
    fixture.receive(false);
    let delta = fixture.collect();
    let error = fixture.write(&delta).unwrap_err();
    assert!(format!("{error:#}").contains("injected-fence-write-failure"));
    assert_eq!(
        poll(&waiter),
        Some(Err(PersistFenceError::WriteFailed(format!("{error:#}"))))
    );
    assert!(
        fixture.cache.connection.is_none(),
        "existing invalidation policy remains intact"
    );
}

#[test]
fn pending_fences_keep_worker_retry_alive_and_shutdown_resolves_them() {
    for retry in [false, true] {
        let mut fixture = FenceFixture::new();
        let expected = fixture.wait_record("not-materialized");
        let waiter = fixture.enqueue(PersistFenceTarget::WaitRegistration(expected));
        assert_eq!(fixture.receive(retry), PersistWorkerWaitOutcome::Process);
        assert_eq!(
            fixture.batch.pending.len(),
            1,
            "first recv must preserve the fence"
        );
        fixture.inner.lock().unwrap().delegation_waits.clear();
        let delta = fixture.collect();
        fixture.write(&delta).unwrap();
        let mut state = PersistWorkerRetryState::default();
        assert!(!state.finish_fenced_tick(&Ok(()), false, &mut fixture.batch));
        assert!(
            state.next_tick_delay().is_some(),
            "unproven fence needs another tick without a wake"
        );
        assert!(
            !state.retry_after_failure,
            "successful SQL is not a write failure"
        );
        assert_eq!(poll(&waiter), None);
        assert!(state.finish_fenced_tick(&Ok(()), true, &mut fixture.batch));
        assert_eq!(waiter.wait(), Err(PersistFenceError::Shutdown));
        assert!(!fixture.batch.has_pending());
    }
}

#[test]
fn expired_fence_is_not_resurrected_by_a_later_worker_success() {
    let mut fixture = FenceFixture::new();
    let expected = fixture.wait_record("expired-before-receive");
    let (fence, waiter) = PersistFence::new(
        PersistFenceTarget::WaitRegistration(expected),
        std::time::Instant::now(),
    );
    assert!(
        fixture
            .tx
            .send(PersistRequest::Fence(Box::new(fence)))
            .is_ok()
    );
    fixture.receive(false);
    assert_eq!(
        waiter.completion.poll_at(waiter.completion.deadline),
        Some(Err(PersistFenceError::Deadline))
    );
    let delta = fixture.collect();
    fixture.write(&delta).unwrap();
    let mut retry = PersistWorkerRetryState::default();
    assert!(!retry.finish_fenced_tick(&Ok(()), false, &mut fixture.batch));
    assert!(
        retry.next_tick_delay().is_none(),
        "expired request must not keep the worker retrying"
    );
    assert_eq!(waiter.wait(), Err(PersistFenceError::Deadline));
}

#[test]
fn unproductive_fence_retries_grow_to_a_cap_without_resetting_on_successful_sql() {
    let mut fixture = FenceFixture::new();
    let target = fixture.wait_record("absent-target");
    let waiter = fixture.enqueue(PersistFenceTarget::WaitRegistration(target));
    fixture.receive(false);
    fixture.inner.lock().unwrap().delegation_waits.clear();
    let mut retry = PersistWorkerRetryState::default();
    let (phase_tx, phase_rx) = mpsc::channel();
    for milliseconds in [250, 500, 1000, 2000, 4000, 8000, 16000, 30000, 30000] {
        let delta = fixture.collect();
        fixture.write(&delta).unwrap();
        assert!(!retry.finish_fenced_tick(&Ok(()), false, &mut fixture.batch));
        // Replace only the channel's timeout boundary. The production scheduler
        // chooses the delay and sees an explicit timeout event; no wall-clock
        // sleep or elapsed-time assertion is the oracle.
        assert_eq!(
            retry.wait_for_next_tick_using(&mut fixture.batch, |delay| {
                phase_tx.send(delay).unwrap();
                Err(mpsc::RecvTimeoutError::Timeout)
            }),
            PersistWorkerWaitOutcome::Process
        );
        assert_eq!(
            phase_sync::receive(&phase_rx, "fence retry timeout scheduled"),
            Some(Duration::from_millis(milliseconds))
        );
        assert_eq!(poll(&waiter), None);
    }
    fixture.batch.fail(PersistFenceError::Shutdown);
}

#[test]
fn fence_backoff_is_independent_and_a_new_fence_wakes_and_resets_it() {
    let mut fixture = FenceFixture::new();
    let target = fixture.wait_record("new-durable-target");
    let mut retry = PersistWorkerRetryState {
        fence_retry_delay: Some(PERSIST_FENCE_RETRY_MAX_DELAY),
        ..PersistWorkerRetryState::default()
    };
    retry.record_result(&Err(anyhow!("injected write failure")));
    assert_eq!(retry.next_tick_delay(), Some(Duration::from_millis(500)));
    assert_eq!(retry.fence_retry_delay, Some(PERSIST_FENCE_RETRY_MAX_DELAY));
    retry.record_result(&Ok(()));
    assert!(!retry.retry_after_failure);
    assert_eq!(retry.retry_delay, PERSIST_RETRY_SEED_DELAY);
    assert_eq!(retry.next_tick_delay(), Some(PERSIST_FENCE_RETRY_MAX_DELAY));

    let waiter = fixture.enqueue(PersistFenceTarget::WaitRegistration(target));
    assert_eq!(
        retry.wait_for_next_tick_using(&mut fixture.batch, |delay| {
            assert_eq!(delay, Some(PERSIST_FENCE_RETRY_MAX_DELAY));
            // A queued channel message wins over the scheduled timeout. Do not
            // actually wait thirty seconds if the fixture fails to enqueue it.
            Ok(fixture
                .rx
                .try_recv()
                .expect("new fence is ready during backoff"))
        }),
        PersistWorkerWaitOutcome::Process
    );
    let delta = fixture.collect();
    fixture.write(&delta).unwrap();
    assert!(!retry.finish_fenced_tick(&Ok(()), false, &mut fixture.batch));
    assert_eq!(poll(&waiter), Some(Ok(())));
    assert_eq!(retry.next_tick_delay(), None);

    let absent = fixture.wait_record("next-absent-target");
    let next_waiter = fixture.enqueue(PersistFenceTarget::WaitRegistration(absent));
    fixture.receive(false);
    fixture.inner.lock().unwrap().delegation_waits.clear();
    let next_delta = fixture.collect();
    fixture.write(&next_delta).unwrap();
    assert!(!retry.finish_fenced_tick(&Ok(()), false, &mut fixture.batch));
    assert_eq!(
        retry.next_tick_delay(),
        Some(PERSIST_FENCE_RETRY_SEED_DELAY)
    );
    fixture.batch.fail(PersistFenceError::Shutdown);
    assert_eq!(next_waiter.wait(), Err(PersistFenceError::Shutdown));
}

#[test]
fn a_bounded_wait_leaves_the_fence_live_and_an_abandoned_fence_stops_the_retry() {
    let mut fixture = FenceFixture::new();
    let expected = fixture.wait_record("bounded-wait");
    let waiter = fixture.enqueue(PersistFenceTarget::WaitRegistration(expected));
    fixture.receive(false);
    // Unresolved at the limit is `None`, not a deadline: the fence stays live.
    assert_eq!(waiter.wait_until(std::time::Instant::now()), None);
    assert_eq!(poll(&waiter), None);
    let delta = fixture.collect();
    fixture.write(&delta).unwrap();
    assert_eq!(
        waiter.wait_until(std::time::Instant::now() + phase_sync::DEADLOCK_GUARD),
        Some(Ok(()))
    );

    // Past its own deadline a bounded wait resolves the fence like `wait`.
    let expired = fixture.wait_record("bounded-wait-expired");
    let (fence, waiter) = PersistFence::new(
        PersistFenceTarget::WaitRegistration(expired),
        std::time::Instant::now(),
    );
    assert_eq!(
        waiter.wait_until(std::time::Instant::now() + phase_sync::DEADLOCK_GUARD),
        Some(Err(PersistFenceError::Deadline))
    );
    drop(fence);

    // Superseded content: nobody waits for it, so the worker must not keep
    // retrying on its behalf.
    let superseded = fixture.wait_record("superseded");
    let waiter = fixture.enqueue(PersistFenceTarget::WaitRegistration(superseded));
    fixture.receive(false);
    fixture.inner.lock().unwrap().delegation_waits.clear();
    assert!(fixture.batch.has_pending());
    waiter.abandon();
    let delta = fixture.collect();
    fixture.write(&delta).unwrap();
    let mut retry = PersistWorkerRetryState::default();
    assert!(!retry.finish_fenced_tick(&Ok(()), false, &mut fixture.batch));
    assert!(!fixture.batch.has_pending());
    assert_eq!(retry.next_tick_delay(), None);
}

#[test]
fn a_late_wait_registration_is_proven_by_metadata_without_a_new_mutation() {
    let mut fixture = FenceFixture::new();
    let expected = fixture.wait_record("late-wait");
    assert!(fixture.tx.send(PersistRequest::Delta).is_ok());
    fixture.receive(false);
    fixture.batch.drain(&fixture.rx, false);
    let delta = fixture.collect();
    let before = {
        let state = fixture.inner.lock().unwrap();
        (state.revision, state.last_mutation_stamp)
    };
    let (fence, waiter) = PersistFence::new(
        PersistFenceTarget::WaitRegistration(expected.clone()),
        std::time::Instant::now() + phase_sync::DEADLOCK_GUARD,
    );
    persist_delta_with_fences_using(&delta, &mut fixture.batch, || {
        assert!(
            fixture
                .tx
                .send(PersistRequest::Fence(Box::new(fence)))
                .is_ok()
        );
        persist_delta_via_cache(
            &mut fixture.cache,
            &fixture.root.path().join("termal.sqlite"),
            &delta,
        )
    })
    .unwrap();
    assert_eq!(poll(&waiter), None);
    fixture.receive(false);
    let next = collect_persist_delta_from_shared_state(&fixture.inner, delta.watermark);
    assert!(next.changed_sessions.is_empty());
    assert!(
        next.changed_delegations
            .as_deref()
            .unwrap_or_default()
            .is_empty()
    );
    assert!(
        next.metadata
            .metadata_collection_is_omitted("delegationWaits")
    );
    assert!(
        read_metadata_for_fence(
            fixture.cache.connection.as_ref().unwrap(),
            &["delegationWaits"]
        )
        .unwrap()
        .unwrap()
        .delegation_waits
        .contains(&expected)
    );
    fixture.write(&next).unwrap();
    let after = {
        let state = fixture.inner.lock().unwrap();
        (state.revision, state.last_mutation_stamp)
    };
    assert_eq!(
        before, after,
        "no mutation was needed to prove registration"
    );
    assert_eq!(poll(&waiter), Some(Ok(())));
}

struct MetadataFenceScaleFixture {
    fixture: FenceFixture,
    store: EngramAuthorityStoreKey,
    target_reg: TestRunRegistration,
    target_obs: TestRunCommandObservation,
    target_compacted: TestRunCompacted,
    target_authority: EngramAuthorityImage,
    federation_image: Value,
}

fn build_metadata_fence_scale_fixture(
    count: usize,
    target_index: usize,
) -> MetadataFenceScaleFixture {
    let mut fixture = FenceFixture::new();
    let store = EngramAuthorityStoreKey {
        project_id: "github.com/grlap/TermAl".to_owned(),
        database_path: PathBuf::from("C:/store-bounded-fence/engram.db"),
    };
    let seeded_host =
        read_federation_host_identity(fixture.cache.connection.as_ref().unwrap()).unwrap();
    let target_run_id = format!("run-{target_index:04}");
    let target_exec_id = format!("exec-{target_index:04}");
    let target_work_id = format!("work-{target_index:04}");
    let (target_reg, target_obs, target_compacted, target_authority, federation_image) = {
        let mut inner = fixture.inner.lock().unwrap();
        inner.federation.local = Some(seeded_host);
        inner.federation.version = 1;
        for i in 0..count {
            let run_id = format!("run-{i:04}");
            let summary = TestRunSummary {
                registration: TestRunRegistrationView::default(),
                run_id: run_id.clone(),
                project_id: Some("project-1".to_owned()),
                worktree: "C:/repo".to_owned(),
                run_dir: format!(".tmp/runs/{run_id}"),
                preset: TestRunPreset::Focused,
                command: Some(vec!["cargo".to_owned(), "test".to_owned()]),
                command_truncated: false,
                detached: Some(false),
                state: TestRunState::Passed,
                unknown_reason: None,
                interrupted: false,
                current_stage: None,
                stages: Vec::new(),
                owner_session_id: Some("session-1".to_owned()),
                notify_to: None,
                notify_session_id: None,
                started_at: Some("2026-12-01T00:00:00Z".to_owned()),
                ended_at: Some("2026-12-01T00:00:01Z".to_owned()),
                exit_code: Some(0),
                error: None,
                detail_version: None,
            };
            let registration = TestRunRegistration {
                run_id: run_id.clone(),
                native_origin: None,
                causal_binding: None,
                typed_launch_admitted: false,
                native_completion: None,
                native_completion_refusal: None,
                source_owner: None,
                project_id: Some("project-1".to_owned()),
                run_directory: format!(".tmp/runs/{run_id}"),
                locator_identity: None,
                worktree: "C:/repo".to_owned(),
                request_identity: format!("req-{i:04}"),
                initiating_session_id: "session-1".to_owned(),
                owning_session_id: "session-1".to_owned(),
                creator_pid: None,
                registered_at: "2026-12-01T00:00:00Z".to_owned(),
                started_at: Some("2026-12-01T00:00:00Z".to_owned()),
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
                monitoring_interrupted_at: None,
                verification_record: None,
                retired_check_disposition: None,
                settlement_notice_undelivered: false,
            };
            let observation = TestRunCommandObservation {
                execution_id: format!("exec-{i:04}"),
                runtime_identity: None,
                tool_identity: format!("tool-{i:04}"),
                grant_identity: None,
                command_fingerprint: "cargo test".to_owned(),
                turn_generation: 1,
                observed_at: "2026-12-01T00:00:00Z".to_owned(),
                summary: summary.clone(),
                work_binding: None,
                source_root: None,
                validated_unbound: false,
                monitoring_interrupted_at: None,
                evidence: Vec::new(),
                artifact: None,
                native_completion_refusal: None,
                declared_artifact: None,
                declared_binding: None,
                declared_native: None,
                launch_only: false,
                final_unbound_proof: None,
                declared_verdict_pending: false,
            };
            let compacted = TestRunCompacted {
                compacted: true,
                request_identity: Some(format!("req-{i:04}")),
                summary,
                registration: Some(registration.clone()),
                observations: vec![observation.clone()],
                request_stamp: None,
                results_stamp: None,
                reason: "fixture".to_owned(),
                artifact_conflict: false,
                artifact_unavailable: false,
            };
            inner
                .test_run_registrations
                .insert(run_id.clone(), registration);
            inner
                .test_run_observations
                .insert(format!("exec-{i:04}"), observation);
            inner.test_run_compacted.insert(run_id, compacted);
            inner
                .engram_work_naming_history
                .push(EngramWorkNamingHistory {
                    store: store.clone(),
                    work_id: format!("work-{i:04}"),
                    acknowledged_root_binding: None,
                    revision: 1,
                    known_generation: i as u64 + 1,
                    epoch: 1,
                    frontier: None,
                    owner_version: 1,
                    transition: None,
                    unresolved_runs: Vec::new(),
                    retired_runs: Vec::new(),
                    proofs: Vec::new(),
                    recovery_reason: None,
                    retirements: Vec::new(),
                });
        }
        let target_reg = inner
            .test_run_registrations
            .get(&target_run_id)
            .unwrap()
            .clone();
        let target_obs = inner
            .test_run_observations
            .get(&target_exec_id)
            .unwrap()
            .clone();
        let target_compacted = inner
            .test_run_compacted
            .get(&target_run_id)
            .unwrap()
            .clone();
        let target_authority =
            EngramAuthorityImage::capture(&inner, &store, &target_work_id).unwrap();
        let federation_image =
            federation_persist_image(&PersistedState::metadata_from_inner(&inner));
        (
            target_reg,
            target_obs,
            target_compacted,
            target_authority,
            federation_image,
        )
    };

    let initial = fixture.collect();
    fixture.write(&initial).unwrap();
    MetadataFenceScaleFixture {
        fixture,
        store,
        target_reg,
        target_obs,
        target_compacted,
        target_authority,
        federation_image,
    }
}

fn measure_metadata_unit_query(f: impl FnOnce() -> Result<bool>) -> TestMetadataUnitQueryStats {
    TEST_METADATA_UNIT_QUERY_STATS.with(|cell| cell.set(TestMetadataUnitQueryStats::default()));
    assert!(f().unwrap());
    TEST_METADATA_UNIT_QUERY_STATS.with(|cell| cell.get())
}

fn measure_fence_acknowledgement(
    fixture: &mut FenceFixture,
    target: &PersistFenceTarget,
) -> TestMetadataUnitQueryStats {
    let waiter = fixture.enqueue(target.clone());
    fixture.receive(false);
    let delta = fixture.collect();
    assert!(!target.is_in_delta(&delta));
    measure_metadata_unit_query(|| {
        fixture.write(&delta)?;
        Ok(poll(&waiter) == Some(Ok(())))
    })
}

fn assert_same_metadata_read_work(
    label: &str,
    before: TestMetadataUnitQueryStats,
    after: TestMetadataUnitQueryStats,
) {
    eprintln!("{label}: {before:?} -> {after:?}");
    assert!(before.rows_decoded > 0 && before.vm_steps > 0);
    assert_eq!(before.fullscan_steps, 0);
    assert_eq!(after.fullscan_steps, 0);
    assert_eq!(
        (before.rows_decoded, before.vm_steps),
        (after.rows_decoded, after.vm_steps)
    );
}

#[test]
fn authority_fence_reads_its_history_and_preserves_first_owner() {
    let MetadataFenceScaleFixture {
        mut fixture,
        target_authority: initial_authority,
        ..
    } = build_metadata_fence_scale_fixture(1, 0);
    let mut later = initial_authority.history.clone();
    later.owner_version += 1;
    let journal = crate::engram::named_root::EngramNamedRootJournal {
        store: initial_authority.store.clone(),
        claim_id: "first-claim".into(),
        read_binding: Some(EngramControlWorkBinding {
            root_execution_id: "exec".into(),
            work_id: initial_authority.work_id.clone(),
            run_id: "run".into(),
            work_revision: 1,
            claim_id: "first-claim".into(),
            claim_fence: 1,
        }),
        confirmed: None,
        pending: None,
        obsolete: false,
        retirement: None,
        reconciliation: None,
    };
    let mut second = journal.clone();
    second.claim_id = "second-claim".into();
    second.read_binding.as_mut().unwrap().claim_id = second.claim_id.clone();
    let target_authority = {
        let mut inner = fixture.inner.lock().unwrap();
        inner.engram_work_naming_history.push(later);
        inner
            .engram_named_root_journal
            .extend([journal.clone(), second, journal]);
        EngramAuthorityImage::capture(&inner, &initial_authority.store, &initial_authority.work_id)
            .unwrap()
    };
    fixture.write(&fixture.collect()).unwrap();
    let target = PersistFenceTarget::EngramWorkAuthority(Box::new(target_authority.clone()));
    let before = measure_fence_acknowledgement(&mut fixture, &target);

    let mut unrelated = target_authority.history.clone();
    unrelated.work_id = "another-work".into();
    {
        let mut inner = fixture.inner.lock().unwrap();
        let mut unrelated_journal = inner.engram_named_root_journal[0].clone();
        unrelated_journal.read_binding.as_mut().unwrap().work_id = unrelated.work_id.clone();
        inner.engram_work_naming_history.insert(0, unrelated);
        inner.engram_named_root_journal.insert(0, unrelated_journal);
    }
    fixture.write(&fixture.collect()).unwrap();
    let after = measure_fence_acknowledgement(&mut fixture, &target);
    assert_same_metadata_read_work("authority", before, after);

    fixture
        .inner
        .lock()
        .unwrap()
        .engram_named_root_journal
        .swap(1, 2);
    fixture.write(&fixture.collect()).unwrap();
    let reordered = fixture.enqueue(target.clone());
    fixture.receive(false);
    fixture.write(&fixture.collect()).unwrap();
    assert_eq!(poll(&reordered), None);
    fixture.batch.fail(PersistFenceError::Shutdown);

    // Rewriting the ordinals changes which of the two owners is first.
    fixture
        .inner
        .lock()
        .unwrap()
        .engram_work_naming_history
        .swap(1, 2);
    fixture.write(&fixture.collect()).unwrap();
    fixture.write(&fixture.collect()).unwrap();
    let waiter = fixture.enqueue(target);
    fixture.receive(false);
    fixture.write(&fixture.collect()).unwrap();
    assert_eq!(poll(&waiter), Some(Err(PersistFenceError::Superseded)));
}

#[test]
fn metadata_fence_readback_avoids_full_table_scan_and_whole_collection_decode() {
    let small = build_metadata_fence_scale_fixture(40, 25);
    let mut large = build_metadata_fence_scale_fixture(400, 250);
    let small_conn = small.fixture.cache.connection.as_ref().unwrap();
    let large_conn = large.fixture.cache.connection.as_ref().unwrap();

    // Verify keyed object fence readbacks and root inventory checks execute zero
    // SQLite full-table scan steps, keep SQLite VM steps invariant as unrelated
    // collection size grows 10x (40 -> 400 per collection, ~1,600+ unit rows),
    // and decode only O(distinct metadata fields + 1) rows into Rust.
    let max_keyed_rows = METADATA_UNIT_FIELDS.len() + 4;
    let small_reg = measure_metadata_unit_query(|| {
        PersistFenceTarget::TestRunRegistration(small.target_reg.clone())
            .is_already_durable(small_conn)
    });
    let large_reg = measure_metadata_unit_query(|| {
        PersistFenceTarget::TestRunRegistration(large.target_reg.clone())
            .is_already_durable(large_conn)
    });
    assert_eq!(small_reg.fullscan_steps, 0);
    assert_eq!(large_reg.fullscan_steps, 0);
    assert_eq!(
        small_reg.vm_steps, large_reg.vm_steps,
        "TestRunRegistration SQLite VM steps must not grow with unrelated collection size (small={small_reg:?}, large={large_reg:?})"
    );
    assert!(
        large_reg.rows_decoded <= max_keyed_rows,
        "TestRunRegistration decoded {} rows (expected <= {max_keyed_rows})",
        large_reg.rows_decoded
    );

    let small_obs = measure_metadata_unit_query(|| {
        PersistFenceTarget::TestRunObservation(Box::new(small.target_obs.clone()))
            .is_already_durable(small_conn)
    });
    let large_obs = measure_metadata_unit_query(|| {
        PersistFenceTarget::TestRunObservation(Box::new(large.target_obs.clone()))
            .is_already_durable(large_conn)
    });
    assert_eq!(small_obs.fullscan_steps, 0);
    assert_eq!(large_obs.fullscan_steps, 0);
    assert_eq!(
        small_obs.vm_steps, large_obs.vm_steps,
        "TestRunObservation SQLite VM steps must not grow with unrelated collection size (small={small_obs:?}, large={large_obs:?})"
    );
    assert!(large_obs.rows_decoded <= max_keyed_rows);

    let small_comp = measure_metadata_unit_query(|| {
        PersistFenceTarget::TestRunCompaction(Box::new(small.target_compacted.clone()))
            .is_already_durable(small_conn)
    });
    let large_comp = measure_metadata_unit_query(|| {
        PersistFenceTarget::TestRunCompaction(Box::new(large.target_compacted.clone()))
            .is_already_durable(large_conn)
    });
    assert_eq!(small_comp.fullscan_steps, 0);
    assert_eq!(large_comp.fullscan_steps, 0);
    assert_eq!(
        small_comp.vm_steps, large_comp.vm_steps,
        "TestRunCompaction SQLite VM steps must not grow with unrelated collection size (small={small_comp:?}, large={large_comp:?})"
    );
    assert!(large_comp.rows_decoded <= max_keyed_rows);

    let small_fed = measure_metadata_unit_query(|| {
        PersistFenceTarget::Federation(small.federation_image.clone())
            .is_already_durable(small_conn)
    });
    let large_fed = measure_metadata_unit_query(|| {
        PersistFenceTarget::Federation(large.federation_image.clone())
            .is_already_durable(large_conn)
    });
    assert_eq!(small_fed.fullscan_steps, 0);
    assert_eq!(large_fed.fullscan_steps, 0);
    assert_eq!(
        small_fed.vm_steps, large_fed.vm_steps,
        "Federation SQLite VM steps must not grow with unrelated collection size (small={small_fed:?}, large={large_fed:?})"
    );
    assert!(
        large_fed.rows_decoded < 100,
        "Federation readback decoded {} rows (must not scan 400-entry collections)",
        large_fed.rows_decoded
    );

    // Mutate only one `engramWorkNamingHistory` entry so the next delta carries
    // `engramWorkNamingHistory` while omitting unchanged companion collections
    // (`engramWorkSourceRoots`, `engramNamedRootJournal`).
    let updated_authority = {
        let mut inner = large.fixture.inner.lock().unwrap();
        let entry = inner
            .engram_work_naming_history
            .iter_mut()
            .find(|row| row.work_id == "work-0250")
            .unwrap();
        entry.revision += 1;
        EngramAuthorityImage::capture(&inner, &large.store, "work-0250").unwrap()
    };
    let next = large.fixture.collect();
    assert!(
        !next
            .metadata
            .metadata_collection_is_omitted("engramWorkNamingHistory")
    );
    assert!(
        next.metadata
            .metadata_collection_is_omitted("engramWorkSourceRoots")
    );
    assert!(
        next.metadata
            .metadata_collection_is_omitted("engramNamedRootJournal")
    );
    let authority = PersistFenceTarget::EngramWorkAuthority(Box::new(updated_authority));
    let waiter = large.fixture.enqueue(authority.clone());
    large.fixture.receive(false);
    assert!(!authority.is_in_delta(&next));
    let authority_stats = measure_metadata_unit_query(|| {
        large.fixture.write(&next)?;
        Ok(poll(&waiter) == Some(Ok(())))
    });
    assert_eq!(authority_stats.fullscan_steps, 0);
    assert!(
        authority_stats.rows_decoded < 100,
        "EngramWorkAuthority post-delta check decoded {} rows (must not re-read 400 naming-history rows)",
        authority_stats.rows_decoded
    );
    // The old revision of the same owner must still wait.
    let old = large
        .fixture
        .enqueue(PersistFenceTarget::EngramWorkAuthority(Box::new(
            large.target_authority,
        )));
    large.fixture.receive(false);
    large.fixture.write(&large.fixture.collect()).unwrap();
    assert_eq!(poll(&old), None);
    large.fixture.batch.fail(PersistFenceError::Shutdown);

    // Fail-closed inventory integrity: an unknown/unsupported field inserted into
    // `state_metadata_units` is still detected and rejected by the loose scan.
    let large_conn = large.fixture.cache.connection.as_ref().unwrap();
    large_conn
        .execute(
            "INSERT INTO state_metadata_units(field_name,item_key,kind,value_json) VALUES('futureUnknownField','/0','entry','1')",
            [],
        )
        .unwrap();
    assert!(
        PersistFenceTarget::TestRunRegistration(large.target_reg)
            .is_already_durable(large_conn)
            .is_err()
    );
}

#[test]
fn engram_named_root_release_fence_handles_omitted_audit_and_roots_collections() {
    let mut fixture = FenceFixture::new();
    let seeded_host =
        read_federation_host_identity(fixture.cache.connection.as_ref().unwrap()).unwrap();
    let selection = EngramWorkSourceRoot {
        store: EngramAuthorityStoreKey {
            project_id: "github.com/grlap/TermAl".into(),
            database_path: PathBuf::from("C:/store-release/engram.db"),
        },
        work_id: "work-release".into(),
        short_ref: "w-release".into(),
        claim_id: "claim-release".into(),
        claim_fence: 1,
        root: fixture.root.path().to_string_lossy().into_owned(),
        common_dir_key: "repo".into(),
        named_by_session: "session-1".into(),
        named_at: stamp_now(),
        generation: 1,
    };
    let audit = EngramNamedRootReleaseAudit {
        id: "release-1".into(),
        acknowledged: false,
        selection: selection.clone(),
        route: "operator".into(),
        reason: "cleanup".into(),
        requested_by: None,
        own_requester_session: None,
        lifecycle: "open".into(),
        released_at: stamp_now(),
        authority_owner: None,
        phase: None,
    };
    {
        let mut inner = fixture.inner.lock().unwrap();
        inner.federation.local = Some(seeded_host);
        inner.federation.version = 1;
        inner.engram_work_source_roots.push(selection.clone());
    }
    let initial = fixture.collect();
    fixture.write(&initial).unwrap();
    let target = PersistFenceTarget::EngramNamedRootRelease(Box::new(audit.clone()));
    let waiter = fixture.enqueue(target.clone());
    fixture.receive(false);

    // Step 1: Write audit while selection still exists in SQLite -> delta carries
    // `engramNamedRootReleaseAudit` and omits `engramWorkSourceRoots`. Must stay false.
    fixture
        .inner
        .lock()
        .unwrap()
        .engram_named_root_release_audit
        .push(audit.clone());
    let delta_audit_only = fixture.collect();
    assert!(
        !delta_audit_only
            .metadata
            .metadata_collection_is_omitted("engramNamedRootReleaseAudit")
    );
    assert!(
        delta_audit_only
            .metadata
            .metadata_collection_is_omitted("engramWorkSourceRoots")
    );
    fixture.write(&delta_audit_only).unwrap();
    assert_eq!(poll(&waiter), None);

    // Step 2: Clear selection -> delta carries `engramWorkSourceRoots` and omits
    // `engramNamedRootReleaseAudit`. After commit, audit is proven from SQLite
    // and selection removal from the delta -> returns true.
    fixture
        .inner
        .lock()
        .unwrap()
        .engram_work_source_roots
        .clear();
    let delta_roots_only = fixture.collect();
    assert!(
        delta_roots_only
            .metadata
            .metadata_collection_is_omitted("engramNamedRootReleaseAudit")
    );
    assert!(
        !delta_roots_only
            .metadata
            .metadata_collection_is_omitted("engramWorkSourceRoots")
    );
    fixture.write(&delta_roots_only).unwrap();
    assert_eq!(poll(&waiter), Some(Ok(())));

    // Step 3: Unrelated mutation -> delta omits BOTH `engramNamedRootReleaseAudit`
    // and `engramWorkSourceRoots`. Both are verified from SQLite -> returns true.
    fixture.inner.lock().unwrap().next_session_number += 1;
    let delta_both_omitted = fixture.collect();
    assert!(
        delta_both_omitted
            .metadata
            .metadata_collection_is_omitted("engramNamedRootReleaseAudit")
    );
    assert!(
        delta_both_omitted
            .metadata
            .metadata_collection_is_omitted("engramWorkSourceRoots")
    );
    let before = measure_fence_acknowledgement(&mut fixture, &target);
    {
        let mut inner = fixture.inner.lock().unwrap();
        let mut other = inner.engram_named_root_release_audit[0].clone();
        other.id = "other-release".into();
        other.selection.work_id = "another-work".into();
        inner.engram_work_source_roots.push(other.selection.clone());
        inner.engram_named_root_release_audit.push(other);
    }
    fixture.write(&fixture.collect()).unwrap();
    let after = measure_fence_acknowledgement(&mut fixture, &target);
    assert_same_metadata_read_work("release", before, after);

    // The writer commits the audit alongside the old selection. The next
    // connection removes both before readback. Neither cut proves release.
    {
        let mut inner = fixture.inner.lock().unwrap();
        inner.engram_named_root_release_audit.clear();
        inner.engram_work_source_roots.push(selection);
    }
    fixture.write(&fixture.collect()).unwrap();
    fixture
        .inner
        .lock()
        .unwrap()
        .engram_named_root_release_audit
        .push(audit);
    let path = fixture.root.path().join("termal.sqlite");
    crate::persist::PERSIST_MESSAGE_COMMIT_HOOK.with(|hook| {
        hook.replace(Some(Box::new(move || {
            let foreign = open_sqlite_state_connection_unconfigured(&path).unwrap();
            let tx = foreign.unchecked_transaction().unwrap();
            tx.execute(
                "DELETE FROM state_metadata_units WHERE
                 field_name IN ('engramNamedRootReleaseAudit', 'engramWorkSourceRoots')
                 AND item_key <> ''",
                [],
            )
            .unwrap();
            tx.execute(
                "UPDATE state_metadata_units SET value_json='0' WHERE
                 field_name IN ('engramNamedRootReleaseAudit', 'engramWorkSourceRoots')
                 AND item_key = ''",
                [],
            )
            .unwrap();
            tx.commit().unwrap();
        })));
    });
    let waiter = fixture.enqueue(target);
    fixture.receive(false);
    let audit_only = fixture.collect();
    assert!(
        audit_only
            .metadata
            .metadata_collection_is_omitted("engramWorkSourceRoots")
    );
    assert!(
        !audit_only
            .metadata
            .metadata_collection_is_omitted("engramNamedRootReleaseAudit")
    );
    fixture.write(&audit_only).unwrap();
    assert_eq!(poll(&waiter), None);
    fixture.batch.fail(PersistFenceError::Shutdown);
}

#[test]
fn keyed_metadata_fences_verify_retired_check_compacted_fallback_and_declared_reservation() {
    let mut fixture = FenceFixture::new();
    let seeded_host =
        read_federation_host_identity(fixture.cache.connection.as_ref().unwrap()).unwrap();
    let receipt: AcceptanceRetiredCheckReceipt = serde_json::from_value(json!({
        "bodyDigest": "sha256:abc123",
        "evidenceRecord": "rec-retired-1",
    }))
    .unwrap();
    let reservation = DeclaredRunReservation {
        host_instance: "host-1".into(),
        execution_id: "exec-declared-1".into(),
        session_id: "session-1".into(),
        run_id: "run-declared-1".into(),
        run_directory: ".tmp/runs/run-declared-1".into(),
        common_dir: "C:/repo/.git".into(),
        request_identity: "req-declared-1".into(),
        registered_at: "2026-12-01T00:00:00Z".into(),
        source: DeclaredRunSource {
            root: PathBuf::from("C:/repo"),
            source_id: serde_json::from_value(json!({
                "commit": "0123456789abcdef0123456789abcdef01234567",
                "tree": "fedcba9876543210fedcba9876543210fedcba98",
                "git_delta": {
                    "sha256": "5430cbcb9ad1e16d75f34cdb7da09e49cccdde83d652cd7665eeabb31e855631",
                    "dirty": false,
                    "gitlinks": []
                }
            }))
            .unwrap(),
            source_owner: EngramSourceOwnerPin {
                binary_path: "C:/bin/engram.exe".into(),
                source_version: 1,
            }
            .into(),
            measured_at: "2026-12-01T00:00:00Z".into(),
        },
        declaration: EngramDeclaredBinding {
            root: PathBuf::from("C:/repo"),
            entry: EngramDeclaredEntry {
                command: "cargo test".into(),
                cwd: ".".into(),
                artifact: ".tmp/out.json".into(),
                env: Vec::new(),
            },
            environment_missing: None,
            declaration_sha256: "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
                .into(),
            declaration_bytes: 128,
            artifact_start: EngramArtifactStart::Absent,
            artifact_canonical: "C:/repo/.tmp/out.json".into(),
            started: std::time::SystemTime::UNIX_EPOCH,
        },
        store: EngramAuthorityStoreKey {
            project_id: "github.com/grlap/TermAl".into(),
            database_path: PathBuf::from("C:/store/engram.db"),
        },
        binding: EngramControlWorkBinding {
            root_execution_id: "root-exec-1".into(),
            work_id: "work-1".into(),
            run_id: "engram-run-1".into(),
            work_revision: 1,
            claim_id: "claim-1".into(),
            claim_fence: 1,
        },
        named: TestRunNamedRoot {
            workspace_id: "ws-1".into(),
            generation: 1,
        },
        provider_time: BTreeMap::new(),
    };

    let make_summary = |run_id: &str| TestRunSummary {
        registration: TestRunRegistrationView::default(),
        run_id: run_id.to_owned(),
        project_id: Some("project-1".into()),
        worktree: "C:/repo".into(),
        run_dir: format!(".tmp/runs/{run_id}"),
        preset: TestRunPreset::Focused,
        command: Some(vec!["cargo".into(), "test".into()]),
        command_truncated: false,
        detached: Some(false),
        state: TestRunState::Passed,
        unknown_reason: None,
        interrupted: false,
        current_stage: None,
        stages: Vec::new(),
        owner_session_id: Some("session-1".into()),
        notify_to: None,
        notify_session_id: None,
        started_at: Some("2026-12-01T00:00:00Z".into()),
        ended_at: Some("2026-12-01T00:00:01Z".into()),
        exit_code: Some(0),
        error: None,
        detail_version: None,
    };
    let make_registration =
        |run_id: &str, disposition: Option<AcceptanceRetiredCheckReceipt>| TestRunRegistration {
            run_id: run_id.to_owned(),
            native_origin: None,
            causal_binding: None,
            typed_launch_admitted: false,
            native_completion: None,
            native_completion_refusal: None,
            source_owner: None,
            project_id: Some("project-1".into()),
            run_directory: format!(".tmp/runs/{run_id}"),
            locator_identity: None,
            worktree: "C:/repo".into(),
            request_identity: format!("req-{run_id}"),
            initiating_session_id: "session-1".into(),
            owning_session_id: "session-1".into(),
            creator_pid: None,
            registered_at: "2026-12-01T00:00:00Z".into(),
            started_at: Some("2026-12-01T00:00:00Z".into()),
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
            monitoring_interrupted_at: None,
            verification_record: None,
            retired_check_disposition: disposition,
            settlement_notice_undelivered: false,
        };
    let make_observation = |execution_id: &str, declared_native: Option<DeclaredRunReservation>| {
        TestRunCommandObservation {
            execution_id: execution_id.to_owned(),
            runtime_identity: None,
            tool_identity: "tool-1".into(),
            grant_identity: None,
            command_fingerprint: "cargo test".into(),
            turn_generation: 1,
            observed_at: "2026-12-01T00:00:00Z".into(),
            summary: make_summary("run-declared-1"),
            work_binding: None,
            source_root: None,
            validated_unbound: false,
            monitoring_interrupted_at: None,
            evidence: Vec::new(),
            artifact: None,
            native_completion_refusal: None,
            declared_artifact: None,
            declared_binding: None,
            declared_native,
            launch_only: false,
            final_unbound_proof: None,
            declared_verdict_pending: false,
        }
    };

    {
        let mut inner = fixture.inner.lock().unwrap();
        inner.federation.local = Some(seeded_host);
        inner.federation.version = 1;
        // 1) Compacted run (absent from testRunRegistrations) with compacted=true.
        inner.test_run_compacted.insert(
            "run-compacted-ok".into(),
            TestRunCompacted {
                compacted: true,
                request_identity: Some("req-compacted-ok".into()),
                summary: make_summary("run-compacted-ok"),
                registration: Some(make_registration("run-compacted-ok", Some(receipt.clone()))),
                observations: Vec::new(),
                request_stamp: None,
                results_stamp: None,
                reason: "compacted".into(),
                artifact_conflict: false,
                artifact_unavailable: false,
            },
        );
        // 2) Compacted entry with compacted=false must NOT satisfy RetiredCheckDisposition.
        inner.test_run_compacted.insert(
            "run-compacted-false".into(),
            TestRunCompacted {
                compacted: false,
                request_identity: Some("req-compacted-false".into()),
                summary: make_summary("run-compacted-false"),
                registration: Some(make_registration(
                    "run-compacted-false",
                    Some(receipt.clone()),
                )),
                observations: Vec::new(),
                request_stamp: None,
                results_stamp: None,
                reason: "not-compacted".into(),
                artifact_conflict: false,
                artifact_unavailable: false,
            },
        );
        // 3) Observation carrying matching DeclaredRunReservation.
        inner.test_run_observations.insert(
            "exec-declared-1".into(),
            make_observation("exec-declared-1", Some(reservation.clone())),
        );
        // 4) Observation keyed under a different key than its embedded execution_id.
        inner.test_run_observations.insert(
            "exec-mismatched-key".into(),
            make_observation("exec-other", Some(reservation.clone())),
        );
        // 5) Registration keyed under a different key than its embedded run_id.
        inner.test_run_registrations.insert(
            "run-mismatched-key".into(),
            make_registration("run-other", Some(receipt.clone())),
        );
    }

    let delta = fixture.collect();
    fixture.write(&delta).unwrap();
    let conn = fixture.cache.connection.as_ref().unwrap();

    // Compacted fallback succeeds when compacted=true and embedded run_id matches.
    assert!(
        PersistFenceTarget::RetiredCheckDisposition {
            run_id: "run-compacted-ok".into(),
            receipt: receipt.clone(),
        }
        .is_already_durable(conn)
        .unwrap()
    );
    // Compacted fallback refuses when compacted=false.
    assert!(
        !PersistFenceTarget::RetiredCheckDisposition {
            run_id: "run-compacted-false".into(),
            receipt: receipt.clone(),
        }
        .is_already_durable(conn)
        .unwrap()
    );
    // Mismatched embedded run_id under the lookup key is refused.
    assert!(
        !PersistFenceTarget::RetiredCheckDisposition {
            run_id: "run-mismatched-key".into(),
            receipt,
        }
        .is_already_durable(conn)
        .unwrap()
    );

    // DeclaredRunReservation matches exact key + embedded execution_id + reservation.
    assert!(
        PersistFenceTarget::DeclaredRunReservation(Box::new(reservation.clone()))
            .is_already_durable(conn)
            .unwrap()
    );
    // Absent key is refused.
    let mut missing = reservation.clone();
    missing.execution_id = "exec-missing".into();
    assert!(
        !PersistFenceTarget::DeclaredRunReservation(Box::new(missing))
            .is_already_durable(conn)
            .unwrap()
    );
    // Mismatched embedded execution_id under lookup key is refused.
    let mut mismatched = reservation.clone();
    mismatched.execution_id = "exec-mismatched-key".into();
    assert!(
        !PersistFenceTarget::DeclaredRunReservation(Box::new(mismatched))
            .is_already_durable(conn)
            .unwrap()
    );
    // Mismatched reservation payload under matching key is refused.
    let mut wrong_payload = reservation;
    wrong_payload.run_id = "run-different".into();
    assert!(
        !PersistFenceTarget::DeclaredRunReservation(Box::new(wrong_payload))
            .is_already_durable(conn)
            .unwrap()
    );
}
