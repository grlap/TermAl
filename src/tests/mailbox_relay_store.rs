// Native relay transaction/reload controls on real disposable coordination stores.
// Authority closures are explicit seams here; no authenticated-network claim.
use super::*;

fn store() -> (TestTempRoot, PathBuf, MailboxStore) {
    let root = TestTempRoot::create("native-mailbox-relay-store");
    let path = root.path().join("coordination.sqlite");
    let store = MailboxStore::open(&path).unwrap();
    (root, path, store)
}

fn envelope(store: &MailboxStore) -> (MailboxRelayAppend, FederationPeerSnapshot) {
    let remote = federation_registry::peer(47003);
    let central = FederationHostIdentity {
        host_id: Uuid::new_v4().to_string(),
        host_generation: 1,
    };
    let sender = MailboxRelayPrincipal {
        host: central.clone(),
        store_id: mailbox_relay_store_id(&store.connection().unwrap()).unwrap(),
        native_session_id: "session-1".into(),
        native_creation_id: Uuid::new_v4().to_string(),
    };
    let target = MailboxRelayPrincipal {
        host: remote.identity.clone(),
        store_id: Uuid::new_v4().to_string(),
        native_session_id: "session-1".into(),
        native_creation_id: Uuid::new_v4().to_string(),
    };
    let conversation = MailboxRelayConversation::new(
        MailboxRelayHome {
            host: central.clone(),
            store_id: sender.store_id.clone(),
        },
        sender.clone(),
        target.clone(),
    )
    .unwrap();
    let peer = FederationPeerSnapshot {
        local: central.clone(),
        local_role: FederationRole::Central,
        central,
        peer: remote.identity,
        enrollment_generation: 1,
        record_generation: 1,
        transport_generation: 1,
        pair_capability_ref: remote.pair_capability_ref,
        endpoint: remote.endpoint,
        membership: FederationMembershipState::Active,
    };
    (
        MailboxRelayAppend {
            test_request: None,
            requested_target: "session-remote-proxy".into(),
            conversation,
            sender,
            target,
            sender_name: "Sender".into(),
            target_name: "Mac root".into(),
            message: "read-only build question".into(),
            idempotency_key: "original-send".into(),
            topic: Some("Build".into()),
            state_stamp: None,
        },
        peer,
    )
}

fn count(store: &MailboxStore, table: &str) -> u64 {
    store
        .connection()
        .unwrap()
        .query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get(0))
        .unwrap()
}

