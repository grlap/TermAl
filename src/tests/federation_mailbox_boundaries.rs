// Owns mailbox namespace transitions, exact references and local wake delivery.
// Does not provision transport or test sender intents. Split from the central
// mailbox integration coverage while exercising domain/standalone boundaries.
use super::federation_mailboxes::{central_store, local_participant, request};
use super::*;

fn standalone(state: &AppState) -> String {
    let id = test_session_id(state, Agent::Codex);
    let mut inner = state.inner.lock().unwrap();
    let index = inner.find_session_index(&id).unwrap();
    inner.session_mut_by_index(index).unwrap().session.status = SessionStatus::Active;
    id
}

fn send_request(target: &str) -> SendMailboxMessageRequest {
    SendMailboxMessageRequest {
        target_session_id: target.to_owned(),
        message: "namespace boundary".to_owned(),
        idempotency_key: "boundary".to_owned(),
        topic: None,
        state_stamp: None,
        class: None,
    }
}

#[test]
fn raw_standalone_append_cannot_cross_a_domain_namespace() {
    let state = central_store();
    let a = standalone(&state);
    let (b, _) = local_participant(&state, "Bound");
    // The public API now qualifies native roots automatically. The raw local
    // store must still refuse crossing that namespace in either direction.
    for (sender, target) in [(&a, &b), (&b, &a)] {
        let error = state
            .append_mailbox_message_and_notify(sender, send_request(target))
            .unwrap_err();
        assert_eq!(error.status, StatusCode::CONFLICT);
    }
    let connection = state.mailbox_store.connection().unwrap();
    assert_eq!(
        connection
            .query_row("SELECT COUNT(*) FROM mailbox_messages", [], |row| row
                .get::<_, u64>(0))
            .unwrap(),
        0
    );
}

#[test]
fn explicit_native_join_refuses_existing_standalone_history_without_hiding_it() {
    let state = central_store();
    let a = standalone(&state);
    let b = standalone(&state);
    let sent = state
        .append_mailbox_message_and_notify(&a, send_request(&b))
        .unwrap();
    let before = federation_persist_image(&PersistedState::metadata_from_inner(
        &state.inner.lock().unwrap(),
    ));
    let error = state.join_federation_mailbox_session(&b).unwrap_err();
    assert_eq!(error.status, StatusCode::CONFLICT);
    assert!(
        error.message.contains(&sent.mailbox_id),
        "{}",
        error.message
    );
    assert!(error.message.contains("1") && error.message.contains("fresh session"));
    assert_eq!(
        before,
        federation_persist_image(&PersistedState::metadata_from_inner(
            &state.inner.lock().unwrap()
        ))
    );
    assert!(state.federation_mailbox_actor(&b).unwrap().is_none());
    assert_eq!(
        state
            .mailbox_store
            .read_message(&b, &sent.message_id)
            .unwrap()
            .body,
        "namespace boundary"
    );
    let page = state
        .mailbox_store
        .read_range_with_issuance(&b, &sent.mailbox_id, None, 50, true)
        .unwrap();
    state
        .mailbox_store
        .acknowledge_page(&b, &sent.mailbox_id, page.receipt.as_deref().unwrap())
        .unwrap();
    // Processed history is still history, and must stay accessible too.
    assert_eq!(
        state
            .join_federation_mailbox_session(&b)
            .unwrap_err()
            .status,
        StatusCode::CONFLICT
    );
    let fresh = standalone(&state);
    state.join_federation_mailbox_session(&fresh).unwrap();
}

#[test]
fn concurrent_explicit_native_join_and_standalone_send_have_one_admitted_winner() {
    let state = central_store();
    let a = standalone(&state);
    let b = standalone(&state);
    let (sent, joined) = std::thread::scope(|scope| {
        let release = phase_sync::ReleaseGateOnDrop::new();
        let (ready_tx, ready_rx) = mpsc::channel();
        let sender = state.clone();
        let sender_target = b.clone();
        let send_gate = release.gate();
        let send_ready = ready_tx.clone();
        let send = scope.spawn(move || {
            let _ = send_ready.send(());
            phase_sync::wait_for_gate(&send_gate, true);
            sender.append_mailbox_message_and_notify(&a, send_request(&sender_target))
        });
        let joining = state.clone();
        let join_gate = release.gate();
        let join = scope.spawn(move || {
            let _ = ready_tx.send(());
            phase_sync::wait_for_gate(&join_gate, true);
            joining.join_federation_mailbox_session(&b)
        });
        for _ in 0..2 {
            phase_sync::receive(&ready_rx, "native join/send contender ready");
        }
        release.release();
        let sent = send.join().unwrap();
        let joined = join.join().unwrap();
        (sent, joined)
    });
    assert_ne!(
        sent.is_ok(),
        joined.is_ok(),
        "send={sent:?}, join={joined:?}"
    );
}

