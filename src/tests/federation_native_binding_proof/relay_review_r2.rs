// Second-review counterexamples. Real disposable stores and authenticated
// loopback calls; the deliberately slow failure is fixture-only, not load proof.
use super::*;

pub(super) fn user_prompt(text: &str) -> SendMessageRequest {
    SendMessageRequest {
        text: text.into(),
        expanded_text: None,
        attachments: Vec::new(),
        source_session_id: None,
        source_mailbox: None,
    }
}

pub(super) fn set_federation_enabled(app: &AppState, enabled: bool) {
    let mut settings = app.inner.lock().unwrap().preferences.federation.clone();
    settings.enabled = enabled;
    app.configure_federation(settings).unwrap();
}

fn append_to_satellite(fixture: &Fixture, key: &str) -> (MailboxRelayAppend, MailboxAppendReceipt) {
    let sender = fixture
        .central
        .native_mailbox_relay_descriptor(&fixture.native)
        .unwrap();
    let target = fixture
        .satellite
        .native_mailbox_relay_descriptor(&fixture.native)
        .unwrap();
    let append = MailboxRelayAppend {
        test_request: None,
        requested_target: target.principal.participant_key(),
        conversation: MailboxRelayConversation::new(
            fixture.central.native_mailbox_relay_home().unwrap(),
            sender.principal.clone(),
            target.principal.clone(),
        )
        .unwrap(),
        sender: sender.principal,
        target: target.principal,
        sender_name: sender.name,
        target_name: target.name,
        message: "satellite routine body".into(),
        idempotency_key: key.into(),
        topic: None,
        state_stamp: None,
    };
    let receipt = serde_json::from_value(
        fixture
            .central
            .execute_mailbox_relay(
                MailboxRelayOperation::Send {
                    append: append.clone(),
                },
                &fixture.channel.current_lease().unwrap(),
                &append.sender.host,
            )
            .unwrap(),
    )
    .unwrap();
    (append, receipt)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mailbox_relay_review_r2_short_page_keeps_progress_after_slow_first_failure() {
    let _scope = TestTempRootDirectoryScope::repository_local();
    let fixture=Fixture::with_router(false,|router|router.layer(axum::middleware::from_fn(
        |request:axum::http::Request<axum::body::Body>,next:axum::middleware::Next|async move {
            if request.uri().path()!="/federation/v1/mailbox/relay" { return next.run(request).await; }
            let (parts,body)=request.into_parts();
            let bytes=axum::body::to_bytes(body,128*1024).await.unwrap();
            if serde_json::from_slice::<MailboxRelayRequest>(&bytes).is_ok_and(|request|matches!(request.operation,MailboxRelayOperation::Wake { .. })) {
                tokio::time::sleep(Duration::from_millis(2100)).await;
                return StatusCode::SERVICE_UNAVAILABLE.into_response();
            }
            next.run(axum::http::Request::from_parts(parts,axum::body::Body::from(bytes))).await
        }
    ))).await;
    let _handles = central_handle(&fixture);
    append_to_satellite(&fixture, "slow-first");
    let (healthy, receipt) = append_to_central(&fixture, "healthy-second");
    let progress = fixture.central.run_mailbox_relay_wake_batch(0, 0).await;
    assert!(
        progress.0 > 0,
        "a short page cut by the budget must retain the first attempted row"
    );
    fixture
        .central
        .run_mailbox_relay_wake_batch(progress.0, progress.1)
        .await;
    assert!(
        fixture
            .central
            .mailbox_store
            .mailbox_relay_notification(&healthy.target, &receipt.mailbox_id, receipt.sequence)
            .unwrap()
            .is_some(),
        "healthy work behind the failing target must be attempted on the next page"
    );
    fixture.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mailbox_relay_review_r2_ordinary_user_send_survives_a_refused_relay_head() {
    let _scope = TestTempRootDirectoryScope::repository_local();
    for refusal in ["disabled", "revoked", "missing"] {
        let fixture = Fixture::new(false).await;
        let _handles = central_handle(&fixture);
        append_to_central(&fixture, "head-before-ordinary-user");
        fixture.central.run_mailbox_relay_wake_batch(0, 0).await;
        let input = claude_input(&fixture);
        fixture.central.inner.lock().unwrap().sessions[0].orchestrator_auto_dispatch_blocked = true;
        match refusal {
            "disabled" => set_federation_enabled(&fixture.central, false),
            "revoked" => {
                let peer = fixture.channel.current_authority().unwrap();
                fixture
                    .central
                    .transition_federation_peer(&peer, FederationMembershipState::Revoked)
                    .unwrap();
            }
            _ => {
                fixture
                    .central
                    .mailbox_store
                    .connection()
                    .unwrap()
                    .execute("DELETE FROM mailbox_relay_notifications", [])
                    .unwrap();
            }
        }
        let result = fixture.central.dispatch_turn(
            &fixture.native,
            user_prompt("ordinary work remains available"),
        );
        assert!(
            result.is_ok(),
            "{refusal}: unrelated wake authority must not refuse ordinary admission: {:?}",
            result.as_ref().err()
        );
        if let Ok(
            DispatchTurnResult::Dispatched(dispatch)
            | DispatchTurnResult::DispatchedAfterQueue(dispatch),
        ) = result
        {
            deliver_turn_dispatch(&fixture.central, dispatch).unwrap();
            match recv_within_guard(&input, "ordinary prompt") {
                Ok(ClaudeRuntimeCommand::Prompt(prompt)) => {
                    assert_eq!(prompt.text, "ordinary work remains available")
                }
                _ => panic!("expected the ordinary user prompt, not another runtime command"),
            }
        }
        fixture.finish().await;
    }
}

async fn user_send_skips_refused_relay_behind_history(missing_metadata: bool, late_refusal: bool) {
    let _scope = TestTempRootDirectoryScope::repository_local();
    let fixture = Fixture::new(false).await;
    let _handles = central_handle(&fixture);
    let (append, receipt) = append_to_central(&fixture, "refused-relay-behind-history");
    fixture.central.run_mailbox_relay_wake_batch(0, 0).await;
    let input = claude_input(&fixture);
    let original_queue = {
        let mut inner = fixture.central.inner.lock().unwrap();
        let index = inner.find_session_index(&fixture.native).unwrap();
        let record = inner.session_mut_by_index(index).unwrap();
        assert_eq!(record.queued_prompts.len(), 1);
        let mut historical = record.queued_prompts[0].clone();
        historical.pending_prompt.id = "retained-historical-user".into();
        historical.pending_prompt.text = "historical input with unknown delivery".into();
        historical.pending_prompt.source = None;
        historical.source = QueuedPromptSource::User;
        historical.promotion_disposition_known = false;
        historical.engram_ordinary_handoff = true;
        record.queued_prompts.push_front(historical);
        assert_eq!(ordinary_queue_position(record), Some(1));
        assert_eq!(record.session.status, SessionStatus::Idle);
        assert!(!record.orchestrator_auto_dispatch_blocked);
        assert!(!queued_head_held_for_durability(record));
        serde_json::to_value(&record.queued_prompts).unwrap()
    };

    let app = fixture.central.clone();
    let peer = fixture.channel.current_authority().unwrap();
    let refuse = move || {
        if missing_metadata {
            app.mailbox_store
                .connection()
                .unwrap()
                .execute("DELETE FROM mailbox_relay_notifications", [])
                .unwrap();
        } else {
            app.transition_federation_peer(&peer, FederationMembershipState::Revoked)
                .unwrap();
        }
    };
    if late_refusal {
        TEST_MAILBOX_RELAY_AFTER_SEND_REVALIDATION.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(refuse));
        });
    } else {
        refuse();
    }

    let result = fixture
        .central
        .dispatch_turn(
            &fixture.native,
            user_prompt("fresh user after retained history"),
        )
        .expect("relay refusal must not reject a fresh ordinary user prompt");
    let dispatch = match result {
        DispatchTurnResult::Dispatched(dispatch)
        | DispatchTurnResult::DispatchedAfterQueue(dispatch) => dispatch,
        DispatchTurnResult::Queued => {
            panic!("fresh user input must start beside the refused relay")
        }
    };
    {
        let inner = fixture.central.inner.lock().unwrap();
        let record = &inner.sessions[inner.find_session_index(&fixture.native).unwrap()];
        assert_eq!(
            serde_json::to_value(&record.queued_prompts).unwrap(),
            original_queue,
            "both historical input and refused relay must remain unchanged and unpromoted"
        );
    }
    deliver_turn_dispatch(&fixture.central, dispatch).unwrap();
    match recv_within_guard(&input, "fresh ordinary user prompt") {
        Ok(ClaudeRuntimeCommand::Prompt(prompt)) => {
            assert_eq!(prompt.text, "fresh user after retained history");
        }
        _ => panic!("expected the fresh user prompt, never the refused relay or historical input"),
    }
    assert!(matches!(input.try_recv(), Err(mpsc::TryRecvError::Empty)));
    let retained = fixture
        .central
        .mailbox_store
        .mailbox_relay_notification(&append.target, &receipt.mailbox_id, receipt.sequence)
        .unwrap();
    if missing_metadata {
        assert!(
            retained.is_none(),
            "ordinary input must not fabricate relay metadata"
        );
    } else {
        let retained = retained.unwrap();
        assert!(!retained.acknowledged && !retained.handed_off);
    }
    fixture.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ordinary_user_skips_revoked_relay_behind_historical_queue_row() {
    user_send_skips_refused_relay_behind_history(false, false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ordinary_user_skips_missing_relay_metadata_behind_historical_queue_row() {
    user_send_skips_refused_relay_behind_history(true, false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ordinary_user_skips_relay_revoked_after_revalidation_behind_history() {
    user_send_skips_refused_relay_behind_history(false, true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ordinary_user_skips_relay_metadata_removed_after_revalidation_behind_history() {
    user_send_skips_refused_relay_behind_history(true, true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ordinary_user_waits_for_durability_held_relay_behind_history() {
    let _scope = TestTempRootDirectoryScope::repository_local();
    for missing_metadata in [false, true] {
        let fixture = Fixture::new(false).await;
        let _handles = central_handle(&fixture);
        let (append, receipt) = append_to_central(&fixture, "held-relay-behind-history");
        fixture.central.run_mailbox_relay_wake_batch(0, 0).await;
        let input = claude_input(&fixture);
        let (before, held_id, hold) = {
            let mut inner = fixture.central.inner.lock().unwrap();
            let index = inner.find_session_index(&fixture.native).unwrap();
            let record = inner.session_mut_by_index(index).unwrap();
            assert_eq!(record.queued_prompts.len(), 1);
            let mut historical = record.queued_prompts[0].clone();
            historical.pending_prompt.id = "historical-before-held-relay".into();
            historical.pending_prompt.source = None;
            historical.source = QueuedPromptSource::User;
            historical.promotion_disposition_known = false;
            historical.engram_ordinary_handoff = true;
            record.queued_prompts.push_front(historical);
            let selected = &record.queued_prompts[1];
            let held_id = selected.pending_prompt.id.clone();
            let hold = QueuedPromptDurabilityHold {
                wait_key: None,
                nonce: "unacknowledged-relay-fixture".into(),
                content: queued_prompt_durability_content(selected),
                failure: None,
                acknowledged: false,
            };
            record
                .queued_prompt_durability_holds
                .insert(held_id.clone(), hold.clone());
            assert_eq!(ordinary_queue_position(record), Some(1));
            assert!(!queued_head_held_for_durability(record));
            assert!(queued_prompt_held_for_durability(
                record,
                &record.queued_prompts[1]
            ));
            (record.queued_prompts.clone(), held_id, hold)
        };
        if missing_metadata {
            fixture
                .central
                .mailbox_store
                .connection()
                .unwrap()
                .execute("DELETE FROM mailbox_relay_notifications", [])
                .unwrap();
        } else {
            let peer = fixture.channel.current_authority().unwrap();
            fixture
                .central
                .transition_federation_peer(&peer, FederationMembershipState::Revoked)
                .unwrap();
        }
        assert!(matches!(
            fixture
                .central
                .dispatch_turn(&fixture.native, user_prompt("user behind a held relay"))
                .unwrap(),
            DispatchTurnResult::Queued
        ));
        assert!(matches!(input.try_recv(), Err(mpsc::TryRecvError::Empty)));
        {
            let inner = fixture.central.inner.lock().unwrap();
            let record = &inner.sessions[inner.find_session_index(&fixture.native).unwrap()];
            assert_eq!(record.session.status, SessionStatus::Idle);
            assert_eq!(record.queued_prompts.len(), before.len() + 1);
            let retained = record
                .queued_prompts
                .iter()
                .take(before.len())
                .collect::<Vec<_>>();
            assert_eq!(
                serde_json::to_value(retained).unwrap(),
                serde_json::to_value(before).unwrap()
            );
            assert_eq!(
                record.queued_prompt_durability_holds.get(&held_id),
                Some(&hold)
            );
            assert_eq!(
                record.queued_prompts.back().unwrap().pending_prompt.text,
                "user behind a held relay"
            );
        }
        let notification = fixture
            .central
            .mailbox_store
            .mailbox_relay_notification(&append.target, &receipt.mailbox_id, receipt.sequence)
            .unwrap();
        if missing_metadata {
            assert!(notification.is_none());
        } else {
            let notification = notification.unwrap();
            assert!(!notification.acknowledged && !notification.handed_off);
        }
        fixture.finish().await;
    }
}

// A prompt queued behind a refused relay carrier is durable queue state: the
// production delta persist must select its session, not only the synchronous
// full save tests otherwise fall back to.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mailbox_relay_review_r2_prompt_queued_behind_a_refused_carrier_reaches_the_delta_persist()
{
    use crate::tests::session_stamp_delta::DurableSessionSnapshot;
    let _scope = TestTempRootDirectoryScope::repository_local();
    let fixture = Fixture::new(false).await;
    let _handles = central_handle(&fixture);
    append_to_central(&fixture, "queued-behind-refused-carrier");
    fixture.central.run_mailbox_relay_wake_batch(0, 0).await;
    fixture.central.inner.lock().unwrap().sessions[0]
        .session
        .status = SessionStatus::Active;
    set_federation_enabled(&fixture.central, false);
    // Snapshot after the Send's queued-wake revalidation, which may itself
    // rewrite and stamp the carrier: only the queueing behind the refused
    // carrier, under the admission lock, is judged.
    let snapshot = Arc::new(Mutex::new(None::<DurableSessionSnapshot>));
    {
        let snapshot = snapshot.clone();
        let observed = fixture.central.clone();
        TEST_MAILBOX_RELAY_AFTER_SEND_REVALIDATION.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move || {
                *snapshot.lock().unwrap() = Some(DurableSessionSnapshot::take(&observed));
            }))
        });
    }

    assert!(matches!(
        fixture
            .central
            .dispatch_turn(
                &fixture.native,
                user_prompt("work behind a refused carrier")
            )
            .unwrap(),
        DispatchTurnResult::Queued
    ));

    {
        let inner = fixture.central.inner.lock().unwrap();
        let record = &inner.sessions[inner.find_session_index(&fixture.native).unwrap()];
        assert!(
            record
                .queued_prompts
                .iter()
                .any(|queued| queued.pending_prompt.text == "work behind a refused carrier")
        );
    }
    snapshot
        .lock()
        .unwrap()
        .take()
        .expect("the Send revalidated its queued wakes")
        .assert_changes_reach_the_delta(&fixture.central);
    fixture.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mailbox_relay_review_r2_authority_return_redrives_retained_head_and_following_user_work() {
    let _scope = TestTempRootDirectoryScope::repository_local();
    let fixture = Fixture::new(false).await;
    let _handles = central_handle(&fixture);
    append_to_central(&fixture, "redrive-without-new-mail");
    fixture.central.run_mailbox_relay_wake_batch(0, 0).await;
    let input = claude_input(&fixture);
    fixture.central.inner.lock().unwrap().sessions[0]
        .session
        .status = SessionStatus::Active;
    assert!(matches!(
        fixture
            .central
            .dispatch_turn(&fixture.native, user_prompt("work behind the relay"))
            .unwrap(),
        DispatchTurnResult::Queued
    ));
    set_federation_enabled(&fixture.central, false);
    assert!(
        fixture
            .central
            .finish_turn_ok_if_runtime_matches(
                &fixture.native,
                &RuntimeToken::Claude("relay-review-authority".into())
            )
            .is_ok()
    );
    set_federation_enabled(&fixture.central, true);
    // This message is already durable at its home. The unchanged enrollment
    // permits its local retained wake once policy is enabled again.
    fixture.central.run_mailbox_relay_wake_batch(0, 0).await;
    assert!(
        matches!(input.try_recv(), Ok(ClaudeRuntimeCommand::Prompt(_))),
        "restoring local policy must re-drive the retained head without verification or a new send"
    );
    fixture
        .central
        .finish_turn_ok_if_runtime_matches(
            &fixture.native,
            &RuntimeToken::Claude("relay-review-authority".into()),
        )
        .unwrap();
    match recv_within_guard(&input, "following user work") {
        Ok(ClaudeRuntimeCommand::Prompt(prompt)) => {
            assert_eq!(prompt.text, "work behind the relay")
        }
        _ => panic!("expected following user work, not another runtime command"),
    }
    fixture.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mailbox_relay_review_r2_remote_home_reconnect_redrives_without_new_mail() {
    let _scope = TestTempRootDirectoryScope::repository_local();
    let fixture = Fixture::new(false).await;
    let _central_handle = central_handle(&fixture);
    let channel = fixture.channel.clone();
    let checked = channel.clone();
    let mut home_server = DomainServer::start(federation_router(
        channel,
        Arc::new(move || checked.current_authority().map(|_| ())),
    ))
    .await;
    let channel = fixture.satellite_channel.clone();
    let checked = channel.clone();
    let rpc = FederationRpcClient::new(
        home_server.port,
        channel.clone(),
        Arc::new(move || checked.current_authority().map(|_| ())),
    )
    .unwrap();
    let _satellite_handle = RelayHandleGuard(vec![fixture.satellite.clone()]);
    fixture
        .satellite
        .federation_peer_handles
        .lock()
        .unwrap()
        .insert(
            channel.snapshot.peer.host_id.clone(),
            Arc::new(FederationPeerHandle { channel, rpc }),
        );
    fixture.satellite.inner.lock().unwrap().sessions[0].orchestrator_auto_dispatch_blocked = true;
    let (append, receipt) = append_to_satellite(&fixture, "remote-home-reconnect");
    fixture.central.run_mailbox_relay_wake_batch(0, 0).await;
    assert_eq!(
        fixture.satellite.inner.lock().unwrap().sessions[0]
            .queued_prompts
            .len(),
        1
    );
    let input = claude_input_for(&fixture.satellite, &fixture.native);
    fixture.satellite.inner.lock().unwrap().sessions[0]
        .session
        .status = SessionStatus::Active;
    assert!(matches!(
        fixture
            .satellite
            .dispatch_turn(&fixture.native, user_prompt("satellite user behind relay"))
            .unwrap(),
        DispatchTurnResult::Queued
    ));
    let prior_membership = fixture
        .satellite
        .federation_peer_snapshot(&fixture.satellite_channel.snapshot.peer.host_id)
        .unwrap()
        .membership;
    // Drop the actual proof owners, not enrollment or a mocked availability bit.
    // The runtime's completion occurs while the remote home has no current lease.
    drop(fixture.attested.lock().unwrap().take());
    assert!(
        fixture
            .satellite
            .finish_turn_ok_if_runtime_matches(
                &fixture.native,
                &RuntimeToken::Claude("relay-review-authority".into())
            )
            .is_ok()
    );
    fixture.satellite.run_mailbox_relay_wake_batch(0, 0).await;
    assert!(matches!(input.try_recv(), Err(mpsc::TryRecvError::Empty)));
    fixture.reconnect().await;
    // A fresh proof retains membership; the actual current lease at the same
    // enrollment restores this remote-home wake without another ceremony.
    let central = fixture
        .satellite
        .federation_peer_snapshot(&fixture.satellite_channel.snapshot.peer.host_id)
        .unwrap();
    assert_eq!(central.membership, prior_membership);
    let notification = fixture
        .satellite
        .mailbox_store
        .mailbox_relay_notification(&append.target, &receipt.mailbox_id, receipt.sequence)
        .unwrap()
        .unwrap();
    assert!(
        !notification.handed_off && notification.queued,
        "a refused remote-home carrier must still be retained, not handed off"
    );
    fixture
        .satellite
        .mailbox_relay_dispatch_authority(&notification.wake, notification.peer.clone(), None)
        .expect("reconnected retained wake must have current authority");
    fixture
        .satellite
        .mailbox_relay_peer(&append.target, &append.conversation)
        .expect("reconnected home route must use the current lease");
    fixture.satellite.run_mailbox_relay_wake_batch(0, 0).await;
    assert!(
        matches!(input.try_recv(), Ok(ClaudeRuntimeCommand::Prompt(_))),
        "a fresh mutual proof must re-drive the existing remote-home carrier"
    );
    fixture
        .satellite
        .finish_turn_ok_if_runtime_matches(
            &fixture.native,
            &RuntimeToken::Claude("relay-review-authority".into()),
        )
        .unwrap();
    match recv_within_guard(&input, "satellite user after reconnect") {
        Ok(ClaudeRuntimeCommand::Prompt(prompt)) => {
            assert_eq!(prompt.text, "satellite user behind relay")
        }
        _ => panic!("expected following satellite user prompt"),
    }
    home_server.finish().await;
    fixture.finish().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mailbox_relay_review_r2_reserved_review_topic_is_refused_before_public_append() {
    let _scope = TestTempRootDirectoryScope::repository_local();
    let fixture = Fixture::new(false).await;
    let _handles = central_handle(&fixture);
    let (append, receipt) = append_to_central(&fixture, "establish-routine-conversation");
    let request=serde_json::from_value::<SendMailboxApiRequest>(json!({"targetSessionId":append.sender.participant_key(),"message":"must remain readable routine mail","idempotencyKey":"reserved-topic-refusal","topic":"delegation-review-result/v1"})).unwrap();
    let result = send_mailbox_message(
        AxumPath(fixture.native.clone()),
        State(fixture.central.clone()),
        Json(request),
    )
    .await;
    assert_eq!(
        result
            .err()
            .expect("reserved internal topic is not routine mail")
            .status,
        StatusCode::BAD_REQUEST
    );
    let latest: u64 = fixture
        .central
        .mailbox_store
        .connection()
        .unwrap()
        .query_row(
            "SELECT coalesce(max(sequence),0) FROM mailbox_messages WHERE mailbox_id=?1",
            [receipt.mailbox_id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(latest, 1, "refusal must precede append and wake creation");
    fixture.finish().await;
}