#[test]
fn mailbox_relay_review_home_wake_keeps_original_enrollment_through_reopen_and_retry() {
    let (_root, path, store) = store();
    let (relay, peer) = envelope(&store);
    let receipt = store
        .append_mailbox_relay(&relay, &peer, || Ok(()), |_| Ok(()))
        .unwrap();
    drop(store);
    let store = MailboxStore::open(&path).unwrap();
    let mut reconnect = peer.clone();
    reconnect.record_generation += 1;
    reconnect.transport_generation += 1;
    assert!(
        store
            .append_mailbox_relay(&relay, &reconnect, || Ok(()), |_| Ok(()))
            .unwrap()
            .duplicate
    );
    let original: String = store
        .connection()
        .unwrap()
        .query_row(
            "SELECT peer_json FROM mailbox_relay_wakes WHERE message_id=?1",
            [&receipt.message_id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        serde_json::from_str::<FederationPeerSnapshot>(&original).unwrap(),
        peer,
        "a duplicate may not rebase immutable admission evidence"
    );
    reconnect.enrollment_generation += 1;
    assert!(
        store
            .append_mailbox_relay(&relay, &reconnect, || Ok(()), |_| Ok(()))
            .is_err()
    );
    assert_eq!(count(&store, "mailbox_messages"), 1);
    store
        .connection()
        .unwrap()
        .execute("UPDATE mailbox_relay_wakes SET peer_json='{}'", [])
        .unwrap();
    drop(store);
    assert!(
        MailboxStore::open(&path).is_err(),
        "corrupt authority is not backfilled from current peer"
    );
}

#[test]
fn mailbox_relay_review_notification_duplicate_does_not_rebase_its_first_acceptance() {
    let (_root, path, store) = store();
    let (relay, peer) = envelope(&store);
    let mailbox = format!("mailbox-{}", Uuid::new_v4());
    store
        .remember_mailbox_relay(
            &relay.conversation,
            &mailbox,
            &["A".into(), "B".into()],
            || Ok(()),
        )
        .unwrap();
    let wake = MailboxRelayWake {
        version: MAILBOX_RELAY_VERSION,
        conversation: relay.conversation,
        sender: relay.target,
        target: relay.sender,
        mailbox_id: mailbox.clone(),
        message_id: format!("mailbox-message-{}", Uuid::new_v4()),
        sequence: 1,
        unread_count: 1,
        sender_name: "Peer".into(),
        topic: None,
    };
    store
        .receive_mailbox_relay_notification(&wake, &peer, false, || Ok(()))
        .unwrap();
    drop(store);
    let store = MailboxStore::open(&path).unwrap();
    let mut changed = peer.clone();
    changed.transport_generation += 1;
    changed.record_generation += 1;
    store
        .receive_mailbox_relay_notification(&wake, &changed, false, || Ok(()))
        .unwrap();
    let original = store
        .mailbox_relay_notification(&wake.target, &mailbox, 1)
        .unwrap()
        .unwrap();
    assert_eq!(original.peer, peer);
    changed.enrollment_generation += 1;
    assert!(
        store
            .receive_mailbox_relay_notification(&wake, &changed, false, || Ok(()))
            .is_err()
    );
    assert_eq!(count(&store, "mailbox_relay_notifications"), 1);
    store
        .connection()
        .unwrap()
        .execute_batch("ALTER TABLE mailbox_relay_notifications DROP COLUMN peer_json")
        .unwrap();
    drop(store);
    assert!(
        MailboxStore::open(&path).is_err(),
        "incomplete same-marker draft is not silently repaired"
    );
}

#[test]
fn mailbox_relay_ack_before_delayed_native_wake_survives_store_reload_without_unread_claim() {
    let (_root, path, store) = store();
    let (relay, peer) = envelope(&store);
    let mailbox = format!("mailbox-{}", Uuid::new_v4());
    let names = ["First".to_owned(), "Second".to_owned()];
    store
        .remember_mailbox_relay(&relay.conversation, &mailbox, &names, || Ok(()))
        .unwrap();
    store
        .mark_mailbox_relay_notification(&relay.sender, &mailbox, 7, false, || Ok(()))
        .unwrap();
    drop(store);
    let store = MailboxStore::open(&path).unwrap();
    let wake = MailboxRelayWake {
        version: MAILBOX_RELAY_VERSION,
        conversation: relay.conversation.clone(),
        sender: relay.target,
        target: relay.sender,
        mailbox_id: mailbox,
        message_id: format!("mailbox-message-{}", Uuid::new_v4()),
        sequence: 7,
        unread_count: 4,
        sender_name: "Delayed peer".into(),
        topic: None,
    };
    let retained = store
        .receive_mailbox_relay_notification(&wake, &peer, false, || Ok(()))
        .unwrap();
    assert!(retained.acknowledged);
    assert!(
        !retained.handed_off,
        "acknowledgement never certifies an executor handoff"
    );
    assert_eq!(
        mailbox_relay_unread_wake(&retained).unwrap().unread_count,
        0
    );
    assert_eq!(
        count(&store, "mailbox_messages"),
        0,
        "only wake metadata lives at this receiver"
    );
}

#[test]
fn routine_handoff_cannot_cover_an_earlier_typed_wake_after_reload() {
    let (_root, path, store) = store();
    let (relay, peer) = envelope(&store);
    let mailbox = format!("mailbox-{}", Uuid::new_v4());
    store
        .remember_mailbox_relay(
            &relay.conversation,
            &mailbox,
            &["A".into(), "B".into()],
            || Ok(()),
        )
        .unwrap();
    for (sequence, typed) in [(1, false), (2, true), (3, false), (4, true), (5, false)] {
        let wake = MailboxRelayWake {
            version: MAILBOX_RELAY_VERSION,
            conversation: relay.conversation.clone(),
            sender: relay.target.clone(),
            target: relay.sender.clone(),
            mailbox_id: mailbox.clone(),
            message_id: format!("mailbox-message-{}", Uuid::new_v4()),
            sequence,
            unread_count: 1,
            sender_name: "Peer".into(),
            topic: None,
        };
        store
            .receive_mailbox_relay_notification(&wake, &peer, typed, || Ok(()))
            .unwrap();
    }
    // The three routine wakes were accepted in separate segments.
    store.connection().unwrap().execute(
        "UPDATE mailbox_relay_notifications SET queued=1 WHERE mailbox_id=?1 AND through_sequence IN (1,3,5)",
        [&mailbox],
    ).unwrap();
    store
        .mark_mailbox_relay_notification(&relay.sender, &mailbox, 5, false, || Ok(()))
        .unwrap();
    drop(store);
    let store = MailboxStore::open(&path).unwrap();
    store
        .mark_mailbox_relay_notification(&relay.sender, &mailbox, 5, true, || Ok(()))
        .unwrap();
    for (sequence, typed) in [(1, false), (2, true), (3, false), (4, true), (5, false)] {
        let retained = store
            .mailbox_relay_notification(&relay.sender, &mailbox, sequence)
            .unwrap()
            .unwrap();
        assert!(retained.acknowledged);
        assert_eq!(retained.typed_test_request, typed);
        assert_eq!(retained.handed_off, sequence == 5);
    }
    store
        .mark_mailbox_relay_notification(&relay.sender, &mailbox, 3, true, || Ok(()))
        .unwrap();
    assert!(
        !store
            .mailbox_relay_notification(&relay.sender, &mailbox, 1)
            .unwrap()
            .unwrap()
            .handed_off
    );
    assert!(
        store
            .mailbox_relay_notification(&relay.sender, &mailbox, 3)
            .unwrap()
            .unwrap()
            .handed_off
    );
}

#[test]
fn mailbox_relay_key_cannot_cross_the_existing_standalone_namespace_in_either_order() {
    let (_root, _path, store) = store();
    let (relay, peer) = envelope(&store);
    let raw = MailboxAppendInput {
        sender_session_id: relay.sender.native_session_id.clone(),
        sender_name: "Local".into(),
        target_session_id: "session-other".into(),
        target_name: "Other".into(),
        body: "old local send".into(),
        idempotency_key: relay.idempotency_key.clone(),
        topic: None,
        state_stamp: None,
    };
    store.append(&raw).unwrap();
    assert!(store.pin_mailbox_relay(&relay, &peer, || Ok(())).is_err());
    let mut relay = relay;
    relay.idempotency_key = "relay-first".into();
    store.pin_mailbox_relay(&relay, &peer, || Ok(())).unwrap();
    let mut raw = raw;
    raw.idempotency_key = relay.idempotency_key;
    assert!(store.append(&raw).is_err());
    assert_eq!(count(&store, "mailbox_messages"), 1);
}

#[test]
fn mailbox_relay_store_two_way_same_home_preserves_raw_history_and_receipt_isolation() {
    let (_root, _path, store) = store();
    let old = MailboxAppendInput {
        sender_session_id: "old-peer".into(),
        sender_name: "Old peer".into(),
        target_session_id: "session-1".into(),
        target_name: "Sender".into(),
        body: "untouched local history".into(),
        idempotency_key: "old-key".into(),
        topic: None,
        state_stamp: None,
    };
    let raw = store.append(&old).unwrap().receipt.clone();
    let (relay, peer) = envelope(&store);
    let sent = store
        .append_mailbox_relay(&relay, &peer, || Ok(()), |_| Ok(()))
        .unwrap();
    let mut reply = relay.clone();
    std::mem::swap(&mut reply.sender, &mut reply.target);
    std::mem::swap(&mut reply.sender_name, &mut reply.target_name);
    reply.message = "current build reply".into();
    reply.idempotency_key = "reply".into();
    let replied = store
        .append_mailbox_relay(&reply, &peer, || Ok(()), |_| Ok(()))
        .unwrap();
    assert_eq!(sent.mailbox_id, replied.mailbox_id);
    assert_eq!((sent.sequence, replied.sequence), (1, 2));
    assert_eq!(
        store
            .read_message("session-1", &raw.message_id)
            .unwrap()
            .body,
        "untouched local history"
    );
    assert!(
        store.read_message("session-1", &sent.message_id).is_err(),
        "raw id is not the relay principal"
    );
    let actor = relay.sender.participant_key();
    let page = store
        .read_range_with_issuance(&actor, &sent.mailbox_id, None, 50, true)
        .unwrap();
    assert_eq!(page.messages.len(), 1);
    assert_eq!(page.messages[0].body, "current build reply");
    let receipt = page.receipt.unwrap();
    assert!(
        store
            .acknowledge_page("session-1", &raw.mailbox_id, &receipt)
            .is_err()
    );
    store
        .acknowledge_page(&actor, &sent.mailbox_id, &receipt)
        .unwrap();
    assert_eq!(
        mailbox_processed_through(&store.connection().unwrap(), &raw.mailbox_id, "session-1")
            .unwrap(),
        0
    );
    assert_eq!(
        mailbox_processed_through(&store.connection().unwrap(), &sent.mailbox_id, &actor).unwrap(),
        2
    );
    assert_eq!(count(&store, "mailbox_relay_associations"), 1);
    assert_eq!(count(&store, "mailbox_relay_wakes"), 2);
}

#[test]
fn mailbox_relay_store_lost_reply_and_reload_reuse_original_append_and_wake() {
    let (_root, path, store) = store();
    let (relay, peer) = envelope(&store);
    assert!(
        store
            .pin_mailbox_relay(&relay, &peer, || Ok(()))
            .unwrap()
            .is_none()
    );
    let committed = store
        .append_mailbox_relay(&relay, &peer, || Ok(()), |_| Ok(()))
        .unwrap();
    drop(store); // Lost response: the metadata pin has no settled receipt yet.
    let reopened = MailboxStore::open(&path).unwrap();
    assert!(
        reopened
            .pin_mailbox_relay(&relay, &peer, || Ok(()))
            .unwrap()
            .is_none()
    );
    let duplicate = reopened
        .append_mailbox_relay(&relay, &peer, || Ok(()), |_| Ok(()))
        .unwrap();
    assert!(duplicate.duplicate);
    assert_eq!(duplicate.message_id, committed.message_id);
    assert_eq!(duplicate.mailbox_id, committed.mailbox_id);
    assert_eq!(count(&reopened, "mailbox_messages"), 1);
    assert_eq!(count(&reopened, "mailbox_relay_wakes"), 1);
    reopened
        .settle_mailbox_relay(&relay, &duplicate, || Ok(()))
        .unwrap();
    assert_eq!(
        reopened
            .pin_mailbox_relay(&relay, &peer, || Ok(()))
            .unwrap()
            .unwrap()
            .message_id,
        committed.message_id
    );
    let mut changed = relay.clone();
    changed.message.push_str(" changed");
    assert!(
        reopened
            .pin_mailbox_relay(&changed, &peer, || Ok(()))
            .is_err()
    );
    assert!(
        reopened
            .append_mailbox_relay(&changed, &peer, || Ok(()), |_| Ok(()))
            .is_err()
    );
    assert_eq!(count(&reopened, "mailbox_messages"), 1);
    validate_current_coordination_schema(&reopened.connection().unwrap()).unwrap();
}

#[test]
fn mailbox_relay_store_authority_failure_rolls_back_message_membership_wake_and_pin() {
    let (_root, _path, store) = store();
    let (relay, peer) = envelope(&store);
    assert!(
        store
            .append_mailbox_relay(
                &relay,
                &peer,
                || Err::<(), _>(relay_store_error("owner changed")),
                |_| Ok(())
            )
            .is_err()
    );
    for table in [
        "mailboxes",
        "mailbox_messages",
        "mailbox_relay_associations",
        "mailbox_relay_wakes",
    ] {
        assert_eq!(count(&store, table), 0, "{table}");
    }
    assert!(
        store
            .pin_mailbox_relay(&relay, &peer, || Err::<(), _>(relay_store_error(
                "owner changed"
            )))
            .is_err()
    );
    assert_eq!(count(&store, "mailbox_relay_intents"), 0);
    assert!(
        store
            .pin_mailbox_relay(&relay, &peer, || Ok(()))
            .unwrap()
            .is_none()
    );
}

#[test]
fn mailbox_relay_store_recreated_sender_target_peer_or_home_cannot_retarget_a_pin() {
    let (_root, _path, store) = store();
    let (relay, peer) = envelope(&store);
    store.pin_mailbox_relay(&relay, &peer, || Ok(())).unwrap();
    for mutation in ["sender", "target", "home"] {
        let mut changed = relay.clone();
        match mutation {
            "sender" => changed.sender.native_creation_id = Uuid::new_v4().to_string(),
            "target" => changed.target.native_creation_id = Uuid::new_v4().to_string(),
            "home" => changed.conversation.home.store_id = Uuid::new_v4().to_string(),
            _ => unreachable!(),
        }
        if mutation != "home" {
            changed.conversation = MailboxRelayConversation::new(
                relay.conversation.home.clone(),
                changed.sender.clone(),
                changed.target.clone(),
            )
            .unwrap();
        }
        assert!(
            store.pin_mailbox_relay(&changed, &peer, || Ok(())).is_err(),
            "{mutation}"
        );
    }
    let mut other_peer = peer;
    other_peer.enrollment_generation += 1;
    assert!(
        store
            .pin_mailbox_relay(&relay, &other_peer, || Ok(()))
            .is_err()
    );
    assert_eq!(count(&store, "mailbox_relay_intents"), 1);
    assert_eq!(count(&store, "mailbox_messages"), 0);
}

#[test]
fn mailbox_relay_store_replacement_home_refuses_before_append() {
    let (_root, _path, store) = store();
    let (relay, peer) = envelope(&store);
    let (_other, _other_path, replacement) = self::store();
    assert!(
        replacement
            .append_mailbox_relay(&relay, &peer, || Ok(()), |_| Ok(()))
            .is_err()
    );
    assert_eq!(count(&replacement, "mailbox_messages"), 0);
    assert_eq!(count(&replacement, "mailbox_relay_associations"), 0);
}

#[test]
fn mailbox_relay_pin_allows_only_connection_accounting_to_advance_not_enrollment_material() {
    let (_root, _path, store) = store();
    let (relay, peer) = envelope(&store);
    store.pin_mailbox_relay(&relay, &peer, || Ok(())).unwrap();
    let mut connected = peer.clone();
    connected.transport_generation += 1;
    connected.record_generation += 1;
    assert!(
        !peer.same_transport_as(&connected),
        "shared transport admission stays exact"
    );
    assert!(same_mailbox_relay_enrollment(&peer, &connected));
    store
        .pin_mailbox_relay(&relay, &connected, || Ok(()))
        .unwrap();
    for mutation in [
        "enrollment",
        "capability",
        "endpoint",
        "host",
        "central",
        "revoked",
    ] {
        let mut changed = connected.clone();
        match mutation {
            "enrollment" => changed.enrollment_generation += 1,
            "capability" => changed.pair_capability_ref = "replacement-pair".into(),
            "endpoint" => changed.endpoint.ssh_port += 1,
            "host" => changed.peer.host_generation += 1,
            "central" => changed.central.host_generation += 1,
            "revoked" => changed.membership = FederationMembershipState::Revoked,
            _ => unreachable!(),
        }
        assert!(
            !same_mailbox_relay_enrollment(&peer, &changed),
            "{mutation}"
        );
        assert!(
            store
                .pin_mailbox_relay(&relay, &changed, || Ok(()))
                .is_err(),
            "{mutation}"
        );
    }
    assert_eq!(
        store
            .mailbox_relay_intent(&relay.sender.native_session_id, &relay.idempotency_key)
            .unwrap()
            .unwrap()
            .1,
        peer,
        "logical recovery never rewrites the original pin provenance"
    );
}

#[test]
fn mailbox_relay_conversations_and_pending_capacity_stay_bounded_with_large_settled_history() {
    let (_root, path, store) = store();
    let (base_relay, peer) = envelope(&store);
    let store_id = mailbox_relay_store_id(&store.connection().unwrap()).unwrap();

    // Seed two settled conversations (persisted in mailbox_relay_associations)
    // plus one unrelated settled conversation.
    let mut second_relay = base_relay.clone();
    second_relay.target.native_session_id = "session-2".into();
    second_relay.target.native_creation_id = Uuid::new_v4().to_string();
    second_relay.conversation = MailboxRelayConversation::new(
        base_relay.conversation.home.clone(),
        second_relay.sender.clone(),
        second_relay.target.clone(),
    )
    .unwrap();

    let mut unrelated_relay = base_relay.clone();
    unrelated_relay.sender.native_session_id = "session-other-local".into();
    unrelated_relay.sender.native_creation_id = Uuid::new_v4().to_string();
    unrelated_relay.conversation = MailboxRelayConversation::new(
        base_relay.conversation.home.clone(),
        unrelated_relay.sender.clone(),
        unrelated_relay.target.clone(),
    )
    .unwrap();

    let mut pending_only_relay = base_relay.clone();
    pending_only_relay.target.native_session_id = "session-pending-only".into();
    pending_only_relay.target.native_creation_id = Uuid::new_v4().to_string();
    pending_only_relay.conversation = MailboxRelayConversation::new(
        base_relay.conversation.home.clone(),
        pending_only_relay.sender.clone(),
        pending_only_relay.target.clone(),
    )
    .unwrap();
    pending_only_relay.idempotency_key = "pending-only-key".into();

    // Pin and settle one real message per settled conversation so associations exist.
    let mut seed_receipt = None;
    for (idx, relay) in [&base_relay, &second_relay, &unrelated_relay]
        .into_iter()
        .enumerate()
    {
        let mut first = relay.clone();
        first.idempotency_key = format!("seed-settled-{idx}");
        assert!(
            store
                .pin_mailbox_relay(&first, &peer, || Ok(()))
                .unwrap()
                .is_none()
        );
        let receipt = store
            .append_mailbox_relay(&first, &peer, || Ok(()), |_| Ok(()))
            .unwrap();
        store
            .settle_mailbox_relay(&first, &receipt, || Ok(()))
            .unwrap();
        if idx == 0 {
            seed_receipt = Some(receipt);
        }
    }
    let seed_receipt = seed_receipt.unwrap();
    let seed_receipt_json = serde_json::to_string(&seed_receipt).unwrap();
    // Seed two adjacent ordinary inbound messages targeting `base_relay.sender`
    // (which lives on THIS store) and admit real target-side wake notifications
    // for both sequences so `read_message_op` exercises populated home AND
    // target progress lookups (`mailbox_relay_association`,
    // `mailbox_relay_notification`, and multi-sequence recursive expansion in
    // `MailboxRelayWakeSegment::read`) against the same 200 -> 4,000-row store.
    let mut inbound_first = base_relay.clone();
    inbound_first.sender = base_relay.target.clone();
    inbound_first.target = base_relay.sender.clone();
    inbound_first.idempotency_key = "seed-inbound-target-progress-1".into();
    let inbound_first_receipt = store
        .append_mailbox_relay(&inbound_first, &peer, || Ok(()), |_| Ok(()))
        .unwrap();
    let inbound_first_seq = inbound_first_receipt.sequence;
    let inbound_first_wake = MailboxRelayWake {
        version: MAILBOX_RELAY_VERSION,
        conversation: base_relay.conversation.clone(),
        sender: inbound_first.sender.clone(),
        target: inbound_first.target.clone(),
        mailbox_id: inbound_first_receipt.mailbox_id.clone(),
        message_id: inbound_first_receipt.message_id.clone(),
        sequence: inbound_first_seq,
        unread_count: 1,
        sender_name: "Mac root".into(),
        topic: Some("Build".into()),
    };
    store
        .receive_mailbox_relay_notification(&inbound_first_wake, &peer, false, || Ok(()))
        .unwrap();

    let mut inbound_relay = inbound_first.clone();
    inbound_relay.idempotency_key = "seed-inbound-target-progress-2".into();
    let inbound_receipt = store
        .append_mailbox_relay(&inbound_relay, &peer, || Ok(()), |_| Ok(()))
        .unwrap();
    let inbound_message_id = inbound_receipt.message_id.clone();
    let inbound_wake = MailboxRelayWake {
        version: MAILBOX_RELAY_VERSION,
        conversation: base_relay.conversation.clone(),
        sender: inbound_relay.sender.clone(),
        target: inbound_relay.target.clone(),
        mailbox_id: inbound_receipt.mailbox_id.clone(),
        message_id: inbound_receipt.message_id.clone(),
        sequence: inbound_receipt.sequence,
        unread_count: 2,
        sender_name: "Mac root".into(),
        topic: Some("Build".into()),
    };
    store
        .receive_mailbox_relay_notification(&inbound_wake, &peer, false, || Ok(()))
        .unwrap();
    assert_eq!(inbound_receipt.sequence, inbound_first_seq + 1);
    store
        .connection()
        .unwrap()
        .execute(
            "UPDATE mailbox_relay_notifications SET queued=1 WHERE mailbox_id=?1 AND target_key=?2 AND through_sequence IN (?3, ?4)",
            rusqlite::params![
                inbound_receipt.mailbox_id,
                base_relay.sender.participant_key(),
                inbound_first_seq,
                inbound_receipt.sequence
            ],
        )
        .unwrap();
    // Pin one unsettled conversation that has no association row yet.
    assert!(
        store
            .pin_mailbox_relay(&pending_only_relay, &peer, || Ok(()))
            .unwrap()
            .is_none()
    );

    let insert_settled_history = |start: usize, end: usize| {
        let mut connection = store.connection().unwrap();
        let tx = connection.transaction().unwrap();
        let sender_key = base_relay.sender.participant_key();
        let conv_json = serde_json::to_string(&base_relay.conversation).unwrap();
        let peer_json = serde_json::to_string(&peer).unwrap();
        let digest = base_relay.digest().unwrap();
        let mut stmt = tx
            .prepare_cached(
                "INSERT INTO mailbox_relay_intents(
                   sender_key, owner_session_id, idempotency_key, record_version,
                   request_digest, conversation_json, peer_json, receipt_json,
                   created_at, requested_target
                 ) VALUES(?1, ?2, ?3, 1, ?4, ?5, ?6, ?7, '2026-12-01T00:00:00Z', 'target')",
            )
            .unwrap();
        for i in start..end {
            stmt.execute(rusqlite::params![
                sender_key,
                base_relay.sender.native_session_id,
                format!("settled-history-{i}"),
                digest,
                conv_json,
                peer_json,
                seed_receipt_json,
            ])
            .unwrap();
        }
        drop(stmt);
        tx.commit().unwrap();
    };

    let measure_vm_steps = |sql: &str| -> (i32, i32) {
        let connection = store.connection().unwrap();
        let c_sql = std::ffi::CString::new(sql).unwrap();
        let mut raw: *mut rusqlite::ffi::sqlite3_stmt = std::ptr::null_mut();
        // SAFETY: `connection.handle()` is exclusively borrowed under the mutex guard,
        // `c_sql` is NUL-terminated, and `raw` is finalized before returning.
        unsafe {
            let db = connection.handle();
            assert_eq!(
                rusqlite::ffi::sqlite3_prepare_v2(
                    db,
                    c_sql.as_ptr(),
                    -1,
                    &mut raw,
                    std::ptr::null_mut(),
                ),
                rusqlite::ffi::SQLITE_OK
            );
            loop {
                let rc = rusqlite::ffi::sqlite3_step(raw);
                if rc == rusqlite::ffi::SQLITE_DONE {
                    break;
                }
                assert_eq!(rc, rusqlite::ffi::SQLITE_ROW);
            }
            let vm_steps = rusqlite::ffi::sqlite3_stmt_status(
                raw,
                rusqlite::ffi::SQLITE_STMTSTATUS_VM_STEP,
                0,
            );
            let fullscan_steps = rusqlite::ffi::sqlite3_stmt_status(
                raw,
                rusqlite::ffi::SQLITE_STMTSTATUS_FULLSCAN_STEP,
                0,
            );
            assert_eq!(
                rusqlite::ffi::sqlite3_finalize(raw),
                rusqlite::ffi::SQLITE_OK
            );
            (vm_steps, fullscan_steps)
        }
    };

    let measure_cold_page_reads = |run_op: &dyn Fn(&MailboxStore)| -> (i32, Duration) {
        let cold_store = MailboxStore::open(&path).expect("reopen cold mailbox store");
        let flush_and_reset_misses = |store: &MailboxStore, flush_cache: bool| -> i32 {
            let connection = store.connection().expect("cold connection");
            if flush_cache {
                connection
                    .execute_batch("PRAGMA shrink_memory;")
                    .expect("flush sqlite page cache before cold measurement");
            }
            let mut miss = 0;
            let mut hiwtr = 0;
            // SAFETY: `connection.handle()` is exclusively borrowed under the mutex guard.
            unsafe {
                assert_eq!(
                    rusqlite::ffi::sqlite3_db_status(
                        connection.handle(),
                        rusqlite::ffi::SQLITE_DBSTATUS_CACHE_MISS,
                        &mut miss,
                        &mut hiwtr,
                        1,
                    ),
                    rusqlite::ffi::SQLITE_OK
                );
            }
            miss
        };
        let _ = flush_and_reset_misses(&cold_store, true);
        let started = std::time::Instant::now();
        run_op(&cold_store);
        let elapsed = started.elapsed();
        let page_reads = flush_and_reset_misses(&cold_store, false);
        (page_reads, elapsed)
    };
    let list_op = |target_store: &MailboxStore| {
        let listed = target_store
            .mailbox_relay_conversations(&base_relay.sender)
            .unwrap();
        assert_eq!(listed.len(), 3);
        let summaries = {
            let connection = target_store.connection().unwrap();
            mailbox_summaries_for_session_with_empty(
                &connection,
                &base_relay.sender.participant_key(),
                true,
            )
            .unwrap()
        };
        assert_eq!(summaries.len(), 2);
        let names = [
            base_relay.sender.native_session_id.clone(),
            base_relay.target.native_session_id.clone(),
        ];
        for summary in &summaries {
            let conversation = target_store
                .mailbox_relay_association(&base_relay.sender, &summary.id)
                .unwrap()
                .expect("association present for listed relay mailbox");
            // Match production `list_native_mailbox_relays` (`src/mailbox_relay_routes.rs:670`),
            // which persists/refreshes the association via `remember_mailbox_relay` per row.
            target_store
                .remember_mailbox_relay(&conversation, &summary.id, &names, || Ok(()))
                .unwrap();
        }
    };
    let read_message_op = |target_store: &MailboxStore| {
        let listed = target_store
            .mailbox_relay_conversations(&base_relay.sender)
            .unwrap();
        assert!(
            listed
                .iter()
                .any(|conv| conv.home == base_relay.conversation.home)
        );
        let mut message = target_store
            .read_message(&base_relay.sender.participant_key(), &inbound_message_id)
            .unwrap();
        assert_eq!(message.id, inbound_message_id);
        let associated = target_store
            .mailbox_relay_association(&base_relay.sender, &message.mailbox_id)
            .unwrap()
            .expect("association present for seeded message");
        assert_eq!(associated.home, base_relay.conversation.home);
        target_store
            .attach_mailbox_relay_home_progress(&mut message)
            .unwrap();
        // Match production `attach_native_mailbox_relay_progress` ->
        // `observe_native_mailbox_relay_target` (`src/mailbox_relay_progress.rs:120-156`)
        // on the populated recipient (`base_relay.sender`) and assert the
        // decoded notification and computed wake segment.
        let target_associated = target_store
            .mailbox_relay_association(&base_relay.sender, &message.mailbox_id)
            .unwrap()
            .expect("target association present for seeded inbound message");
        assert_eq!(target_associated, base_relay.conversation);
        let notification = target_store
            .mailbox_relay_notification(&base_relay.sender, &message.mailbox_id, message.sequence)
            .unwrap()
            .expect("populated recipient notification present");
        assert_eq!(notification.wake.message_id, inbound_message_id);
        assert_eq!(notification.wake.sequence, message.sequence);
        assert!(notification.queued);
        let segment = {
            let connection = target_store.connection().unwrap();
            MailboxRelayWakeSegment::read(
                &connection,
                &base_relay.sender,
                &message.mailbox_id,
                message.sequence,
            )
            .unwrap()
        };
        assert!(
            segment.contains(inbound_first_seq) && segment.contains(message.sequence),
            "computed wake segment must expand from the anchor across adjacent ordinary notifications ({inbound_first_seq} and {})",
            message.sequence
        );
        assert!(
            !segment.contains(0),
            "computed wake segment must remain bounded above zero"
        );
    };
    let admit_op = |key: &str| {
        let mut admit_relay = base_relay.clone();
        admit_relay.idempotency_key = key.to_owned();
        let peer_clone = peer.clone();
        let sender_session = base_relay.sender.native_session_id.clone();
        let key_owned = key.to_owned();
        move |target_store: &MailboxStore| {
            // Match production native send admission (`src/mailbox_relay_routes.rs:349`),
            // which checks retained intent lookup before `pin_mailbox_relay`.
            assert!(
                target_store
                    .mailbox_relay_intent(&sender_session, &key_owned)
                    .unwrap()
                    .is_none()
            );
            assert!(
                target_store
                    .pin_mailbox_relay(&admit_relay, &peer_clone, || Ok(()))
                    .unwrap()
                    .is_none()
            );
        }
    };
    let measure_repeated_cold = |runs: usize, run_op: &dyn Fn(&MailboxStore)| -> (i32, Duration) {
        let mut max_pages = 0;
        let mut durations = Vec::with_capacity(runs);
        for _ in 0..runs {
            let (pages, dur) = measure_cold_page_reads(run_op);
            max_pages = max_pages.max(pages);
            durations.push(dur);
        }
        durations.sort();
        (max_pages, durations[durations.len() / 2])
    };
    let measure_repeated_admit = |prefix: &str, runs: usize| -> (i32, Duration) {
        let mut max_pages = 0;
        let mut durations = Vec::with_capacity(runs);
        for idx in 0..runs {
            let key = format!("{prefix}-{idx}");
            let op = admit_op(&key);
            let (pages, dur) = measure_cold_page_reads(&op);
            max_pages = max_pages.max(pages);
            durations.push(dur);
            // Settle each benchmarked admission so pending count stays at 1.
            let mut admit_relay = base_relay.clone();
            admit_relay.idempotency_key = key;
            let receipt = store
                .append_mailbox_relay(&admit_relay, &peer, || Ok(()), |_| Ok(()))
                .unwrap();
            store
                .settle_mailbox_relay(&admit_relay, &receipt, || Ok(()))
                .unwrap();
        }
        durations.sort();
        (max_pages, durations[durations.len() / 2])
    };

    // Baseline with 200 settled rows, then grow settled history 20x to 4,000 rows.
    insert_settled_history(0, 200);
    let (cap_steps_200, cap_scans_200) =
        measure_vm_steps(MAILBOX_RELAY_PENDING_INTENT_CAPACITY_REACHED_SQL);
    let (conv_steps_200, _) = measure_vm_steps(MAILBOX_RELAY_CONVERSATIONS_SQL);
    let (list_pages_200, list_dur_200) = measure_repeated_cold(5, &list_op);
    let (read_pages_200, read_dur_200) = measure_repeated_cold(5, &read_message_op);
    let (admit_pages_200, admit_dur_200) = measure_repeated_admit("admit-bench-200", 5);

    insert_settled_history(200, 4_000);
    let (cap_steps_4000, cap_scans_4000) =
        measure_vm_steps(MAILBOX_RELAY_PENDING_INTENT_CAPACITY_REACHED_SQL);
    let (conv_steps_4000, _) = measure_vm_steps(MAILBOX_RELAY_CONVERSATIONS_SQL);
    let (full_table_scan_pages_4000, _) =
        measure_cold_page_reads(&|target_store: &MailboxStore| {
            let count: i64 = target_store
                .connection()
                .unwrap()
                .query_row(
                    "SELECT count(*) FROM mailbox_relay_intents WHERE length(receipt_json) >= 0",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert!(count >= 4_000, "expected >= 4000 settled rows, got {count}");
        });
    let (list_pages_4000, list_dur_4000) = measure_repeated_cold(5, &list_op);
    let (read_pages_4000, read_dur_4000) = measure_repeated_cold(5, &read_message_op);
    let (admit_pages_4000, admit_dur_4000) = measure_repeated_admit("admit-bench-4000", 5);

    assert_eq!(
        cap_steps_200, cap_steps_4000,
        "pending capacity check VM steps must be independent of settled history size"
    );
    assert_eq!(
        cap_scans_200, cap_scans_4000,
        "pending capacity check index steps must be independent of settled history size"
    );
    assert_eq!(
        conv_steps_200, conv_steps_4000,
        "conversation discovery VM steps must be independent of settled history size"
    );
    assert!(
        full_table_scan_pages_4000 >= 400,
        "4,000 settled relay rows should span >= 400 SQLite pages on a full table scan, got {full_table_scan_pages_4000}"
    );
    for (op_name, pages_200, pages_4000, dur_200, dur_4000) in [
        (
            "list",
            list_pages_200,
            list_pages_4000,
            list_dur_200,
            list_dur_4000,
        ),
        (
            "read_message",
            read_pages_200,
            read_pages_4000,
            read_dur_200,
            read_dur_4000,
        ),
        (
            "admit_intent",
            admit_pages_200,
            admit_pages_4000,
            admit_dur_200,
            admit_dur_4000,
        ),
    ] {
        assert!(
            pages_4000 <= 64,
            "{op_name} cold page reads at 4,000 settled rows must stay bounded (<= 64 pages vs {full_table_scan_pages_4000} full-table pages), got {pages_4000} (baseline@200={pages_200})"
        );
        assert!(
            pages_4000 <= pages_200 + 16,
            "{op_name} cold page reads must not scale linearly with 20x settled history growth: 200 rows={pages_200}, 4,000 rows={pages_4000} (full scan={full_table_scan_pages_4000})"
        );
        // Compare repeated median latency at 4,000 rows against 200 rows
        // (with a modest 50ms noise floor for loaded CI hosts).
        let latency_ceiling = (dur_200 * 5).max(Duration::from_millis(50));
        assert!(
            dur_4000 <= latency_ceiling,
            "{op_name} median latency at 4,000 settled rows ({dur_4000:?}) must stay bounded relative to 200 rows ({dur_200:?}, ceiling={latency_ceiling:?})"
        );
    }

    // Membership and deduplication remain exact across settled associations + pending intents.
    let conversations = store
        .mailbox_relay_conversations(&base_relay.sender)
        .unwrap();
    let expected = BTreeSet::from([
        base_relay.conversation.pair_key(),
        second_relay.conversation.pair_key(),
        pending_only_relay.conversation.pair_key(),
    ]);
    let actual = conversations
        .iter()
        .map(MailboxRelayConversation::pair_key)
        .collect::<BTreeSet<_>>();
    assert_eq!(actual, expected);
    assert_eq!(conversations.len(), 3, "duplicates must be collapsed");
    assert_eq!(
        mailbox_relay_store_id(&store.connection().unwrap()).unwrap(),
        store_id
    );

    // Exact 1024 pending-capacity boundary holds despite 2,500 settled rows in the table:
    // 1 pending intent already exists (`pending_only_relay`), so 1,023 more must succeed,
    // the 1,025th pending intent must fail with Capacity, and settling one frees a slot.
    {
        let mut connection = store.connection().unwrap();
        let tx = connection.transaction().unwrap();
        let sender_key = base_relay.sender.participant_key();
        let conv_json = serde_json::to_string(&base_relay.conversation).unwrap();
        let peer_json = serde_json::to_string(&peer).unwrap();
        let digest = base_relay.digest().unwrap();
        let mut stmt = tx
            .prepare_cached(
                "INSERT INTO mailbox_relay_intents(
                   sender_key, owner_session_id, idempotency_key, record_version,
                   request_digest, conversation_json, peer_json, receipt_json,
                   created_at, requested_target
                 ) VALUES(?1, ?2, ?3, 1, ?4, ?5, ?6, NULL, '2026-12-01T00:00:00Z', 'target')",
            )
            .unwrap();
        for i in 0..1022 {
            stmt.execute(rusqlite::params![
                sender_key,
                base_relay.sender.native_session_id,
                format!("bulk-pending-{i}"),
                digest,
                conv_json,
                peer_json,
            ])
            .unwrap();
        }
        drop(stmt);
        tx.commit().unwrap();
    }
    // 1 + 1022 = 1023 pending so far -> #1024 must succeed.
    let mut intent_1024 = base_relay.clone();
    intent_1024.idempotency_key = "pending-1024".into();
    assert!(
        store
            .pin_mailbox_relay(&intent_1024, &peer, || Ok(()))
            .unwrap()
            .is_none()
    );
    // 1024 pending now -> #1025 must be refused with Capacity.
    let mut intent_1025 = base_relay.clone();
    intent_1025.idempotency_key = "pending-1025".into();
    let err = store
        .pin_mailbox_relay(&intent_1025, &peer, || Ok(()))
        .unwrap_err();
    assert_eq!(
        err.downcast_ref::<MailboxStoreError>()
            .map(|error| error.kind),
        Some(MailboxStoreErrorKind::Capacity),
        "{err:#}"
    );
    // Settling intent #1024 drops pending back to 1023 -> #1025 now succeeds.
    let receipt_1024 = store
        .append_mailbox_relay(&intent_1024, &peer, || Ok(()), |_| Ok(()))
        .unwrap();
    store
        .settle_mailbox_relay(&intent_1024, &receipt_1024, || Ok(()))
        .unwrap();
    assert!(
        store
            .pin_mailbox_relay(&intent_1025, &peer, || Ok(()))
            .unwrap()
            .is_none()
    );
}