async fn native_fallback_work(state: &AppState) -> (usize, usize, i32) {
    // Measure the worker's first query as well as the jobs it actually starts.
    // Counting returned rows alone would miss a scan that filters out history.
    let (rows, steps) = {
        let connection = state.mailbox_store.connection().unwrap();
        let mut query = connection
            .prepare(MailboxStore::NATIVE_MAILBOX_WAKE_PAGE_SQL)
            .unwrap();
        let mut rows = 0;
        let mut page = query.query([0_i64]).unwrap();
        while page.next().unwrap().is_some() {
            rows += 1;
        }
        drop(page);
        (rows, query.get_status(rusqlite::StatementStatus::VmStep))
    };
    let mut worker = FederationMailboxWakeWorker::default();
    let mut jobs = 0;
    worker.tick(state, true).await;
    while let Some(task) = worker.task.take() {
        task.await.unwrap();
        jobs += 1;
        worker.tick(state, false).await;
    }
    (jobs, rows, steps)
}

#[tokio::test]
async fn queued_bound_native_wake_records_delivery_and_drops_an_acknowledged_successor() {
    let _scope = TestTempRootDirectoryScope::repository_local();
    let state = central_store();
    let (a, _) = local_participant(&state, "Sender");
    let (b, target) = local_participant(&state, "Busy target");
    let empty = native_fallback_work(&state).await;
    assert_eq!((empty.0, empty.1), (1, 0));
    {
        // One row beyond the native page boundary, in a separate conversation.
        let connection = state.mailbox_store.connection().unwrap();
        connection
            .execute(
                "INSERT INTO mailboxes(id,participant_key,created_at,next_sequence)
             VALUES('history','history','2026-01-01T00:00:00Z',18)",
                [],
            )
            .unwrap();
        connection
            .execute(
                "WITH RECURSIVE rows(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM rows WHERE n<17)
             INSERT INTO mailbox_messages(id,mailbox_id,sequence,sender_session_id,sender_name,
                 target_session_id,target_name,created_at,class,body,idempotency_key,
                 unread_depth_at_append,notification_disposition,dispatch_outcome)
             SELECT 'old-'||n,'history',n,'former','Former',?1,'Recipient',
                 '2026-01-01T00:00:00Z','routine','old','key-'||n,1,
                 'deliveredToIdleSession','queuedBehindActiveTurn' FROM rows",
                [&target.session_id],
            )
            .unwrap();
        let inserted = connection.execute(
            "INSERT INTO federation_mailbox_wake_obligations(message_id,target_session_id,target_binding_json,state)
             SELECT id,target_session_id,?1,'settled' FROM mailbox_messages WHERE mailbox_id='history'",
            [serde_json::to_string(&target.binding).unwrap()],
        ).unwrap();
        assert_eq!(inserted, 17);
    }
    assert_eq!(
        native_fallback_work(&state).await,
        empty,
        "settled history must not add jobs, rows or SQLite steps"
    );
    let sent: MailboxAppendReceipt = serde_json::from_value(
        state
            .execute_federation_mailbox(
                request(
                    &state,
                    &a,
                    FederationMailboxOperation::Send {
                        target: target.session_id.clone(),
                        message: "wake".to_owned(),
                        key: "wake".to_owned(),
                        topic: None,
                        state_stamp: None,
                    },
                ),
                None,
            )
            .unwrap()
            .value,
    )
    .unwrap();
    assert_eq!(sent.notification_disposition, "durableButNotWoken");
    {
        let inner = state.inner.lock().unwrap();
        assert!(
            inner.sessions[inner.find_session_index(&b).unwrap()]
                .queued_prompts
                .is_empty()
        );
    }
    let (jobs, rows, _) = native_fallback_work(&state).await;
    assert_eq!((jobs, rows), (1, 1));
    assert_eq!(
        native_fallback_work(&state).await,
        empty,
        "the dispatched wake must leave the pending page"
    );
    {
        let inner = state.inner.lock().unwrap();
        assert_eq!(
            inner.sessions[inner.find_session_index(&b).unwrap()]
                .queued_prompts
                .len(),
            1
        );
    }
    state.mark_mailbox_notification_delivered(&MailboxNotificationDelivery {
        typed_test_request: false,
        session_id: b.clone(),
        mailbox_id: sent.mailbox_id.clone(),
        through_sequence: sent.sequence,
    });
    let message = state
        .mailbox_store
        .read_message(&target.session_id, &sent.message_id)
        .unwrap();
    assert_eq!(message.notification_state, "deliveredToIdleSession");
    assert!(
        state
            .mailbox_store
            .mailbox_wake_boundary(&target.session_id, &sent.mailbox_id, &sent.message_id)
            .unwrap()
            .unwrap()
            .delivered
    );
    let page = state
        .mailbox_store
        .read_range_with_issuance(&target.session_id, &sent.mailbox_id, None, 50, true)
        .unwrap();
    state
        .execute_federation_mailbox(
            request(
                &state,
                &b,
                FederationMailboxOperation::Acknowledge {
                    mailbox_id: sent.mailbox_id.clone(),
                    receipt: page.receipt.unwrap(),
                },
            ),
            None,
        )
        .unwrap();
    state
        .revalidate_front_mailbox_wakeup_for_session(&b)
        .unwrap();
    let inner = state.inner.lock().unwrap();
    assert!(
        inner.sessions[inner.find_session_index(&b).unwrap()]
            .queued_prompts
            .is_empty()
    );
}

#[test]
fn canonical_participant_id_wins_over_a_legal_display_alias() {
    let state = central_store();
    let (_, first) = local_participant(&state, "First");
    let (_, alias) = local_participant(&state, &first.session_id);
    let inner = state.inner.lock().unwrap();
    assert_eq!(
        resolve_federation_mailbox_participant_locked(&inner, &first.session_id).unwrap(),
        first
    );
    assert_ne!(first.session_id, alias.session_id);
}

#[test]
fn bridge_canonical_participant_id_wins_over_display_alias() {
    let rows = vec![
        json!({"sessionId":"domain-session-canonical","name":"Central::First","localName":"First"}),
        json!({"sessionId":"domain-session-other","name":"Satellite::Other","localName":"domain-session-canonical"}),
    ];
    assert_eq!(
        resolve_domain_mailbox_reference(&rows, "domain-session-canonical", "session-1").unwrap(),
        "domain-session-canonical"
    );
}

#[test]
fn bare_native_id_cannot_resolve_another_hosts_enrolled_session() {
    let state = central_store();
    let unenrolled = standalone(&state);
    let (caller, _) = local_participant(&state, "Caller");
    let (_, _, _, remote) = federation_mailbox_authority::remote(&state);
    assert_eq!(remote.binding.identity.session_id, unenrolled);
    let error = state
        .execute_federation_mailbox(
            request(
                &state,
                &caller,
                FederationMailboxOperation::GetOrCreate { target: unenrolled },
            ),
            None,
        )
        .unwrap_err();
    assert_eq!(error.status, StatusCode::NOT_FOUND);
    assert!(
        error.message.contains("qualified id required"),
        "{}",
        error.message
    );
}

#[test]
fn already_bound_central_native_join_is_an_idempotent_no_op() {
    let state = central_store();
    let (native, participant) = local_participant(&state, "Already bound");
    let before = federation_persist_image(&PersistedState::metadata_from_inner(
        &state.inner.lock().unwrap(),
    ));
    assert_eq!(
        state.join_federation_mailbox_session(&native).unwrap(),
        participant
    );
    assert_eq!(
        before,
        federation_persist_image(&PersistedState::metadata_from_inner(
            &state.inner.lock().unwrap()
        ))
    );
}

#[test]
fn satellite_install_refuses_standalone_history_without_mutating_its_native_session() {
    let state = central_store();
    let central = federation_registry::peer(48001);
    state
        .configure_federation(FederationSettings {
            enabled: true,
            role: FederationRole::Satellite,
            central: Some(central.identity.clone()),
        })
        .unwrap();
    let peer = federation_registry::active(&state, central);
    assert_eq!(peer.local_role, FederationRole::Satellite);
    let sender = standalone(&state);
    let target = standalone(&state);
    let sent = state
        .append_mailbox_message_and_notify(&sender, send_request(&target))
        .unwrap();
    let creation = {
        let inner = state.inner.lock().unwrap();
        inner.sessions[inner.find_session_index(&target).unwrap()]
            .federation_native_creation_id
            .clone()
    };
    let binding = FederationMailboxBinding {
        central: peer.peer.clone(),
        identity: FederationSessionIdentity {
            host_id: peer.local.host_id.clone(),
            session_id: target.clone(),
            creation_id: Uuid::new_v4().to_string(),
        },
        placement_generation: 1,
    };
    let before = federation_persist_image(&PersistedState::metadata_from_inner(
        &state.inner.lock().unwrap(),
    ));
    let error = state
        .install_federation_mailbox_binding(&peer, binding, &creation)
        .unwrap_err();
    assert_eq!(error.status, StatusCode::CONFLICT);
    assert!(error.message.contains(&sent.mailbox_id) && error.message.contains("fresh session"));
    assert_eq!(
        before,
        federation_persist_image(&PersistedState::metadata_from_inner(
            &state.inner.lock().unwrap()
        ))
    );
    assert!(state.federation_mailbox_actor(&target).unwrap().is_none());
    let page = state
        .mailbox_store
        .read_range_with_issuance(&target, &sent.mailbox_id, None, 50, true)
        .unwrap();
    assert_eq!(page.messages[0].body, "namespace boundary");
    state
        .mailbox_store
        .acknowledge_page(&target, &sent.mailbox_id, page.receipt.as_deref().unwrap())
        .unwrap();
}