#[test]
fn mailbox_relay_settled_remote_home_send_remains_discoverable_on_sender_store() {
    // Separate sender (satellite) and remote-home (central) stores: settling on
    // the sender must keep the remote-home conversation discoverable without
    // scanning settled rows in mailbox_relay_intents.
    let (_sender_root, _sender_path, sender_store) = store();
    let (_home_root, _home_path, home_store) = store();

    let central = FederationHostIdentity {
        host_id: Uuid::new_v4().to_string(),
        host_generation: 1,
    };
    let satellite = federation_registry::peer(47004);
    let sender_store_id = mailbox_relay_store_id(&sender_store.connection().unwrap()).unwrap();
    let home_store_id = mailbox_relay_store_id(&home_store.connection().unwrap()).unwrap();

    let sender = MailboxRelayPrincipal {
        host: satellite.identity.clone(),
        store_id: sender_store_id,
        native_session_id: "session-sat-1".into(),
        native_creation_id: Uuid::new_v4().to_string(),
    };
    let target = MailboxRelayPrincipal {
        host: central.clone(),
        store_id: home_store_id.clone(),
        native_session_id: "session-central-1".into(),
        native_creation_id: Uuid::new_v4().to_string(),
    };
    let conversation = MailboxRelayConversation::new(
        MailboxRelayHome {
            host: central.clone(),
            store_id: home_store_id,
        },
        sender.clone(),
        target.clone(),
    )
    .unwrap();
    let sender_peer = FederationPeerSnapshot {
        local: satellite.identity.clone(),
        local_role: FederationRole::Satellite,
        central: central.clone(),
        peer: central.clone(),
        enrollment_generation: 1,
        record_generation: 1,
        transport_generation: 1,
        pair_capability_ref: satellite.pair_capability_ref.clone(),
        endpoint: satellite.endpoint.clone(),
        membership: FederationMembershipState::Active,
    };
    let home_peer = FederationPeerSnapshot {
        local: central.clone(),
        local_role: FederationRole::Central,
        central: central.clone(),
        peer: satellite.identity.clone(),
        enrollment_generation: 1,
        record_generation: 1,
        transport_generation: 1,
        pair_capability_ref: satellite.pair_capability_ref,
        endpoint: satellite.endpoint,
        membership: FederationMembershipState::Active,
    };
    let relay = MailboxRelayAppend {
        test_request: None,
        requested_target: "session-central-1".into(),
        conversation: conversation.clone(),
        sender: sender.clone(),
        target,
        sender_name: "Satellite root".into(),
        target_name: "Central root".into(),
        message: "remote-home send".into(),
        idempotency_key: "remote-home-send-1".into(),
        topic: Some("Remote".into()),
        state_stamp: None,
    };

    // 1. Pinned unsettled intent on sender makes the remote-home conversation discoverable.
    assert!(
        sender_store
            .pin_mailbox_relay(&relay, &sender_peer, || Ok(()))
            .unwrap()
            .is_none()
    );
    assert_eq!(
        sender_store.mailbox_relay_conversations(&sender).unwrap(),
        vec![conversation.clone()]
    );

    // 2. Append happens on the separate remote home store, then sender settles locally.
    let receipt = home_store
        .append_mailbox_relay(&relay, &home_peer, || Ok(()), |_| Ok(()))
        .unwrap();
    sender_store
        .settle_mailbox_relay(&relay, &receipt, || Ok(()))
        .unwrap();

    // 3. No unsettled intents remain on sender, yet the remote-home conversation
    //    is still discoverable via mailbox_relay_associations written by settlement.
    let pending: i64 = sender_store
        .connection()
        .unwrap()
        .query_row(
            "SELECT count(*) FROM mailbox_relay_intents WHERE receipt_json IS NULL",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(pending, 0);
    assert_eq!(
        sender_store.mailbox_relay_conversations(&sender).unwrap(),
        vec![conversation]
    );
}
