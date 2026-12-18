//! Durable neutral mailbox integration coverage.
//!
//! These tests pin commit-before-notify, metadata-only wake-up, retry
//! idempotency, and persist-worker independence without timing or subprocesses.

use super::*;

#[path = "mailbox_test_request.rs"]
pub(super) mod test_request;
#[path = "mailbox_test_request_settlement.rs"]
mod test_request_settlement;

pub(super) fn mailbox_test_state() -> (AppState, String, String) {
    let base = test_app_state();
    let coordination_path = resolve_coordination_persistence_path(base.persistence_path.as_ref());
    let state = AppState {
        mailbox_store: Arc::new(
            MailboxStore::open(&coordination_path).expect("mailbox test store should open"),
        ),
        ..base
    };
    let sender_id = test_session_id(&state, Agent::Codex);
    let target_id = test_session_id(&state, Agent::Claude);
    {
        let mut inner = state.inner.lock().expect("state mutex poisoned");
        let sender_index = inner
            .find_session_index(&sender_id)
            .expect("sender should exist");
        inner.sessions[sender_index].session.name = "Sol".to_owned();
        let target_index = inner
            .find_session_index(&target_id)
            .expect("target should exist");
        inner.sessions[target_index].session.name = "Fable".to_owned();
        // A busy target deterministically queues the compact wake-up prompt and
        // never starts a real agent runtime.
        inner.sessions[target_index].session.status = SessionStatus::Active;
    }
    (state, sender_id, target_id)
}

fn mailbox_send_request(target_session_id: &str) -> SendMailboxMessageRequest {
    SendMailboxMessageRequest {
        target_session_id: target_session_id.to_owned(),
        message: "The durable body must never enter the target prompt.".to_owned(),
        idempotency_key: "sol-send-1".to_owned(),
        topic: Some("architecture".to_owned()),
        state_stamp: Some("rev-9".to_owned()),
        class: Some("routine".to_owned()),
    }
}

#[test]
fn mailbox_wake_exact_metadata_with_and_without_topic() {
    for topic in [None, Some("architecture")] {
        let (state, sender_id, target_id) = mailbox_test_state();
        let mut request = mailbox_send_request(&target_id);
        request.topic = topic.map(str::to_owned);
        let receipt = state
            .append_mailbox_message_and_notify(&sender_id, request)
            .unwrap();
        let inner = state.inner.lock().expect("state mutex poisoned");
        let target = &inner.sessions[inner.find_session_index(&target_id).unwrap()];
        let topic_line = topic.map_or(String::new(), |topic| format!("Topic: {topic}\n"));
        for protocol_text in [
            "First use",
            "termal_list_mailboxes",
            "If the TermAl MCP tools are unavailable",
            "TERMAL_CLI",
            "TERMAL_SESSION_ID",
            "TERMAL_BASE_URL",
            "expectedProcessedThrough",
            "mailbox read --after",
        ] {
            assert!(
                !target.queued_prompts[0]
                    .pending_prompt
                    .text
                    .contains(protocol_text)
            );
        }
        assert_eq!(
            target.queued_prompts[0].pending_prompt.text,
            format!(
                "[TermAl mailbox notification]\n\
                 Mailbox `{}` has 1 unread message(s). Latest inbound: #{} from Sol.\n\
                 {topic_line}Read: `termal_read_mailbox`; acknowledge after processing.",
                receipt.mailbox_id, receipt.sequence
            ),
            "a wake contains metadata and one pointer, not the body or protocol steps"
        );
    }
}

#[test]
fn mailbox_wake_coalescing_uses_latest_topic_and_unread_count() {
    assert_eq!(
        coalesce_and_cancel_wake(&[]),
        coalesce_and_cancel_wake(&["earlier-a", "earlier-b"])
    );
}

fn coalesce_and_cancel_wake(unknown: &[&str]) -> (usize, usize) {
    use crate::prompt_queue::TEST_RECEIPT_WORK;
    use crate::tests::prompt_delivery::native_waits::seed_unknowns;

    let (state, sender_id, target_id) = mailbox_test_state();
    {
        let mut inner = state.inner.lock().unwrap();
        let index = inner.find_session_index(&target_id).unwrap();
        seed_unknowns(&mut inner, index, &target_id, unknown, &Default::default());
        sync_pending_prompts(&mut inner.sessions[index]);
    }
    state
        .append_mailbox_message_and_notify(&sender_id, mailbox_send_request(&target_id))
        .unwrap();
    let mut request = mailbox_send_request(&target_id);
    request.idempotency_key = "new-topic".to_owned();
    request.topic = Some("review".to_owned());
    TEST_RECEIPT_WORK.set(0);
    let receipt = state
        .append_mailbox_message_and_notify(&sender_id, request)
        .unwrap();
    let merge_work = TEST_RECEIPT_WORK.get();
    let inner = state.inner.lock().expect("state mutex poisoned");
    let target = &inner.sessions[inner.find_session_index(&target_id).unwrap()];
    assert_eq!(target.queued_prompts.len(), 1);
    assert_eq!(
        target.queued_prompts[0].pending_prompt.text,
        format!(
            "[TermAl mailbox notification]\n\
             Mailbox `{}` has 2 unread message(s). Latest inbound: #2 from Sol.\n\
             Topic: review\n\
             Read: `termal_read_mailbox`; acknowledge after processing.",
            receipt.mailbox_id
        )
    );
    let id = target.queued_prompts[0].pending_prompt.id.clone();
    drop(inner);
    TEST_RECEIPT_WORK.set(0);
    state.cancel_queued_prompt(&target_id, &id).unwrap();
    let cancel_work = TEST_RECEIPT_WORK.get();
    let inner = state.inner.lock().unwrap();
    let target = &inner.sessions[inner.find_session_index(&target_id).unwrap()];
    assert!(target.session.pending_prompts.is_empty());
    assert_eq!(
        target
            .session
            .prompt_deliveries
            .iter()
            .filter(|view| view.disposition == PromptDeliveryDisposition::Ambiguous)
            .count(),
        unknown.len()
    );
    (merge_work, cancel_work)
}

#[test]
fn mailbox_wake_display_bounds_multiline_metadata_without_changing_durable_fields() {
    let (state, sender_id, target_id) = mailbox_test_state();
    let sender_name = format!("Sol\n{}", "s".repeat(180));
    let topic = format!("review\r\n{}", "ż".repeat(180));
    {
        let mut inner = state.inner.lock().expect("state mutex poisoned");
        let index = inner.find_session_index(&sender_id).unwrap();
        inner.sessions[index].session.name = sender_name.clone();
    }
    let mut request = mailbox_send_request(&target_id);
    request.topic = Some(topic.clone());
    let receipt = state
        .append_mailbox_message_and_notify(&sender_id, request)
        .unwrap();
    let stored = state
        .mailbox_store
        .read_message(&target_id, &receipt.message_id)
        .unwrap();
    assert_eq!(stored.sender_name, sender_name);
    assert_eq!(stored.topic, Some(topic));
    let inner = state.inner.lock().expect("state mutex poisoned");
    let target = &inner.sessions[inner.find_session_index(&target_id).unwrap()];
    assert_eq!(
        target.queued_prompts[0].pending_prompt.text,
        format!(
            "[TermAl mailbox notification]\n\
             Mailbox `{}` has 1 unread message(s). Latest inbound: #1 from Sol {}….\n\
             Topic: review {}…\n\
             Read: `termal_read_mailbox`; acknowledge after processing.",
            receipt.mailbox_id,
            "s".repeat(156),
            "ż".repeat(153)
        )
    );
}

#[test]
fn mailbox_wake_drops_control_and_format_characters_without_changing_durable_topic() {
    let (state, sender_id, target_id) = mailbox_test_state();
    let format_characters: String = (0x200b..=0x200f)
        .chain(0x202a..=0x202e)
        .chain(0x2060..=0x2064)
        .chain(0x2066..=0x2069)
        .chain([0xfeff])
        .map(|code_point| char::from_u32(code_point).expect("valid format code point"))
        .collect();
    let topic = format!("review{format_characters}\0\u{7}\u{7f}\u{9f}\t ready");
    {
        let mut inner = state.inner.lock().expect("state mutex poisoned");
        let index = inner.find_session_index(&sender_id).unwrap();
        inner.sessions[index].session.name = format!("S{format_characters}\0ol");
    }
    let mut request = mailbox_send_request(&target_id);
    request.topic = Some(topic.clone());
    let receipt = state
        .append_mailbox_message_and_notify(&sender_id, request)
        .expect("mailbox send should preserve durable metadata");
    let stored = state
        .mailbox_store
        .read_message(&target_id, &receipt.message_id)
        .expect("stored message should remain readable");
    assert_eq!(stored.topic, Some(topic));
    assert_eq!(stored.sender_name, format!("S{format_characters}\0ol"));
    let inner = state.inner.lock().expect("state mutex poisoned");
    let target = &inner.sessions[inner.find_session_index(&target_id).unwrap()];
    assert_eq!(
        target.queued_prompts[0].pending_prompt.text,
        format!(
            "[TermAl mailbox notification]\n\
             Mailbox `{}` has 1 unread message(s). Latest inbound: #1 from Sol.\n\
             Topic: review ready\n\
             Read: `termal_read_mailbox`; acknowledge after processing.",
            receipt.mailbox_id
        )
    );
}

#[test]
fn mailbox_wake_recovery_preserves_topic_at_each_query_boundary() {
    for query in ["current", "failed-delivery", "never-woken", "boot"] {
        let (state, sender_id, target_id) = mailbox_test_state();
        let mut receipts = Vec::new();
        for topic in ["original", "latest"] {
            receipts.push(
                state
                    .mailbox_store
                    .append(&MailboxAppendInput {
                        sender_session_id: sender_id.clone(),
                        sender_name: "Sol".to_owned(),
                        target_session_id: target_id.clone(),
                        target_name: "Fable".to_owned(),
                        body: "durable body, never a wake".to_owned(),
                        idempotency_key: topic.to_owned(),
                        topic: Some(topic.to_owned()),
                        state_stamp: None,
                    })
                    .unwrap(),
            );
        }
        let mailbox_id = &receipts[0].mailbox_id;
        let recovery = if query == "boot" {
            MailboxWakeupRecovery::AllUnreadAfterBoot
        } else {
            MailboxWakeupRecovery::NeverWoken
        };
        let wakeups = match query {
            "current" => vec![
                state
                    .mailbox_store
                    .unread_wakeup_for_mailbox(&target_id, mailbox_id)
                    .unwrap()
                    .unwrap(),
            ],
            "failed-delivery" => vec![
                state
                    .mailbox_store
                    .unread_wakeup_for_mailbox_through(&target_id, mailbox_id, 1)
                    .unwrap()
                    .unwrap(),
            ],
            _ => state
                .mailbox_store
                .wakeups_for_session(&target_id, recovery)
                .unwrap(),
        };
        assert_eq!(wakeups.len(), 1, "{query}");
        assert!(
            state
                .queue_mailbox_wakeups_for_session(&target_id, wakeups, recovery)
                .unwrap()
        );
        let (unread_count, latest_sequence, topic) = if query == "failed-delivery" {
            (1, 1, "original")
        } else {
            (2, 2, "latest")
        };
        let inner = state.inner.lock().expect("state mutex poisoned");
        let target = &inner.sessions[inner.find_session_index(&target_id).unwrap()];
        assert_eq!(
            target.queued_prompts[0].pending_prompt.text,
            format!(
                "[TermAl mailbox notification]\n\
                 Mailbox `{mailbox_id}` has {unread_count} unread message(s). Latest inbound: #{latest_sequence} from Sol.\n\
                 Topic: {topic}\n\
                 Read: `termal_read_mailbox`; acknowledge after processing."
            ),
            "{query} recovery must use the same metadata-only wake shape"
        );
    }
}

#[test]
fn lightweight_test_state_does_not_hold_a_mailbox_database_descriptor() {
    let state = test_app_state();
    assert!(
        state.mailbox_store.connection_if_enabled().is_none(),
        "ordinary test fixtures must opt into mailbox SQLite explicitly so retained AppStates cannot exhaust the suite's fd budget"
    );
}

#[tokio::test]
async fn mailbox_ui_preview_does_not_authorize_agent_acknowledgement() {
    let (state, sender_id, target_id) = mailbox_test_state();
    let first = state
        .append_mailbox_message_and_notify(&sender_id, mailbox_send_request(&target_id))
        .unwrap();
    let base = format!("/api/sessions/{target_id}/mailboxes/{}", first.mailbox_id);
    let page = mailbox_cursor_http_post(
        &state,
        format!("{base}/read"),
        json!({"afterSequence": 0, "limit": 200}),
    )
    .await;
    assert_eq!(page["messages"].as_array().unwrap().len(), 1);
    let response = app_router(state.clone())
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("{base}/acknowledge"))
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::to_vec(
                        &json!({"expectedProcessedThrough": 0, "processedThrough": 1}),
                    )
                    .unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        response.status(),
        StatusCode::CONFLICT,
        "UI browsing must not issue a page on behalf of the agent"
    );
    assert!(page["receipt"].is_null());
    assert_eq!(
        mailbox_processed_through(
            &state.mailbox_store.connection().unwrap(),
            &first.mailbox_id,
            &target_id
        )
        .unwrap(),
        0
    );
    // An upgraded bridge explicitly issues the page; legacy numeric ACK is
    // still supported after that read. Repeating old no-flag reads is not enough.
    let issued = mailbox_cursor_http_post(
        &state,
        format!("{base}/read"),
        json!({"issueReceipt": true}),
    )
    .await;
    assert!(issued["receipt"].is_string());
    mailbox_cursor_http_post(
        &state,
        format!("{base}/acknowledge"),
        json!({"expectedProcessedThrough": 0, "processedThrough": 1}),
    )
    .await;
}

#[tokio::test]
async fn mailbox_http_receipt_ack_is_separate_and_rejects_mixed_boundaries() {
    let (state, sender_id, target_id) = mailbox_test_state();
    let first = state
        .append_mailbox_message_and_notify(&sender_id, mailbox_send_request(&target_id))
        .unwrap();
    let path = format!(
        "/api/sessions/{target_id}/mailboxes/{}/acknowledge",
        first.mailbox_id
    );
    let page = mailbox_cursor_http_post(
        &state,
        format!(
            "/api/sessions/{target_id}/mailboxes/{}/read",
            first.mailbox_id
        ),
        json!({"issueReceipt": true}),
    )
    .await;
    assert!(page["receipt"].is_string());
    assert_eq!(page["nextAfterSequence"], 1);
    assert_eq!(page["hasMore"], false);
    assert_eq!(page["processedThrough"], 0);
    for body in [
        json!({"receipt": page["receipt"], "expectedProcessedThrough": 0, "processedThrough": 1}),
        json!({"receipt": "not-issued"}),
        json!({}),
    ] {
        let error = app_router(state.clone())
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(&path)
                    .header("content-type", "application/json")
                    .body(Body::from(serde_json::to_vec(&body).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(error.status(), StatusCode::BAD_REQUEST);
        assert_eq!(
            mailbox_processed_through(
                &state.mailbox_store.connection().unwrap(),
                &first.mailbox_id,
                &target_id
            )
            .unwrap(),
            0
        );
    }
    for _ in 0..2 {
        let ack =
            mailbox_cursor_http_post(&state, path.clone(), json!({"receipt": page["receipt"]}))
                .await;
        assert_eq!(ack["unreadCount"], 0);
    }
    // The receipt acknowledgement, repeated, keeps the one accepted wake.
    let inner = state.inner.lock().unwrap();
    let queued = &inner.sessions[inner.find_session_index(&target_id).unwrap()].queued_prompts;
    assert_eq!(queued.len(), 1);
    assert!(
        queued[0]
            .pending_prompt
            .text
            .contains("already acknowledged"),
        "{}",
        queued[0].pending_prompt.text
    );
}

async fn mailbox_cursor_http_post(state: &AppState, path: String, body: Value) -> Value {
    let response = app_router(state.clone())
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(path)
                .header("content-type", "application/json")
                .body(Body::from(serde_json::to_vec(&body).unwrap()))
                .unwrap(),
        )
        .await
        .expect("mailbox route should respond");
    assert!(response.status().is_success(), "{}", response.status());
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

async fn assert_mailbox_cursor_send_receipt(unread_inbound: bool) {
    let (state, sender_id, target_id) = mailbox_test_state();
    // Both directions remain queued; this test must not launch an agent.
    {
        let mut inner = state.inner.lock().unwrap();
        let index = inner.find_session_index(&sender_id).unwrap();
        inner.sessions[index].session.status = SessionStatus::Active;
    }
    if unread_inbound {
        state
            .append_mailbox_message_and_notify(&target_id, mailbox_send_request(&sender_id))
            .unwrap();
    }
    let receipt = mailbox_cursor_http_post(
        &state,
        format!("/api/sessions/{sender_id}/mailboxes/send"),
        json!({
            "targetSessionId": target_id,
            "message": "sender cursor boundary",
            "idempotencyKey": "cursor-send"
        }),
    )
    .await;
    let expected_cursor = if unread_inbound { 0 } else { 1 };
    assert_eq!(receipt["senderProcessedThrough"], expected_cursor);
    assert_eq!(receipt["senderCursorAdvanced"], !unread_inbound);
    let summaries = state.mailbox_store.list_for_session(&sender_id).unwrap();
    let participant = summaries[0]
        .participants
        .iter()
        .find(|participant| participant.session_id == sender_id)
        .unwrap();
    assert_eq!(participant.processed_through, expected_cursor);
}

#[tokio::test]
async fn mailbox_cursor_http_send_contiguous_receipt() {
    assert_mailbox_cursor_send_receipt(false).await;
}

#[tokio::test]
async fn mailbox_cursor_http_send_preserves_unread_inbound() {
    assert_mailbox_cursor_send_receipt(true).await;
}

async fn assert_mailbox_cursor_read(after_sequence: Option<u64>) {
    let (state, sender_id, target_id) = mailbox_test_state();
    let first = state
        .append_mailbox_message_and_notify(&sender_id, mailbox_send_request(&target_id))
        .unwrap();
    state
        .mailbox_store
        .read_range(&target_id, &first.mailbox_id, None, 10)
        .unwrap();
    state
        .mailbox_store
        .acknowledge(&target_id, &first.mailbox_id, 0, 1)
        .unwrap();
    let mut request = mailbox_send_request(&target_id);
    request.idempotency_key = "cursor-read-second".to_owned();
    state
        .append_mailbox_message_and_notify(&sender_id, request)
        .unwrap();
    let mut body = json!({ "limit": 20 });
    if let Some(after_sequence) = after_sequence {
        body["afterSequence"] = json!(after_sequence);
    }
    let response = mailbox_cursor_http_post(
        &state,
        format!(
            "/api/sessions/{target_id}/mailboxes/{}/read",
            first.mailbox_id
        ),
        body,
    )
    .await;
    assert_eq!(response["afterSequence"], after_sequence.unwrap_or(1));
    assert_eq!(response["processedThrough"], 1);
    let sequences: Vec<_> = response["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|message| message["sequence"].as_u64().unwrap())
        .collect();
    assert_eq!(
        sequences,
        if after_sequence.is_some() {
            vec![1, 2]
        } else {
            vec![2]
        }
    );
    let summaries = state.mailbox_store.list_for_session(&target_id).unwrap();
    assert_eq!(summaries[0].unread_count, 1, "reads never acknowledge");
}

#[tokio::test]
async fn mailbox_cursor_http_read_omitted_uses_durable_cursor() {
    assert_mailbox_cursor_read(None).await;
}

#[tokio::test]
async fn mailbox_cursor_http_read_explicit_zero_replays_history() {
    assert_mailbox_cursor_read(Some(0)).await;
}

#[tokio::test]
async fn mailbox_cursor_http_duplicate_reports_current_cursor_without_advancing() {
    let (state, sender_id, target_id) = mailbox_test_state();
    let send_path = format!("/api/sessions/{sender_id}/mailboxes/send");
    let body = json!({
        "targetSessionId": target_id,
        "message": "first cursor snapshot",
        "idempotencyKey": "cursor-retry"
    });
    let first = mailbox_cursor_http_post(&state, send_path.clone(), body.clone()).await;
    state
        .append_mailbox_message_and_notify(&sender_id, mailbox_send_request(&target_id))
        .unwrap();
    let duplicate = mailbox_cursor_http_post(&state, send_path, body).await;
    assert_eq!(first["senderProcessedThrough"], 1);
    assert_eq!(duplicate["senderProcessedThrough"], 2);
    assert_eq!(duplicate["senderCursorAdvanced"], false);
    assert_eq!(duplicate["duplicate"], true);
    for field in [
        "mailboxId",
        "messageId",
        "sequence",
        "notificationDisposition",
        "unreadDepth",
    ] {
        assert_eq!(
            duplicate[field], first[field],
            "immutable receipt field: {field}"
        );
    }
}

/// The actual serialized send results carry the shared at-send line with the
/// returned id: the HTTP route's JSON, the delegation tool's output built from
/// it, and the CLI's printed lines. A duplicate keeps the original at-send
/// disposition, while the exact read reports the state as it is now and the
/// recipient's acknowledgement on its own. No other context is needed to act.
#[tokio::test]
async fn serialized_send_results_say_at_send_time_and_the_exact_read_says_current() {
    let (state, sender_id, target_id) = mailbox_test_state();
    let send_path = format!("/api/sessions/{sender_id}/mailboxes/send");
    let body = json!({
        "targetSessionId": target_id,
        "message": "status wording",
        "idempotencyKey": "status-wording"
    });
    let first = mailbox_cursor_http_post(&state, send_path.clone(), body.clone()).await;
    let message_id = first["messageId"].as_str().unwrap().to_owned();
    let mailbox_id = first["mailboxId"].as_str().unwrap().to_owned();
    let at_send = first["notificationDisposition"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(
        at_send, "queuedBehindActiveTurn",
        "the busy target queues the wake"
    );
    let note = first["receiptNote"]
        .as_str()
        .expect("the send result carries its line");
    assert_eq!(
        note,
        mailbox_send_receipt_note(&at_send, &message_id, false)
    );
    assert!(
        note.starts_with("Message saved. Wake status AT SEND TIME: queuedBehindActiveTurn ("),
        "{note}"
    );
    assert!(
        note.contains("this is not current status. Do not resend based on this receipt alone."),
        "{note}"
    );
    assert!(
        note.contains(&format!(
            "termal_read_mailbox_message({{messageId: \"{message_id}\"}})"
        )),
        "{note}"
    );

    // The wake state moves on and the recipient acknowledges.
    state
        .mailbox_store
        .set_notification_state(&message_id, "deliveredToIdleSession")
        .unwrap();
    state
        .mailbox_store
        .read_range(&target_id, &mailbox_id, None, 10)
        .unwrap();
    state
        .mailbox_store
        .acknowledge(
            &target_id,
            &mailbox_id,
            0,
            first["sequence"].as_u64().unwrap(),
        )
        .unwrap();

    // A duplicate send still reports the original at-send disposition.
    let duplicate = mailbox_cursor_http_post(&state, send_path, body).await;
    assert_eq!(duplicate["duplicate"], true);
    assert_eq!(duplicate["messageId"], message_id.as_str());
    assert_eq!(duplicate["notificationDisposition"], at_send.as_str());
    let duplicate_note = duplicate["receiptNote"].as_str().unwrap().to_owned();
    assert_eq!(
        duplicate_note,
        mailbox_send_receipt_note(&at_send, &message_id, true)
    );
    assert!(duplicate_note.starts_with("Duplicate send: the original message was saved earlier. Wake status AT SEND TIME: queuedBehindActiveTurn ("));

    // The exact read reports the current state as of the read.
    let response = app_router(state.clone())
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(format!(
                    "/api/sessions/{sender_id}/mailbox-messages/{message_id}"
                ))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .expect("the exact read route should respond");
    assert_eq!(response.status(), StatusCode::OK);
    let exact: Value =
        serde_json::from_slice(&to_bytes(response.into_body(), usize::MAX).await.unwrap()).unwrap();
    let current = &exact["currentStatus"];
    assert_eq!(current["notificationState"], "deliveredToIdleSession");
    assert_eq!(current["recipientAcknowledged"], true);
    let observed_at = current["observedAt"].as_str().unwrap();
    assert_eq!(
        current["summary"],
        format!(
            "As of {observed_at}: Notification delivered to the recipient's session. The recipient has acknowledged it."
        )
    );
    assert_eq!(
        exact["notificationSummary"],
        "Notification delivered to the recipient's session."
    );
    assert_eq!(
        state.mailbox_store.list_for_session(&target_id).unwrap()[0].unread_count,
        0
    );

    // The delegation tool and the CLI pass the host's serialized line on as is.
    let host_receipt = duplicate.clone();
    let (tool_output, printed) = tokio::task::spawn_blocking(move || {
        let (base_url, _, server) =
            crate::delegation_mcp::tests::spawn_test_mcp_http_server(1, move |request| {
                assert_eq!(request.path, "/api/sessions/session-parent/mailboxes/send");
                (202, host_receipt.clone())
            });
        let bridge = TermalDelegationMcpBridge::new("session-parent".into(), base_url).unwrap();
        let output = bridge
            .tool_send_to_session(json!({
                "sessionId": "session-peer",
                "message": "status wording",
                "idempotencyKey": "status-wording"
            }))
            .unwrap();
        server.join().unwrap();
        let mut rendered = Vec::new();
        render_coordination_cli_output(
            &CoordinationCliCommand::MailboxSend {
                as_session: "session-parent".to_owned(),
                to: "session-peer".to_owned(),
                message: CoordinationCliMessageSource::Inline("status wording".to_owned()),
                idempotency_key: "status-wording".to_owned(),
                topic: None,
                state_stamp: None,
                class: None,
            },
            &output,
            &mut rendered,
        )
        .unwrap();
        (output, String::from_utf8(rendered).unwrap())
    })
    .await
    .unwrap();
    assert_eq!(tool_output["receiptNote"], duplicate_note.as_str());
    assert_eq!(tool_output["notificationDisposition"], at_send.as_str());
    assert_eq!(tool_output["messageId"], message_id.as_str());
    let expected_line = format!("  {duplicate_note}");
    assert_eq!(
        printed.lines().nth(1),
        Some(expected_line.as_str()),
        "{printed}"
    );
}

#[tokio::test]
async fn mailbox_cursor_http_reply_receipt_supports_next_cas_without_list() {
    let (state, sender_id, target_id) = mailbox_test_state();
    {
        let mut inner = state.inner.lock().unwrap();
        let index = inner.find_session_index(&sender_id).unwrap();
        inner.sessions[index].session.status = SessionStatus::Active;
    }
    let receipt = state
        .append_mailbox_message_and_notify(&sender_id, mailbox_send_request(&target_id))
        .unwrap();
    let mailbox_id = receipt.mailbox_id;
    let read_path = format!("/api/sessions/{target_id}/mailboxes/{mailbox_id}/read");
    let ack_path = format!("/api/sessions/{target_id}/mailboxes/{mailbox_id}/acknowledge");
    let read =
        mailbox_cursor_http_post(&state, read_path.clone(), json!({"issueReceipt": true})).await;
    mailbox_cursor_http_post(
        &state,
        ack_path.clone(),
        json!({
            "expectedProcessedThrough": read["processedThrough"], "processedThrough": 1
        }),
    )
    .await;
    let reply = mailbox_cursor_http_post(&state, format!("/api/sessions/{target_id}/mailboxes/send"), json!({
        "targetSessionId": sender_id, "message": "processed and replied", "idempotencyKey": "cursor-reply"
    })).await;
    assert_eq!(reply["senderProcessedThrough"], 2);
    assert_eq!(reply["senderCursorAdvanced"], true);
    let mut next = mailbox_send_request(&target_id);
    next.idempotency_key = "cursor-next-inbound".to_owned();
    state
        .append_mailbox_message_and_notify(&sender_id, next)
        .unwrap();
    let next_read =
        mailbox_cursor_http_post(&state, read_path.clone(), json!({"issueReceipt": true})).await;
    assert_eq!(next_read["messages"][0]["sequence"], 3);
    mailbox_cursor_http_post(
        &state,
        ack_path,
        json!({
            "expectedProcessedThrough": reply["senderProcessedThrough"], "processedThrough": 3
        }),
    )
    .await;
    let empty = mailbox_cursor_http_post(&state, read_path, json!({})).await;
    assert_eq!(empty["afterSequence"], 3);
    assert_eq!(empty["processedThrough"], 3);
    assert_eq!(empty["messages"], json!([]));
}

#[test]
fn mailbox_backend_rejects_exact_delegation_child_target_before_append() {
    let (state, sender_id, target_id) = mailbox_test_state();
    {
        let mut inner = state.inner.lock().expect("state mutex poisoned");
        let target_index = inner
            .find_session_index(&target_id)
            .expect("target should exist");
        inner.sessions[target_index].session.parent_delegation_id =
            Some("delegation-child-boundary".to_owned());
    }

    let err = state
        .append_mailbox_message_and_notify(&sender_id, mailbox_send_request(&target_id))
        .expect_err("delegation children must not be mailbox peers");
    assert_eq!(err.status, StatusCode::BAD_REQUEST);
    assert_eq!(err.message, "target must be a local root session");
    assert!(
        state
            .mailbox_store
            .list_for_session(&sender_id)
            .expect("sender mailboxes should list")
            .is_empty(),
        "backend eligibility validation must happen before durable append"
    );
}

#[tokio::test]
async fn mailbox_read_routes_reject_delegation_children_as_non_peers() {
    let (state, sender_id, target_id) = mailbox_test_state();
    let receipt = state
        .append_mailbox_message_and_notify(&sender_id, mailbox_send_request(&target_id))
        .expect("root peers should establish a mailbox");
    {
        let mut inner = state.inner.lock().expect("state mutex poisoned");
        let target_index = inner
            .find_session_index(&target_id)
            .expect("target should exist");
        inner.sessions[target_index].session.parent_delegation_id =
            Some("delegation-child-boundary".to_owned());
    }

    let list_err = list_mailboxes(AxumPath(target_id.clone()), State(state.clone()))
        .await
        .expect_err("delegation children must not list root-peer mailboxes");
    assert_eq!(list_err.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        list_err.message,
        "mailbox participant must be a local root session"
    );

    let read_err = read_mailbox(
        AxumPath((target_id.clone(), receipt.mailbox_id.clone())),
        State(state.clone()),
        Json(ReadMailboxRequest {
            read_key: None,
            issue_receipt: true,
            after_sequence: Some(0),
            limit: 20,
        }),
    )
    .await
    .expect_err("delegation children must not read root-peer mailboxes");
    assert_eq!(read_err.status, StatusCode::BAD_REQUEST);

    let exact_err = read_mailbox_message(
        AxumPath((target_id.clone(), receipt.message_id.clone())),
        State(state.clone()),
    )
    .await
    .expect_err("delegation children must not read exact root-peer messages");
    assert_eq!(exact_err.status, StatusCode::BAD_REQUEST);

    let acknowledge_err = acknowledge_mailbox(
        AxumPath((target_id, receipt.mailbox_id)),
        State(state),
        Json(AcknowledgeMailboxRequest {
            receipt: None,
            no_continuation: false,
            expected_processed_through: Some(0),
            processed_through: Some(receipt.sequence),
        }),
    )
    .await
    .expect_err("delegation children must not acknowledge root-peer mailboxes");
    assert_eq!(acknowledge_err.status, StatusCode::BAD_REQUEST);
}

#[test]
fn mailbox_send_commits_body_before_metadata_only_wake_and_retry_does_not_rewake() {
    let (state, sender_id, target_id) = mailbox_test_state();
    let first = state
        .append_mailbox_message_and_notify(&sender_id, mailbox_send_request(&target_id))
        .expect("mailbox send should succeed");
    assert!(!first.duplicate);
    assert_eq!(first.notification_disposition, "queuedBehindActiveTurn");

    {
        let inner = state.inner.lock().expect("state mutex poisoned");
        let target = inner
            .sessions
            .iter()
            .find(|record| record.session.id == target_id)
            .expect("target should exist");
        assert_eq!(target.queued_prompts.len(), 1);
        let pending = &target.queued_prompts[0].pending_prompt;
        assert!(pending.text.contains(&first.mailbox_id));
        assert!(pending.text.contains("termal_read_mailbox"));
        assert!(pending.text.contains("Topic: architecture"));
        assert!(!pending.text.contains("termal_list_mailboxes"));
        assert!(!pending.text.contains("expectedProcessedThrough"));
        assert!(!pending.text.contains("TERMAL_CLI"));
        assert!(
            !pending.text.contains("durable body"),
            "wake-up prompt must contain metadata only"
        );
        let source = pending
            .source
            .as_ref()
            .expect("mailbox wake-up should carry structured source");
        assert!(source.is_mailbox());
        assert_eq!(
            source
                .mailbox
                .as_ref()
                .expect("mailbox source metadata should exist")
                .message_id,
            first.message_id
        );
    }

    let stored = state
        .mailbox_store
        .read_range(&target_id, &first.mailbox_id, Some(0), 20)
        .expect("durable body should be readable")
        .messages;
    assert_eq!(stored.len(), 1);
    assert_eq!(
        stored[0].body,
        "The durable body must never enter the target prompt."
    );

    let mut second_request = mailbox_send_request(&target_id);
    second_request.idempotency_key = "sol-send-2".to_owned();
    second_request.message = "A second independently durable message.".to_owned();
    let second = state
        .append_mailbox_message_and_notify(&sender_id, second_request)
        .expect("second mailbox send should succeed");
    assert_eq!(second.mailbox_id, first.mailbox_id);
    assert_eq!(second.sequence, 2);
    {
        let inner = state.inner.lock().expect("state mutex poisoned");
        let target = inner
            .sessions
            .iter()
            .find(|record| record.session.id == target_id)
            .expect("target should exist");
        assert_eq!(
            target.queued_prompts.len(),
            1,
            "busy receivers should retain one metadata wake-up per mailbox"
        );
        let latest_source = target.queued_prompts[0]
            .pending_prompt
            .source
            .as_ref()
            .and_then(|source| source.mailbox.as_ref())
            .expect("coalesced wake-up should retain mailbox metadata");
        assert_eq!(latest_source.message_id, second.message_id);
        assert_eq!(latest_source.unread_count, 2);
    }
    assert_eq!(
        state
            .mailbox_store
            .read_range(&target_id, &first.mailbox_id, Some(0), 20)
            .expect("both messages should remain durable")
            .messages
            .len(),
        2
    );

    let duplicate = state
        .append_mailbox_message_and_notify(&sender_id, mailbox_send_request(&target_id))
        .expect("idempotent retry should return the original receipt");
    assert!(duplicate.duplicate);
    assert_eq!(duplicate.message_id, first.message_id);
    let inner = state.inner.lock().expect("state mutex poisoned");
    let target = inner
        .sessions
        .iter()
        .find(|record| record.session.id == target_id)
        .expect("target should exist");
    assert_eq!(
        target.queued_prompts.len(),
        1,
        "duplicate retry must not wake the receiver twice"
    );
}

#[test]
fn live_busy_mailbox_wake_is_visible_and_drains_at_turn_completion() {
    let (state, sender_id, target_id) = mailbox_test_state();
    let (runtime, input_rx) = test_claude_runtime_handle("live-mailbox-wake-runtime");
    {
        let mut inner = state.inner.lock().expect("state mutex poisoned");
        let target_index = inner
            .find_session_index(&target_id)
            .expect("target should exist");
        inner.sessions[target_index].runtime = SessionRuntime::Claude(runtime);
    }
    let runtime_token = RuntimeToken::Claude("live-mailbox-wake-runtime".to_owned());

    let receipt = state
        .append_mailbox_message_and_notify(&sender_id, mailbox_send_request(&target_id))
        .expect("live mailbox send should queue behind the active turn");
    assert_eq!(receipt.notification_disposition, "queuedBehindActiveTurn");

    {
        let inner = state.inner.lock().expect("state mutex poisoned");
        let target = inner
            .sessions
            .iter()
            .find(|record| record.session.id == target_id)
            .expect("target should exist");
        assert_eq!(target.session.pending_prompts.len(), 1);
        let pending = &target.session.pending_prompts[0];
        assert!(
            pending.text.contains(&receipt.mailbox_id),
            "the metadata-only wake should be visible through the queued-card wire field"
        );
        assert!(
            pending
                .source
                .as_ref()
                .is_some_and(MessageSource::is_mailbox),
            "the visible queued card must retain mailbox provenance"
        );
    }

    state
        .finish_turn_ok_if_runtime_matches(&target_id, &runtime_token)
        .expect("finishing the active turn should drain the queued mailbox wake");
    assert!(matches!(
        recv_within_guard(&input_rx, "live busy mailbox wake is visible and drains at turn completion: runtime command 1"),
        Ok(ClaudeRuntimeCommand::Prompt(command)) if command.text.contains(&receipt.mailbox_id)
    ));

    let inner = state.inner.lock().expect("state mutex poisoned");
    let target = inner
        .sessions
        .iter()
        .find(|record| record.session.id == target_id)
        .expect("target should exist");
    assert!(
        target.session.pending_prompts.is_empty(),
        "the queued card should disappear after the wake starts"
    );
    assert_eq!(target.session.status, SessionStatus::Active);
}

#[tokio::test]
async fn normal_mailbox_interactions_reactivate_stale_live_participants() {
    let (state, sender_id, target_id) = mailbox_test_state();
    let first = state
        .append_mailbox_message_and_notify(&sender_id, mailbox_send_request(&target_id))
        .expect("initial mailbox send should succeed");

    state
        .mailbox_store
        .mark_session_left(&sender_id)
        .expect("test should reproduce stale sender eviction");
    let mut second_request = mailbox_send_request(&target_id);
    second_request.idempotency_key = "sol-send-after-stale-left".to_owned();
    second_request.message = "A live sender must self-heal before this append.".to_owned();
    let second = state
        .append_mailbox_message_and_notify(&sender_id, second_request)
        .expect("ordinary send should reactivate a stale live sender");
    assert_eq!(second.sequence, first.sequence + 1);

    state
        .mailbox_store
        .mark_session_left(&target_id)
        .expect("test should reproduce stale target eviction before list");
    let Json(summaries) = list_mailboxes(AxumPath(target_id.clone()), State(state.clone()))
        .await
        .expect("ordinary list should reactivate a stale live target");
    assert_eq!(summaries.len(), 1);
    assert_eq!(summaries[0].id, first.mailbox_id);

    state
        .mailbox_store
        .mark_session_left(&target_id)
        .expect("test should reproduce stale target eviction before read");
    let Json(messages) = read_mailbox(
        AxumPath((target_id.clone(), first.mailbox_id.clone())),
        State(state.clone()),
        Json(ReadMailboxRequest {
            read_key: None,
            issue_receipt: true,
            after_sequence: Some(0),
            limit: 20,
        }),
    )
    .await
    .expect("ordinary read should reactivate a stale live target");
    assert_eq!(messages.messages.len(), 2);

    state
        .mailbox_store
        .mark_session_left(&target_id)
        .expect("test should reproduce stale target eviction before acknowledge");
    let Json(summary) = acknowledge_mailbox(
        AxumPath((target_id.clone(), first.mailbox_id.clone())),
        State(state.clone()),
        Json(AcknowledgeMailboxRequest {
            receipt: None,
            no_continuation: false,
            expected_processed_through: Some(0),
            processed_through: Some(second.sequence),
        }),
    )
    .await
    .expect("ordinary acknowledgement should reactivate a stale live target");
    assert_eq!(
        summary
            .participants
            .iter()
            .find(|participant| participant.session_id == target_id)
            .expect("target participant should remain present")
            .processed_through,
        second.sequence
    );
}

#[test]
fn transient_send_eligibility_failure_never_evicts_a_participant() {
    let (state, sender_id, target_id) = mailbox_test_state();
    let first = state
        .append_mailbox_message_and_notify(&sender_id, mailbox_send_request(&target_id))
        .expect("initial mailbox send should succeed");
    {
        let mut inner = state.inner.lock().expect("state mutex poisoned");
        let target_index = inner
            .find_session_index(&target_id)
            .expect("target should exist");
        inner.sessions[target_index].hidden = true;
    }

    let mut transient_request = mailbox_send_request(&target_id);
    transient_request.idempotency_key = "sol-transient-classification".to_owned();
    let err = state
        .append_mailbox_message_and_notify(&sender_id, transient_request)
        .expect_err("temporarily ineligible target should reject before append");
    assert_eq!(err.status, StatusCode::BAD_REQUEST);

    let sender_summary = state
        .mailbox_store
        .list_for_session(&sender_id)
        .expect("sender mailbox should remain readable")
        .into_iter()
        .find(|summary| summary.id == first.mailbox_id)
        .expect("sender should retain mailbox history");
    assert!(
        sender_summary
            .participants
            .iter()
            .find(|participant| participant.session_id == target_id)
            .expect("target participant should remain present")
            .left_at
            .is_none(),
        "a transient send-time classification failure must not mutate left_at"
    );
}

#[test]
fn deliberate_session_deletion_remains_the_mailbox_eviction_authority() {
    let (state, sender_id, target_id) = mailbox_test_state();
    state.select_test_scripted_engram_budget_clock();
    let first = state
        .append_mailbox_message_and_notify(&sender_id, mailbox_send_request(&target_id))
        .expect("initial mailbox send should succeed");
    state
        .kill_session(&target_id)
        .expect("deliberate session deletion should succeed");

    let err = state
        .ensure_mailbox_session_active(&target_id)
        .expect_err("deleted session must not self-heal");
    assert_eq!(err.status, StatusCode::NOT_FOUND);
    assert!(
        state
            .mailbox_store
            .list_for_session(&target_id)
            .expect("deleted participant list should read")
            .is_empty()
    );
    let sender_summary = state
        .mailbox_store
        .list_for_session(&sender_id)
        .expect("sender mailbox should remain readable")
        .into_iter()
        .find(|summary| summary.id == first.mailbox_id)
        .expect("sender should retain deleted peer history");
    assert!(
        sender_summary
            .participants
            .iter()
            .find(|participant| participant.session_id == target_id)
            .expect("deleted target snapshot should remain")
            .left_at
            .is_some(),
        "deliberate deletion must retain its durable eviction marker"
    );
}

#[test]
fn direct_mailbox_dispatch_marks_every_covered_notification_delivered() {
    let (state, sender_id, target_id) = mailbox_test_state();
    let older = state
        .mailbox_store
        .append(&MailboxAppendInput {
            sender_session_id: sender_id.clone(),
            sender_name: "Sol".to_owned(),
            target_session_id: target_id.clone(),
            target_name: "Fable".to_owned(),
            body: "Older durable notification whose first wake was lost.".to_owned(),
            idempotency_key: "direct-delivery-older".to_owned(),
            topic: Some("delivery".to_owned()),
            state_stamp: None,
        })
        .expect("older mailbox body should commit without a wake");
    let _input_rx = {
        let mut inner = state.inner.lock().expect("state mutex poisoned");
        let target_index = inner
            .find_session_index(&target_id)
            .expect("target should exist");
        let (runtime, input_rx) = test_claude_runtime_handle("direct-mailbox-delivery");
        let target = inner
            .session_mut_by_index(target_index)
            .expect("target should exist");
        target.session.status = SessionStatus::Idle;
        target.runtime = SessionRuntime::Claude(runtime);
        input_rx
    };

    let mut newer_request = mailbox_send_request(&target_id);
    newer_request.idempotency_key = "direct-delivery-newer".to_owned();
    newer_request.message = "Newer notification starts an idle turn.".to_owned();
    let newer = state
        .append_mailbox_message_and_notify(&sender_id, newer_request)
        .expect("newer mailbox send should dispatch directly");
    assert_eq!(newer.sequence, older.sequence + 1);
    assert_eq!(newer.notification_disposition, "deliveredToIdleSession");
    for message_id in [&older.message_id, &newer.message_id] {
        assert_eq!(
            state
                .mailbox_store
                .read_message(&target_id, message_id)
                .expect("notification state should read")
                .notification_state,
            "deliveredToIdleSession",
            "direct dispatch must mark every covered inbound row delivered"
        );
    }
    assert!(
        state
            .mailbox_store
            .unread_wakeups_for_session(&target_id)
            .expect("never-woken query should succeed")
            .is_empty(),
        "an ordinary turn must not recover an older row already covered by the direct wake"
    );
}

#[test]
fn mailbox_send_runtime_channel_failure_keeps_notification_recoverable() {
    let (state, sender_id, target_id) = mailbox_test_state();
    {
        let mut inner = state.inner.lock().expect("state mutex poisoned");
        let target_index = inner
            .find_session_index(&target_id)
            .expect("target should exist");
        let (runtime, input_rx) = test_claude_runtime_handle("dropped-mailbox-runtime");
        drop(input_rx);
        let target = inner
            .session_mut_by_index(target_index)
            .expect("target should exist");
        target.session.status = SessionStatus::Idle;
        target.runtime = SessionRuntime::Claude(runtime);
    }

    let receipt = state
        .append_mailbox_message_and_notify(&sender_id, mailbox_send_request(&target_id))
        .expect("durable append should survive a failed runtime wake");
    assert_eq!(
        receipt.notification_disposition, "durableButNotWoken",
        "the receipt must not claim delivery when the runtime channel rejected the turn"
    );
    assert_eq!(
        state
            .mailbox_store
            .read_message(&target_id, &receipt.message_id)
            .expect("notification state should remain readable")
            .notification_state,
        "recoveredWake",
        "the failure lifecycle should immediately queue a durable recovery wake"
    );
    let inner = state.inner.lock().expect("state mutex poisoned");
    let target = inner
        .sessions
        .iter()
        .find(|record| record.session.id == target_id)
        .expect("target should exist");
    let recovered = target
        .queued_prompts
        .iter()
        .find_map(|queued| {
            queued
                .pending_prompt
                .source
                .as_ref()
                .and_then(|source| source.mailbox.as_ref())
        })
        .expect("failed delivery should remain queued for recovery");
    assert_eq!(recovered.message_id, receipt.message_id);
    drop(inner);

    let (runtime, input_rx) = test_claude_runtime_handle("accepted-fresh-recovery-runtime");
    {
        let mut inner = state.inner.lock().expect("state mutex poisoned");
        let target_index = inner
            .find_session_index(&target_id)
            .expect("target should exist");
        inner.sessions[target_index].runtime = SessionRuntime::Claude(runtime);
    }
    let retry = state
        .dispatch_turn(
            &target_id,
            SendMessageRequest {
                text: "ordinary activation retries the rejected fresh wake".to_owned(),
                expanded_text: None,
                attachments: Vec::new(),
                source_session_id: None,
                source_mailbox: None,
            },
        )
        .expect("a later activation should retry the rejected fresh wake");
    let retry = match retry {
        DispatchTurnResult::DispatchedAfterQueue(dispatch) => dispatch,
        _ => panic!("the restored wake must remain ahead of the later activation"),
    };
    deliver_turn_dispatch(&state, retry).expect("the replacement runtime should accept the wake");
    assert!(matches!(
        recv_within_guard(&input_rx, "mailbox send runtime channel failure keeps notification recoverable: runtime command 1"),
        Ok(ClaudeRuntimeCommand::Prompt(command)) if command.text.contains(&receipt.mailbox_id)
    ));
    assert_eq!(
        state
            .mailbox_store
            .read_message(&target_id, &receipt.message_id)
            .expect("accepted retry state should remain readable")
            .notification_state,
        "deliveredToIdleSession"
    );
}

#[test]
fn idle_blocked_receiver_coalesces_repeated_mailbox_wakes() {
    let (state, sender_id, target_id) = mailbox_test_state();
    let first = state
        .append_mailbox_message_and_notify(&sender_id, mailbox_send_request(&target_id))
        .expect("first mailbox wake should queue while the target is busy");
    {
        let mut inner = state.inner.lock().expect("state mutex poisoned");
        let target_index = inner
            .find_session_index(&target_id)
            .expect("target should exist");
        let target = inner
            .session_mut_by_index(target_index)
            .expect("target should exist");
        target.session.status = SessionStatus::Idle;
        target.orchestrator_auto_dispatch_blocked = true;
        assert_eq!(target.queued_prompts.len(), 1);
    }

    let mut second_request = mailbox_send_request(&target_id);
    second_request.idempotency_key = "idle-queued-coalesce-2".to_owned();
    second_request.message = "Second durable message updates the existing wake.".to_owned();
    let second = state
        .append_mailbox_message_and_notify(&sender_id, second_request)
        .expect("second mailbox send should coalesce");
    assert_eq!(second.mailbox_id, first.mailbox_id);
    // The target runs no turn and its queue is paused: the wake is held.
    assert_eq!(second.notification_disposition, "heldBehindPausedQueue");

    let inner = state.inner.lock().expect("state mutex poisoned");
    let target = inner
        .sessions
        .iter()
        .find(|record| record.session.id == target_id)
        .expect("target should exist");
    assert_eq!(
        target.queued_prompts.len(),
        1,
        "idle receivers with blocked queued work must retain one wake per mailbox"
    );
    let source = target.queued_prompts[0]
        .pending_prompt
        .source
        .as_ref()
        .and_then(|source| source.mailbox.as_ref())
        .expect("coalesced wake should retain mailbox metadata");
    assert_eq!(source.message_id, second.message_id);
    assert_eq!(source.sequence, second.sequence);
    assert_eq!(source.unread_count, 2);
}

// Reproduces the user-visible failure where Stop completed after the shared
// runtime had already disappeared, then the queued mailbox wake immediately
// started another turn. Explicit Stop must leave that durable wake queued and
// engage the automatic-resume latch even on the missing-runtime recovery path.
#[test]
fn stop_with_missing_runtime_keeps_the_mailbox_wake_paused() {
    let (state, sender_id, target_id) = mailbox_test_state();
    {
        let mut inner = state.inner.lock().expect("state mutex poisoned");
        let target_index = inner
            .find_session_index(&target_id)
            .expect("target should exist");
        let target = inner
            .session_mut_by_index(target_index)
            .expect("target should exist");
        target.session.status = SessionStatus::Active;
        target.runtime = SessionRuntime::None;
        target.orchestrator_auto_dispatch_blocked = false;
    }

    let stop_gate = install_test_stop_fence_gate(&state, &target_id);
    let stop_state = state.clone();
    let stop_session_id = target_id.clone();
    let stop_thread = std::thread::spawn(move || stop_state.stop_session(&stop_session_id));
    stop_gate.wait_until_claimed();

    let mut request = mailbox_send_request(&target_id);
    request.idempotency_key = "stop-missing-runtime-mailbox-pause".to_owned();
    let receipt = state
        .append_mailbox_message_and_notify(&sender_id, request)
        .expect("mailbox message should remain durable while Stop owns the fence");
    assert_eq!(receipt.notification_disposition, "queuedBehindActiveTurn");

    stop_gate.release();
    stop_thread
        .join()
        .expect("Stop thread should finish")
        .expect("Stop should recover the active session with no runtime");
    assert!(
        state
            .dispatch_next_queued_turn(&target_id, false)
            .expect("blocked queue inspection should succeed")
            .is_none(),
        "automatic queue drain after Stop must not start the mailbox turn"
    );

    let inner = state.inner.lock().expect("state mutex poisoned");
    let target = inner
        .sessions
        .iter()
        .find(|record| record.session.id == target_id)
        .expect("target should remain present");
    assert_eq!(target.session.status, SessionStatus::Idle);
    assert!(target.orchestrator_auto_dispatch_blocked);
    assert_eq!(target.queued_prompts.len(), 1);
    assert_eq!(target.queued_prompts[0].source, QueuedPromptSource::Mailbox);
    assert_eq!(target.session.pending_prompts.len(), 1);
}

// A failed accepted mailbox wake is restored durably, but it must not be
// dispatched again in the same terminalization cycle. Otherwise a poisoned
// wake loops forever at the queue head and starves every prompt behind it.
#[test]
fn failed_mailbox_turn_is_requeued_once_and_pauses_automatic_dispatch() {
    let (state, sender_id, target_id) = mailbox_test_state();
    let first = state
        .append_mailbox_message_and_notify(&sender_id, mailbox_send_request(&target_id))
        .expect("first mailbox wake should queue");
    let (runtime, input_rx) = test_claude_runtime_handle("mailbox-failure-successor-runtime");
    let runtime_token = RuntimeToken::Claude(runtime.runtime_id.clone());
    {
        let mut inner = state.inner.lock().expect("state mutex poisoned");
        let target_index = inner
            .find_session_index(&target_id)
            .expect("target should exist");
        let target = inner
            .session_mut_by_index(target_index)
            .expect("target should exist");
        target.session.status = SessionStatus::Idle;
        target.runtime = SessionRuntime::Claude(runtime);
    }
    let first_dispatch = state
        .dispatch_next_queued_turn(&target_id, false)
        .expect("first queue drain should succeed")
        .expect("first mailbox wake should dispatch");
    deliver_turn_dispatch(&state, first_dispatch).expect("first wake should reach the runtime");
    assert!(matches!(
        recv_within_guard(
            &input_rx,
            "failed mailbox turn is requeued once and pauses automatic dispatch: runtime command 1"
        ),
        Ok(ClaudeRuntimeCommand::Prompt(_))
    ));
    assert_eq!(
        state
            .mailbox_store
            .read_message(&target_id, &first.message_id)
            .expect("first delivery state should read")
            .notification_state,
        "deliveredToIdleSession"
    );

    let mut second_request = mailbox_send_request(&target_id);
    second_request.idempotency_key = "mailbox-failure-successor-2".to_owned();
    let second = state
        .append_mailbox_message_and_notify(&sender_id, second_request)
        .expect("second mailbox wake should queue behind the active turn");
    assert_eq!(second.notification_disposition, "queuedBehindActiveTurn");

    state
        .fail_turn_if_runtime_matches(&target_id, &runtime_token, "accepted mailbox turn failed")
        .expect("failure should recover only the active mailbox delivery");
    assert!(matches!(
        input_rx.try_recv(),
        Err(mpsc::TryRecvError::Empty)
    ));

    let inner = state.inner.lock().expect("state mutex poisoned");
    let target = inner
        .sessions
        .iter()
        .find(|record| record.session.id == target_id)
        .expect("target should remain present");
    assert!(target.orchestrator_auto_dispatch_blocked);
    assert_eq!(target.session.status, SessionStatus::Error);
    assert_eq!(target.queued_prompts.len(), 1);
    assert_eq!(target.queued_prompts[0].source, QueuedPromptSource::Mailbox);
    let queued_mailbox = target.queued_prompts[0]
        .pending_prompt
        .source
        .as_ref()
        .and_then(|source| source.mailbox.as_ref())
        .expect("restored wake should retain exact mailbox metadata");
    assert_eq!(queued_mailbox.message_id, second.message_id);
    assert_eq!(queued_mailbox.sequence, second.sequence);
    drop(inner);
    assert_eq!(
        state
            .mailbox_store
            .read_message(&target_id, &first.message_id)
            .expect("failed delivery state should read")
            .notification_state,
        "recoveredWake"
    );
}

// Recovery belongs to the failed delivery boundary, not to whichever unread
// row is newest by the time the terminal callback runs. A newer successor wake
// already active on the same mailbox covers the old boundary and must not be
// queued a second time.
#[test]
fn failed_mailbox_recovery_does_not_duplicate_a_newer_active_wake() {
    let (state, sender_id, target_id) = mailbox_test_state();
    let first = state
        .append_mailbox_message_and_notify(&sender_id, mailbox_send_request(&target_id))
        .expect("first mailbox wake should queue");
    let mut second_request = mailbox_send_request(&target_id);
    second_request.idempotency_key = "mailbox-boundary-successor-2".to_owned();
    second_request.message = "A newer wake already belongs to the successor turn.".to_owned();
    let second = state
        .append_mailbox_message_and_notify(&sender_id, second_request)
        .expect("second mailbox wake should coalesce");
    state
        .mailbox_store
        .set_notification_state(&first.message_id, "deliveredToIdleSession")
        .expect("test should model the failed accepted delivery");

    {
        let mut inner = state.inner.lock().expect("state mutex poisoned");
        let index = inner
            .find_session_index(&target_id)
            .expect("target should exist");
        let record = inner
            .session_mut_by_index(index)
            .expect("target index should be valid");
        record.queued_prompts.clear();
        sync_pending_prompts(record);
        record.active_turn_mailbox_notification = Some(MailboxNotificationDelivery {
            typed_test_request: false,
            mailbox_id: second.mailbox_id.clone(),
            session_id: target_id.clone(),
            through_sequence: second.sequence,
        });
    }

    assert!(
        !state
            .requeue_rejected_mailbox_notification(&MailboxNotificationDelivery {
                typed_test_request: false,
                mailbox_id: first.mailbox_id.clone(),
                session_id: target_id.clone(),
                through_sequence: first.sequence,
            })
            .expect("failed delivery recovery should succeed")
    );

    let inner = state.inner.lock().expect("state mutex poisoned");
    let target = inner
        .sessions
        .iter()
        .find(|record| record.session.id == target_id)
        .expect("target should remain present");
    assert!(target.queued_prompts.is_empty());
    assert_eq!(target.session.pending_prompts.len(), 0);
    assert_eq!(
        target
            .active_turn_mailbox_notification
            .as_ref()
            .map(|notification| notification.through_sequence),
        Some(second.sequence)
    );
    drop(inner);
    assert_eq!(
        state
            .mailbox_store
            .read_message(&target_id, &first.message_id)
            .expect("failed delivery state should read")
            .notification_state,
        "recoveredWake"
    );
    assert_eq!(
        state
            .mailbox_store
            .read_message(&target_id, &second.message_id)
            .expect("successor delivery state should read")
            .notification_state,
        "queuedBehindActiveTurn"
    );
}

#[test]
fn failed_mailbox_recovery_moves_a_covering_newer_wake_ahead_of_successors() {
    let (state, sender_id, target_id) = mailbox_test_state();
    let first = state
        .append_mailbox_message_and_notify(&sender_id, mailbox_send_request(&target_id))
        .expect("first mailbox wake should queue");
    let mut second_request = mailbox_send_request(&target_id);
    second_request.idempotency_key = "mailbox-covering-successor-2".to_owned();
    second_request.message = "The newer mailbox boundary covers the failed wake.".to_owned();
    let second = state
        .append_mailbox_message_and_notify(&sender_id, second_request)
        .expect("second mailbox wake should coalesce");
    state
        .mailbox_store
        .set_notification_state(&first.message_id, "deliveredToIdleSession")
        .expect("test should model the failed accepted delivery");
    {
        let mut inner = state.inner.lock().expect("state mutex poisoned");
        let index = inner
            .find_session_index(&target_id)
            .expect("target should exist");
        let prompt_id = inner.next_message_id();
        let record = inner
            .session_mut_by_index(index)
            .expect("target index should be valid");
        record.queued_prompts.push_front(QueuedPromptRecord {
            engram_ordinary_handoff: false,
            engram_waiting: false,
            promoted_message_index: None,
            promotion_disposition_known: true,
            engram_bind: None,
            engram_evaluate: None,
            engram_interrupted: false,
            source: QueuedPromptSource::User,
            attachments: Vec::new(),
            pending_prompt: PendingPrompt {
                engram_interrupted: false,
                is_engram_retained: false,
                attachments: Vec::new(),
                id: prompt_id,
                timestamp: stamp_now(),
                text: "successor user prompt".to_owned(),
                expanded_text: None,
                source: None,
            },
        });
        sync_pending_prompts(record);
        assert_eq!(record.queued_prompts[0].source, QueuedPromptSource::User);
        assert_eq!(record.queued_prompts[1].source, QueuedPromptSource::Mailbox);
    }

    assert!(
        state
            .requeue_rejected_mailbox_notification(&MailboxNotificationDelivery {
                typed_test_request: false,
                mailbox_id: first.mailbox_id.clone(),
                session_id: target_id.clone(),
                through_sequence: first.sequence,
            })
            .expect("failed delivery recovery should succeed")
    );

    let inner = state.inner.lock().expect("state mutex poisoned");
    let target = inner
        .sessions
        .iter()
        .find(|record| record.session.id == target_id)
        .expect("target should remain present");
    assert_eq!(target.queued_prompts.len(), 2);
    assert_eq!(target.queued_prompts[0].source, QueuedPromptSource::Mailbox);
    assert_eq!(target.queued_prompts[1].source, QueuedPromptSource::User);
    let queued_mailbox = target.queued_prompts[0]
        .pending_prompt
        .source
        .as_ref()
        .and_then(|source| source.mailbox.as_ref())
        .expect("the restored head should retain mailbox metadata");
    assert_eq!(queued_mailbox.sequence, second.sequence);
    assert_eq!(queued_mailbox.message_id, second.message_id);
}

#[test]
fn failed_mailbox_recovery_does_not_mark_an_ineligible_target_recovered() {
    let (state, sender_id, target_id) = mailbox_test_state();
    let receipt = state
        .append_mailbox_message_and_notify(&sender_id, mailbox_send_request(&target_id))
        .expect("mailbox wake should queue");
    state
        .mailbox_store
        .set_notification_state(&receipt.message_id, "deliveredToIdleSession")
        .expect("test should model an accepted delivery");
    {
        let mut inner = state.inner.lock().expect("state mutex poisoned");
        let index = inner
            .find_session_index(&target_id)
            .expect("target should exist");
        let record = inner
            .session_mut_by_index(index)
            .expect("target index should be valid");
        record.session.parent_delegation_id = Some("delegation-after-delivery".to_owned());
        record.queued_prompts.clear();
        sync_pending_prompts(record);
    }

    assert!(
        !state
            .requeue_rejected_mailbox_notification(&MailboxNotificationDelivery {
                typed_test_request: false,
                mailbox_id: receipt.mailbox_id.clone(),
                session_id: target_id.clone(),
                through_sequence: receipt.sequence,
            })
            .expect("ineligible recovery should no-op")
    );
    assert_eq!(
        state
            .mailbox_store
            .read_message(&target_id, &receipt.message_id)
            .expect("delivery state should remain readable")
            .notification_state,
        "deliveredToIdleSession"
    );
}

// The atomic rejected-delivery transition mutates memory before its primary
// state commit can fail. Even in that error case the dispatch still owns the
// exact mailbox boundary and must put it back in the in-process queue. SQLite
// intentionally remains deliveredToIdleSession so the boot-wide recovery pass
// is the durable fallback if the primary state remains unwritable.
#[test]
fn rejected_delivery_persistence_failure_still_requeues_the_mailbox_wake() {
    let (mut state, sender_id, target_id) = mailbox_test_state();
    let receipt = state
        .append_mailbox_message_and_notify(&sender_id, mailbox_send_request(&target_id))
        .expect("mailbox wake should queue");
    state
        .mailbox_store
        .set_notification_state(&receipt.message_id, "deliveredToIdleSession")
        .expect("test should model an accepted delivery");
    let (runtime, _input_rx) = test_claude_runtime_handle("mailbox-rejected-persist-failure");
    let runtime_token = RuntimeToken::Claude(runtime.runtime_id.clone());
    {
        let mut inner = state.inner.lock().expect("state mutex poisoned");
        let index = inner
            .find_session_index(&target_id)
            .expect("target should exist");
        let record = inner
            .session_mut_by_index(index)
            .expect("target index should be valid");
        record.queued_prompts.clear();
        sync_pending_prompts(record);
        record.runtime = SessionRuntime::Claude(runtime);
        record.active_turn_generation = 1;
        record.active_turn_mailbox_notification = Some(MailboxNotificationDelivery {
            typed_test_request: false,
            mailbox_id: receipt.mailbox_id.clone(),
            session_id: target_id.clone(),
            through_sequence: receipt.sequence,
        });
        record.session.status = SessionStatus::Active;
        record.session.preview = "MAILBOX TURN".to_owned();
    }

    let failing_persistence_path = test_temp_dir().join(format!(
        "termal-mailbox-rejected-persist-failure-{}",
        uuid::Uuid::new_v4()
    ));
    fs::create_dir_all(&failing_persistence_path)
        .expect("failing persistence directory should exist");
    state.shutdown_persist_blocking();
    state.persistence_path = Arc::new(failing_persistence_path.clone());

    assert!(record_rejected_turn_dispatch(
        &state,
        &target_id,
        "runtime command channel rejected the mailbox turn",
        Some(&MailboxNotificationDelivery {
            typed_test_request: false,
            mailbox_id: receipt.mailbox_id.clone(),
            session_id: target_id.clone(),
            through_sequence: receipt.sequence,
        }),
        &runtime_token,
        1,
    ));

    let inner = state.inner.lock().expect("state mutex poisoned");
    let target = inner
        .sessions
        .iter()
        .find(|record| record.session.id == target_id)
        .expect("target should remain present");
    assert_eq!(target.session.status, SessionStatus::Error);
    assert!(target.active_turn_mailbox_notification.is_none());
    assert_eq!(target.queued_prompts.len(), 1);
    assert_eq!(
        target.queued_prompts[0]
            .pending_prompt
            .source
            .as_ref()
            .and_then(|source| source.mailbox.as_ref())
            .map(|mailbox| mailbox.sequence),
        Some(receipt.sequence)
    );
    drop(inner);
    assert_eq!(
        state
            .mailbox_store
            .read_message(&target_id, &receipt.message_id)
            .expect("delivery state should remain readable")
            .notification_state,
        "deliveredToIdleSession"
    );

    remove_test_directory(failing_persistence_path);
}

// Engram settings rotation owns runtime teardown outside the ordinary turn
// failure path. The exact mailbox delivery still has to be restored before the
// replacement runtime is allowed to drain the queue.
#[test]
fn engram_runtime_revocation_restores_the_active_mailbox_wake() {
    let (state, sender_id, target_id) = mailbox_test_state();
    let receipt = state
        .append_mailbox_message_and_notify(&sender_id, mailbox_send_request(&target_id))
        .expect("mailbox wake should queue");
    let (runtime, input_rx) = test_claude_runtime_handle("engram-mailbox-revocation-runtime");
    {
        let mut inner = state.inner.lock().expect("state mutex poisoned");
        let index = inner
            .find_session_index(&target_id)
            .expect("target should exist");
        inner.sessions[index].runtime = SessionRuntime::Claude(runtime);
        inner.sessions[index].session.status = SessionStatus::Idle;
    }
    let dispatch = state
        .dispatch_next_queued_turn(&target_id, false)
        .expect("mailbox queue drain should succeed")
        .expect("mailbox wake should dispatch");
    deliver_turn_dispatch(&state, dispatch).expect("runtime should accept the mailbox wake");
    assert!(matches!(
        recv_within_guard(
            &input_rx,
            "engram runtime revocation restores the active mailbox wake: runtime command 1"
        ),
        Ok(ClaudeRuntimeCommand::Prompt(_))
    ));

    let mut batch = {
        let mut inner = state.inner.lock().expect("state mutex poisoned");
        claim_engram_mcp_runtime_revocations_locked(&mut inner, std::slice::from_ref(&target_id))
    };
    let target = batch.targets.pop().expect("runtime should be claimable");
    let finalization =
        state.finish_revoked_engram_mcp_runtime_if_matches(&target, false, false, None);
    assert!(finalization.failures.is_empty());
    assert!(
        finalization
            .completion
            .as_ref()
            .is_some_and(|completion| completion.should_dispatch_next),
        "successful revocation should allow the restored wake on a replacement runtime"
    );

    let inner = state.inner.lock().expect("state mutex poisoned");
    let target = inner
        .sessions
        .iter()
        .find(|record| record.session.id == target_id)
        .expect("target should remain present");
    assert!(target.active_turn_mailbox_notification.is_none());
    assert_eq!(target.queued_prompts.len(), 1);
    assert_eq!(target.queued_prompts[0].source, QueuedPromptSource::Mailbox);
    assert!(matches!(target.runtime, SessionRuntime::None));
    drop(inner);
    assert_eq!(
        state
            .mailbox_store
            .read_message(&target_id, &receipt.message_id)
            .expect("recovered delivery should remain readable")
            .notification_state,
        "recoveredWake"
    );
}

#[test]
fn errored_mailbox_turn_is_restored_without_immediate_redispatch() {
    let (state, sender_id, target_id) = mailbox_test_state();
    let receipt = state
        .append_mailbox_message_and_notify(&sender_id, mailbox_send_request(&target_id))
        .expect("mailbox wake should queue");
    let (runtime, input_rx) = test_claude_runtime_handle("errored-mailbox-runtime");
    let runtime_token = RuntimeToken::Claude(runtime.runtime_id.clone());
    {
        let mut inner = state.inner.lock().expect("state mutex poisoned");
        let index = inner
            .find_session_index(&target_id)
            .expect("target should exist");
        inner.sessions[index].runtime = SessionRuntime::Claude(runtime);
        inner.sessions[index].session.status = SessionStatus::Idle;
    }
    let dispatch = state
        .dispatch_next_queued_turn(&target_id, false)
        .expect("mailbox queue drain should succeed")
        .expect("mailbox wake should dispatch");
    deliver_turn_dispatch(&state, dispatch).expect("runtime should accept the mailbox wake");
    assert!(matches!(
        recv_within_guard(
            &input_rx,
            "errored mailbox turn is restored without immediate redispatch: runtime command 1"
        ),
        Ok(ClaudeRuntimeCommand::Prompt(_))
    ));

    state
        .mark_turn_error_if_runtime_matches(&target_id, &runtime_token, "agent error")
        .expect("turn error should restore its mailbox wake");
    assert!(matches!(
        input_rx.try_recv(),
        Err(mpsc::TryRecvError::Empty)
    ));
    let inner = state.inner.lock().expect("state mutex poisoned");
    let target = inner
        .sessions
        .iter()
        .find(|record| record.session.id == target_id)
        .expect("target should remain present");
    assert_eq!(target.session.status, SessionStatus::Error);
    assert!(target.orchestrator_auto_dispatch_blocked);
    assert_eq!(target.queued_prompts.len(), 1);
    assert_eq!(target.queued_prompts[0].source, QueuedPromptSource::Mailbox);
    drop(inner);
    assert_eq!(
        state
            .mailbox_store
            .read_message(&target_id, &receipt.message_id)
            .expect("recovered delivery should remain readable")
            .notification_state,
        "recoveredWake"
    );
}

#[test]
fn runtime_exit_restores_the_mailbox_wake_and_pauses_automatic_dispatch() {
    let (state, sender_id, target_id) = mailbox_test_state();
    let receipt = state
        .append_mailbox_message_and_notify(&sender_id, mailbox_send_request(&target_id))
        .expect("mailbox wake should queue");
    let (runtime, input_rx) = test_claude_runtime_handle("exited-mailbox-runtime");
    let runtime_token = RuntimeToken::Claude(runtime.runtime_id.clone());
    {
        let mut inner = state.inner.lock().expect("state mutex poisoned");
        let index = inner
            .find_session_index(&target_id)
            .expect("target should exist");
        inner.sessions[index].runtime = SessionRuntime::Claude(runtime);
        inner.sessions[index].session.status = SessionStatus::Idle;
    }
    let dispatch = state
        .dispatch_next_queued_turn(&target_id, false)
        .expect("mailbox queue drain should succeed")
        .expect("mailbox wake should dispatch");
    deliver_turn_dispatch(&state, dispatch).expect("runtime should accept the mailbox wake");
    assert!(matches!(
        recv_within_guard(
            &input_rx,
            "runtime exit restores the mailbox wake and pauses automatic dispatch: runtime command 1"
        ),
        Ok(ClaudeRuntimeCommand::Prompt(_))
    ));

    state
        .handle_runtime_exit_if_matches(&target_id, &runtime_token, Some("mailbox runtime exited"))
        .expect("runtime exit should restore its mailbox wake");
    let inner = state.inner.lock().expect("state mutex poisoned");
    let target = inner
        .sessions
        .iter()
        .find(|record| record.session.id == target_id)
        .expect("target should remain present");
    assert_eq!(target.session.status, SessionStatus::Error);
    assert!(target.orchestrator_auto_dispatch_blocked);
    assert_eq!(target.queued_prompts.len(), 1);
    assert_eq!(target.queued_prompts[0].source, QueuedPromptSource::Mailbox);
    drop(inner);
    assert_eq!(
        state
            .mailbox_store
            .read_message(&target_id, &receipt.message_id)
            .expect("recovered delivery should remain readable")
            .notification_state,
        "recoveredWake"
    );
}

#[test]
/// A wake sent to a session whose queue head is a held Engram prompt (a
/// delivery withheld and not yet released) reports a held disposition, and
/// the message's stored receipt keeps it.
fn a_mailbox_wake_to_a_held_engram_head_reports_a_held_disposition() {
    let (state, codex_id, claude_id) = mailbox_test_state();
    let (runtime, input_rx, _process) = test_shared_codex_runtime("mailbox-held-engram-head");
    install_single_wire_codex_fixture(&state, Some(runtime));
    {
        let mut inner = state.inner.lock().expect("state mutex poisoned");
        let codex_index = inner
            .find_session_index(&codex_id)
            .expect("Codex target should exist");
        let target = inner
            .session_mut_by_index(codex_index)
            .expect("Codex target should exist");
        target.session.status = SessionStatus::Idle;
        target.queued_prompts.push_front(QueuedPromptRecord {
            engram_ordinary_handoff: false,
            engram_waiting: false,
            promoted_message_index: None,
            promotion_disposition_known: true,
            engram_bind: None,
            engram_evaluate: None,
            engram_interrupted: true,
            source: QueuedPromptSource::User,
            attachments: Vec::new(),
            pending_prompt: PendingPrompt {
                engram_interrupted: true,
                is_engram_retained: true,
                attachments: Vec::new(),
                id: "held-engram-head".to_owned(),
                timestamp: stamp_now(),
                text: "a prompt whose delivery was withheld".to_owned(),
                expanded_text: None,
                source: None,
            },
        });
        target.set_auto_dispatch_blocked(true);
        sync_pending_prompts(target);
    }

    let request = || {
        let mut request = mailbox_send_request(&codex_id);
        request.idempotency_key = "held-engram-head-wake".to_owned();
        request
    };
    let receipt = state
        .append_mailbox_message_and_notify(&claude_id, request())
        .expect("the durable message should append behind the held head");

    assert_eq!(receipt.notification_disposition, "heldBehindPausedQueue");
    assert!(matches!(
        input_rx.try_recv(),
        Err(mpsc::TryRecvError::Empty)
    ));
    // The stored receipt keeps the original disposition.
    let again = state
        .append_mailbox_message_and_notify(&claude_id, request())
        .expect("the retried send returns the stored receipt");
    assert!(again.duplicate);
    assert_eq!(again.notification_disposition, "heldBehindPausedQueue");
}

#[test]
fn idle_blocked_receiver_queues_its_first_mailbox_wake_without_reactivation() {
    let (state, codex_id, claude_id) = mailbox_test_state();
    let (runtime, input_rx, _process) = test_shared_codex_runtime("mailbox-stopped-session-pause");
    install_single_wire_codex_fixture(&state, Some(runtime));
    {
        let mut inner = state.inner.lock().expect("state mutex poisoned");
        let codex_index = inner
            .find_session_index(&codex_id)
            .expect("Codex target should exist");
        let target = inner
            .session_mut_by_index(codex_index)
            .expect("Codex target should exist");
        target.session.status = SessionStatus::Idle;
        target.orchestrator_auto_dispatch_blocked = true;
        assert!(target.queued_prompts.is_empty());
    }

    let mut request = mailbox_send_request(&codex_id);
    request.idempotency_key = "stopped-session-first-wake".to_owned();
    let receipt = state
        .append_mailbox_message_and_notify(&claude_id, request)
        .expect("the durable message should append without waking the stopped session");

    // No turn runs: the wake waits for the paused queue, not behind a turn.
    assert_eq!(receipt.notification_disposition, "heldBehindPausedQueue");
    assert!(matches!(
        input_rx.try_recv(),
        Err(mpsc::TryRecvError::Empty)
    ));
    let inner = state.inner.lock().expect("state mutex poisoned");
    let target = inner
        .sessions
        .iter()
        .find(|record| record.session.id == codex_id)
        .expect("Codex target should remain present");
    assert_eq!(target.session.status, SessionStatus::Idle);
    assert!(target.orchestrator_auto_dispatch_blocked);
    assert_eq!(target.queued_prompts.len(), 1);
    assert_eq!(target.queued_prompts[0].source, QueuedPromptSource::Mailbox);
}

#[test]
fn dispatch_coalescing_never_regresses_to_an_older_sequence() {
    let (state, sender_id, target_id) = mailbox_test_state();
    let first = state
        .append_mailbox_message_and_notify(&sender_id, mailbox_send_request(&target_id))
        .expect("first mailbox wake should queue");
    let mut second_request = mailbox_send_request(&target_id);
    second_request.idempotency_key = "dispatch-sequence-2".to_owned();
    second_request.message = "Newer durable message owns the retained wake.".to_owned();
    let second = state
        .append_mailbox_message_and_notify(&sender_id, second_request)
        .expect("second mailbox wake should coalesce");

    let stale_dispatch = state
        .dispatch_turn(
            &target_id,
            SendMessageRequest {
                text: "Stale wake that acquired the state lock last.".to_owned(),
                expanded_text: None,
                attachments: Vec::new(),
                source_session_id: Some(sender_id),
                source_mailbox: Some(MailboxMessageSource {
                    mailbox_id: first.mailbox_id,
                    message_id: first.message_id,
                    sequence: first.sequence,
                    unread_count: first.unread_depth,
                }),
            },
        )
        .expect("stale wake should coalesce without replacing newer metadata");
    assert!(matches!(stale_dispatch, DispatchTurnResult::Queued));

    let inner = state.inner.lock().expect("state mutex poisoned");
    let target = inner
        .sessions
        .iter()
        .find(|record| record.session.id == target_id)
        .expect("target should exist");
    assert_eq!(target.queued_prompts.len(), 1);
    let pending = &target.queued_prompts[0].pending_prompt;
    let source = pending
        .source
        .as_ref()
        .and_then(|source| source.mailbox.as_ref())
        .expect("retained wake should have mailbox metadata");
    assert_eq!(source.message_id, second.message_id);
    assert_eq!(source.sequence, second.sequence);
    assert_eq!(source.unread_count, second.unread_depth);
    assert!(pending.text.contains(&format!("#{}", second.sequence)));
}

#[test]
fn fresh_inbound_wake_coalesces_and_dispatches_recovered_mailbox_prompt_once() {
    let (state, sender_id, target_id) = mailbox_test_state();
    let first = state
        .append_mailbox_message_and_notify(&sender_id, mailbox_send_request(&target_id))
        .expect("first mailbox wake should queue while the target is busy");
    state
        .mailbox_store
        .set_notification_state(&first.message_id, "recoveredWake")
        .expect("test should model the queued state produced by boot recovery");
    let input_rx = {
        let mut inner = state.inner.lock().expect("state mutex poisoned");
        let target_index = inner
            .find_session_index(&target_id)
            .expect("target should exist");
        let (runtime, input_rx) = test_claude_runtime_handle("idle-coalesced-mailbox-runtime");
        let target = inner
            .session_mut_by_index(target_index)
            .expect("target should exist");
        target.session.status = SessionStatus::Idle;
        target.runtime = SessionRuntime::Claude(runtime);
        input_rx
    };

    let mut second_request = mailbox_send_request(&target_id);
    second_request.idempotency_key = "idle-coalesced-dispatch-2".to_owned();
    second_request.message = "The coalesced wake itself starts now.".to_owned();
    let second = state
        .append_mailbox_message_and_notify(&sender_id, second_request)
        .expect("second mailbox send should coalesce and dispatch");
    assert_eq!(second.mailbox_id, first.mailbox_id);
    assert_eq!(
        second.notification_disposition, "deliveredToIdleSession",
        "the receipt must describe the mailbox wake that actually started"
    );
    assert!(matches!(
        recv_within_guard(
            &input_rx,
            "fresh inbound wake coalesces and dispatches recovered mailbox prompt once: runtime command 1"
        ),
        Ok(ClaudeRuntimeCommand::Prompt(_))
    ));
    assert!(
        matches!(input_rx.try_recv(), Err(mpsc::TryRecvError::Empty)),
        "the fresh wake must update and dispatch the recovered prompt, not add a second turn"
    );
    {
        let inner = state.inner.lock().expect("state mutex poisoned");
        let target = inner
            .sessions
            .iter()
            .find(|record| record.session.id == target_id)
            .expect("target should exist");
        assert!(
            target.queued_prompts.is_empty(),
            "the coalesced mailbox prompt should be promoted exactly once"
        );
    }
    for message_id in [&first.message_id, &second.message_id] {
        assert_eq!(
            state
                .mailbox_store
                .read_message(&target_id, message_id)
                .expect("covered notification state should read")
                .notification_state,
            "deliveredToIdleSession"
        );
    }
}

#[test]
fn recovery_never_regresses_an_existing_wake_to_an_older_sequence() {
    let (state, sender_id, target_id) = mailbox_test_state();
    let first = state
        .append_mailbox_message_and_notify(&sender_id, mailbox_send_request(&target_id))
        .expect("first mailbox wake should queue");
    let mut second_request = mailbox_send_request(&target_id);
    second_request.idempotency_key = "recovery-sequence-2".to_owned();
    second_request.message = "Newer durable message owns the retained wake.".to_owned();
    let second = state
        .append_mailbox_message_and_notify(&sender_id, second_request)
        .expect("second mailbox wake should coalesce");
    state
        .mailbox_store
        .set_notification_state(&first.message_id, "durableButNotWoken")
        .expect("test should simulate an older lost wake");

    state
        .reconcile_never_woken_mailbox_notifications_for_session(&target_id)
        .expect("recovery should succeed");

    let inner = state.inner.lock().expect("state mutex poisoned");
    let target = inner
        .sessions
        .iter()
        .find(|record| record.session.id == target_id)
        .expect("target should exist");
    assert_eq!(target.queued_prompts.len(), 1);
    let pending = &target.queued_prompts[0].pending_prompt;
    let source = pending
        .source
        .as_ref()
        .and_then(|source| source.mailbox.as_ref())
        .expect("retained wake should have mailbox metadata");
    assert_eq!(source.message_id, second.message_id);
    assert_eq!(source.sequence, second.sequence);
    assert!(pending.text.contains(&format!("#{}", second.sequence)));
}

// Acknowledgement advances the data cursor only (here through the legacy
// numeric acknowledgement route). The accepted wake keeps its place; its
// visible text stops claiming unread mail at once.
#[tokio::test]
async fn acknowledgement_keeps_the_queued_wake_and_rewrites_its_text() {
    let (state, sender_id, target_id) = mailbox_test_state();
    let receipt = state
        .append_mailbox_message_and_notify(&sender_id, mailbox_send_request(&target_id))
        .expect("mailbox send should queue one wake-up");
    let base = format!("/api/sessions/{target_id}/mailboxes/{}", receipt.mailbox_id);
    mailbox_cursor_http_post(
        &state,
        format!("{base}/read"),
        json!({"issueReceipt": true}),
    )
    .await;
    let summary = mailbox_cursor_http_post(
        &state,
        format!("{base}/acknowledge"),
        json!({"expectedProcessedThrough": 0, "processedThrough": receipt.sequence}),
    )
    .await;
    assert_eq!(summary["unreadCount"], 0);

    let inner = state.inner.lock().expect("state mutex poisoned");
    let target = inner
        .sessions
        .iter()
        .find(|record| record.session.id == target_id)
        .expect("target should exist");
    assert_eq!(
        target.queued_prompts.len(),
        1,
        "acknowledging the data must not cancel the accepted wake"
    );
    let text = &target.queued_prompts[0].pending_prompt.text;
    assert!(text.contains("already acknowledged"), "{text}");
    assert!(!text.contains("unread message(s)"), "{text}");
    assert_eq!(
        &target.session.pending_prompts[0].text, text,
        "the public pending-prompt projection must stay in sync"
    );
}

// A zero-unread head is dropped only when the row's delivery record shows a
// handoff already covered its boundary; an acknowledgement alone keeps it
// (see `mailboxes/acknowledged_wake.rs`). No production path is known to leave
// a non-retained queued head over a delivered row, so this branch is
// defensive and the delivery record is written directly.
#[test]
fn queue_drain_skips_a_wake_whose_boundary_a_handoff_already_covered() {
    let (state, sender_id, target_id) = mailbox_test_state();
    let receipt = state
        .append_mailbox_message_and_notify(&sender_id, mailbox_send_request(&target_id))
        .expect("mailbox send should queue one wake-up");
    state
        .mailbox_store
        .read_range(&target_id, &receipt.mailbox_id, None, 10)
        .unwrap();
    state
        .mailbox_store
        .acknowledge(&target_id, &receipt.mailbox_id, 0, receipt.sequence)
        .expect("the test should advance the durable cursor without queue cleanup");
    state
        .mailbox_store
        .mark_notifications_delivered_through(&target_id, &receipt.mailbox_id, receipt.sequence)
        .expect("the test should record the covering handoff");

    let input_rx = {
        let mut inner = state.inner.lock().expect("state mutex poisoned");
        let prompt_id = inner.next_message_id();
        let target_index = inner
            .find_session_index(&target_id)
            .expect("target should exist");
        let (runtime, input_rx) = test_claude_runtime_handle("stale-mailbox-wake-runtime");
        let target = inner
            .session_mut_by_index(target_index)
            .expect("target should exist");
        queue_prompt_on_record(
            target,
            PendingPrompt {
                engram_interrupted: false,
                is_engram_retained: false,
                attachments: Vec::new(),
                id: prompt_id,
                timestamp: stamp_now(),
                text: "ordinary queued prompt".to_owned(),
                expanded_text: None,
                source: None,
            },
            Vec::new(),
        );
        target.session.status = SessionStatus::Idle;
        target.runtime = SessionRuntime::Claude(runtime);
        input_rx
    };

    let dispatch = state
        .dispatch_next_queued_turn(&target_id, true)
        .expect("queue drain should succeed")
        .expect("ordinary prompt should remain after the covered wake is dropped");
    let prompt = match &dispatch {
        TurnDispatch::PersistentClaude { command, .. } => command.text.as_str(),
        _ => panic!("expected Claude ordinary prompt"),
    };
    assert_eq!(prompt, "ordinary queued prompt");
    deliver_turn_dispatch(&state, dispatch).expect("runtime should accept the ordinary prompt");
    assert!(matches!(
        recv_within_guard(
            &input_rx,
            "queue drain skips a wake a handoff already covered: runtime command 1"
        ),
        Ok(ClaudeRuntimeCommand::Prompt(_))
    ));

    let inner = state.inner.lock().expect("state mutex poisoned");
    let target = inner
        .sessions
        .iter()
        .find(|record| record.session.id == target_id)
        .expect("target should exist");
    assert!(target.queued_prompts.is_empty());
    assert!(
        target.session.messages.iter().all(|message| {
            !matches!(
                message,
                Message::Text {
                    source: Some(source),
                    ..
                } if source.is_mailbox()
            )
        }),
        "the stale mailbox wake must not become a transcript turn"
    );
}

#[test]
fn delivered_unacknowledged_notification_does_not_loop_or_starve_user_prompt() {
    let (state, sender_id, target_id) = mailbox_test_state();
    let receipt = state
        .append_mailbox_message_and_notify(&sender_id, mailbox_send_request(&target_id))
        .expect("mailbox send should queue one wake-up");
    state
        .dispatch_turn(
            &target_id,
            SendMessageRequest {
                text: "ordinary queued prompt".to_owned(),
                expanded_text: None,
                attachments: Vec::new(),
                source_session_id: None,
                source_mailbox: None,
            },
        )
        .expect("ordinary prompt should queue behind the active turn");

    let input_rx = {
        let mut inner = state.inner.lock().expect("state mutex poisoned");
        let target_index = inner
            .find_session_index(&target_id)
            .expect("target should exist");
        let (runtime, input_rx) = test_claude_runtime_handle("mailbox-loop-runtime");
        let target = inner
            .session_mut_by_index(target_index)
            .expect("target should exist");
        target.session.status = SessionStatus::Idle;
        target.runtime = SessionRuntime::Claude(runtime);
        assert_eq!(
            target
                .queued_prompts
                .iter()
                .map(|queued| queued.source)
                .collect::<Vec<_>>(),
            vec![QueuedPromptSource::Mailbox, QueuedPromptSource::User]
        );
        input_rx
    };

    let first = state
        .dispatch_next_queued_turn(&target_id, true)
        .expect("mailbox wake should dispatch")
        .expect("mailbox wake should exist");
    let first_prompt = match &first {
        TurnDispatch::PersistentClaude { command, .. } => command.text.clone(),
        _ => panic!("expected Claude mailbox wake"),
    };
    assert_eq!(
        first_prompt,
        mailbox_notification_text(
            &receipt.mailbox_id,
            1,
            receipt.sequence,
            "Sol",
            Some("architecture"),
        ),
        "human-only queue presentation must not rewrite the agent-facing activation prompt"
    );
    deliver_turn_dispatch(&state, first).expect("runtime should accept the mailbox wake");
    assert!(matches!(
        recv_within_guard(
            &input_rx,
            "delivered unacknowledged notification does not loop or starve user prompt: runtime command 1"
        ),
        Ok(ClaudeRuntimeCommand::Prompt(_))
    ));
    assert_eq!(
        state
            .mailbox_store
            .read_message(&target_id, &receipt.message_id)
            .expect("notification state should read")
            .notification_state,
        "deliveredToIdleSession"
    );
    assert!(
        state
            .mailbox_store
            .unread_wakeups_for_session(&target_id)
            .expect("notification state should read")
            .is_empty(),
        "runtime acceptance marks every coalesced inbound notification delivered even before ack"
    );
    assert_eq!(
        state
            .mailbox_store
            .list_for_session(&target_id)
            .expect("mailbox summary should read")[0]
            .unread_count,
        1,
        "delivery and acknowledgement remain separate"
    );

    {
        let mut inner = state.inner.lock().expect("state mutex poisoned");
        let target_index = inner
            .find_session_index(&target_id)
            .expect("target should exist");
        inner.sessions[target_index].session.status = SessionStatus::Idle;
    }
    let second = state
        .dispatch_next_queued_turn(&target_id, true)
        .expect("ordinary prompt should dispatch")
        .expect("ordinary prompt should remain queued");
    let second_prompt = match second {
        TurnDispatch::PersistentClaude { command, .. } => command.text,
        _ => panic!("expected Claude ordinary prompt"),
    };
    assert_eq!(second_prompt, "ordinary queued prompt");

    {
        let mut inner = state.inner.lock().expect("state mutex poisoned");
        let target_index = inner
            .find_session_index(&target_id)
            .expect("target should exist");
        inner.sessions[target_index].session.status = SessionStatus::Idle;
    }
    assert!(
        state
            .dispatch_next_queued_turn(&target_id, true)
            .expect("empty queue drain should succeed")
            .is_none(),
        "an unacknowledged delivered notification must not recreate itself"
    );
}

#[test]
fn mailbox_remains_available_after_state_persist_worker_shutdown() {
    let (state, sender_id, target_id) = mailbox_test_state();
    state.shutdown_persist_blocking();
    assert!(!state.persist_worker_alive.load(Ordering::Acquire));

    let receipt = state
        .append_mailbox_message_and_notify(&sender_id, mailbox_send_request(&target_id))
        .expect("mailbox send must bypass the stopped state persist worker");
    assert_eq!(
        state
            .mailbox_store
            .read_message(&target_id, &receipt.message_id)
            .expect("committed mailbox message should remain readable")
            .body,
        "The durable body must never enter the target prompt."
    );
}

#[test]
fn reopened_mailbox_store_recovers_lost_wake_before_receivers_next_turn() {
    let (state, sender_id, target_id) = mailbox_test_state();
    let coordination_path = resolve_coordination_persistence_path(state.persistence_path.as_ref());
    let committed = state
        .mailbox_store
        .append(&MailboxAppendInput {
            sender_session_id: sender_id.clone(),
            sender_name: "Sol".to_owned(),
            target_session_id: target_id.clone(),
            target_name: "Fable".to_owned(),
            body: "Committed before a simulated crash.".to_owned(),
            idempotency_key: "lost-wake-1".to_owned(),
            topic: Some("recovery".to_owned()),
            state_stamp: None,
        })
        .expect("body should commit without attempting notification");
    {
        let mut inner = state.inner.lock().expect("state mutex poisoned");
        let target_index = inner
            .find_session_index(&target_id)
            .expect("target should exist");
        let (runtime, _input_rx) = test_claude_runtime_handle("mailbox-recovery-runtime");
        let target = inner
            .session_mut_by_index(target_index)
            .expect("target should exist");
        target.session.status = SessionStatus::Idle;
        target.runtime = SessionRuntime::Claude(runtime);
        assert!(target.queued_prompts.is_empty());
    }

    let restarted = AppState {
        mailbox_store: Arc::new(
            MailboxStore::open(&coordination_path).expect("mailbox store should reopen"),
        ),
        ..state.clone()
    };
    let result = restarted
        .dispatch_turn(
            &target_id,
            SendMessageRequest {
                text: "ordinary next-turn prompt".to_owned(),
                expanded_text: None,
                attachments: Vec::new(),
                source_session_id: None,
                source_mailbox: None,
            },
        )
        .expect("next turn should recover unread mailbox metadata");
    let runtime_prompt = match result {
        DispatchTurnResult::DispatchedAfterQueue(TurnDispatch::PersistentClaude {
            command,
            ..
        }) => command.text,
        DispatchTurnResult::DispatchedAfterQueue(_) => {
            panic!("expected recovered mailbox wake to use the Claude runtime")
        }
        DispatchTurnResult::Dispatched(_) => {
            panic!("expected recovered mailbox wake to dispatch before the submitted prompt")
        }
        DispatchTurnResult::Queued => {
            panic!("idle receiver should dispatch the recovered mailbox wake")
        }
    };
    assert!(runtime_prompt.contains(&committed.mailbox_id));
    assert!(runtime_prompt.contains("termal_read_mailbox"));
    assert!(runtime_prompt.contains("Topic: recovery"));
    assert!(!runtime_prompt.contains("TERMAL_CLI"));
    assert!(
        !runtime_prompt.contains("Committed before a simulated crash."),
        "recovery wake must remain metadata-only"
    );
    let inner = restarted.inner.lock().expect("state mutex poisoned");
    let target = inner
        .sessions
        .iter()
        .find(|record| record.session.id == target_id)
        .expect("target should exist");
    assert_eq!(target.queued_prompts.len(), 1);
    assert_eq!(
        target.queued_prompts[0].pending_prompt.text,
        "ordinary next-turn prompt"
    );
}

#[test]
fn boot_recovers_a_delivered_notification_after_its_turn_dies_exactly_once() {
    let (state, sender_id, target_id) = mailbox_test_state();
    let coordination_path = resolve_coordination_persistence_path(state.persistence_path.as_ref());
    let committed = state
        .mailbox_store
        .append(&MailboxAppendInput {
            sender_session_id: sender_id,
            sender_name: "Sol".to_owned(),
            target_session_id: target_id.clone(),
            target_name: "Fable".to_owned(),
            body: "The first delivered turn died before acknowledgement.".to_owned(),
            idempotency_key: "dead-delivered-turn-1".to_owned(),
            topic: Some("recovery".to_owned()),
            state_stamp: None,
        })
        .expect("mailbox body should commit");
    state
        .mailbox_store
        .set_notification_state(&committed.message_id, "deliveredToIdleSession")
        .expect("the pre-crash wake should be recorded as delivered");
    let input_rx = {
        let mut inner = state.inner.lock().expect("state mutex poisoned");
        let target_index = inner
            .find_session_index(&target_id)
            .expect("target should exist");
        let (runtime, input_rx) =
            test_acp_runtime_handle(AcpAgent::Cursor, "mailbox-boot-recovery-runtime");
        state.install_test_acp_runtime_override(AcpAgent::Cursor, runtime);
        let target = inner
            .session_mut_by_index(target_index)
            .expect("target should exist");
        target.session.agent = Agent::Cursor;
        target.session.status = SessionStatus::Idle;
        target.runtime = SessionRuntime::None;
        target.queued_prompts.clear();
        sync_pending_prompts(target);
        input_rx
    };

    let restarted = AppState {
        mailbox_store: Arc::new(
            MailboxStore::open(&coordination_path).expect("mailbox store should reopen"),
        ),
        ..state.clone()
    };
    restarted
        .run_post_listen_boot()
        .expect("post-listen boot recovery should run");
    {
        let inner = restarted.inner.lock().expect("state mutex poisoned");
        let target = inner
            .sessions
            .iter()
            .find(|record| record.session.id == target_id)
            .expect("target should exist");
        assert_eq!(
            target.queued_prompts.len(),
            1,
            "boot should recreate the wake for an unread delivered message"
        );
        assert_eq!(target.queued_prompts[0].source, QueuedPromptSource::Mailbox);
        assert_eq!(target.session.pending_prompts.len(), 1);
        assert_eq!(
            target.session.status,
            SessionStatus::Idle,
            "boot recovery must not activate the receiving session"
        );
        assert!(
            matches!(target.runtime, SessionRuntime::None),
            "boot recovery must not spawn or attach an agent runtime"
        );
    }
    assert!(
        matches!(input_rx.try_recv(), Err(mpsc::TryRecvError::Empty)),
        "boot recovery must not deliver the recovered wake"
    );
    assert_eq!(
        restarted
            .mailbox_store
            .read_message(&target_id, &committed.message_id)
            .expect("recovery disposition should read")
            .notification_state,
        "recoveredWake",
        "boot recovery should record that the unread wake is queued again"
    );

    let recovered = restarted
        .dispatch_turn(
            &target_id,
            SendMessageRequest {
                text: "ordinary next-turn prompt".to_owned(),
                expanded_text: None,
                attachments: Vec::new(),
                source_session_id: None,
                source_mailbox: None,
            },
        )
        .expect("a genuine activation should drain the recovered wake first");
    let recovered = match recovered {
        DispatchTurnResult::DispatchedAfterQueue(dispatch) => dispatch,
        DispatchTurnResult::Dispatched(_) => {
            panic!("the ordinary prompt must not overtake the recovered wake")
        }
        DispatchTurnResult::Queued => {
            panic!("an idle receiver should dispatch the recovered wake")
        }
    };
    let recovered_prompt = match &recovered {
        TurnDispatch::PersistentAcp { command, .. } => command.prompt.clone(),
        _ => panic!("expected Cursor recovery wake"),
    };
    assert!(recovered_prompt.contains(&committed.mailbox_id));
    deliver_turn_dispatch(&restarted, recovered)
        .expect("runtime should accept the boot recovery wake");
    assert!(matches!(
        recv_within_guard(
            &input_rx,
            "boot recovers a delivered notification after its turn dies exactly once: runtime command 1"
        ),
        Ok(AcpRuntimeCommand::Prompt(_))
    ));

    {
        let inner = restarted.inner.lock().expect("state mutex poisoned");
        let target = inner
            .sessions
            .iter()
            .find(|record| record.session.id == target_id)
            .expect("target should exist");
        assert_eq!(
            target.queued_prompts.len(),
            1,
            "the activating prompt should remain queued behind the recovered wake"
        );
        assert_eq!(
            target.queued_prompts[0].pending_prompt.text,
            "ordinary next-turn prompt"
        );
        assert!(
            target
                .queued_prompts
                .iter()
                .all(|queued| queued.source != QueuedPromptSource::Mailbox),
            "the recovered mailbox wake should be promoted exactly once"
        );
    }
    assert_eq!(
        restarted
            .mailbox_store
            .read_message(&target_id, &committed.message_id)
            .expect("delivered recovery state should read")
            .notification_state,
        "deliveredToIdleSession",
        "runtime acceptance should advance the recovered wake to delivered"
    );
    assert_eq!(
        restarted
            .mailbox_store
            .list_for_session(&target_id)
            .expect("mailbox summary should read")[0]
            .unread_count,
        1,
        "delivery recovery must not acknowledge the durable message"
    );
}

#[test]
fn rejected_boot_recovery_wake_is_immediately_requeued() {
    let (state, sender_id, target_id) = mailbox_test_state();
    let committed = state
        .mailbox_store
        .append(&MailboxAppendInput {
            sender_session_id: sender_id,
            sender_name: "Sol".to_owned(),
            target_session_id: target_id.clone(),
            target_name: "Fable".to_owned(),
            body: "The recovered wake must survive runtime rejection.".to_owned(),
            idempotency_key: "rejected-boot-recovery-wake".to_owned(),
            topic: Some("recovery".to_owned()),
            state_stamp: None,
        })
        .expect("mailbox body should commit");
    state
        .mailbox_store
        .set_notification_state(&committed.message_id, "deliveredToIdleSession")
        .expect("the pre-crash wake should be recorded as delivered");

    {
        let mut inner = state.inner.lock().expect("state mutex poisoned");
        let target_index = inner
            .find_session_index(&target_id)
            .expect("target should exist");
        let (runtime, input_rx) =
            test_acp_runtime_handle(AcpAgent::Cursor, "rejected-boot-recovery-runtime");
        drop(input_rx);
        state.install_test_acp_runtime_override(AcpAgent::Cursor, runtime);
        let target = inner
            .session_mut_by_index(target_index)
            .expect("target should exist");
        target.session.agent = Agent::Cursor;
        target.session.status = SessionStatus::Idle;
        target.runtime = SessionRuntime::None;
        target.queued_prompts.clear();
        sync_pending_prompts(target);
    }

    state
        .run_post_listen_boot()
        .expect("post-listen boot recovery should run");
    let dispatch = state
        .dispatch_turn(
            &target_id,
            SendMessageRequest {
                text: "ordinary activation after restart".to_owned(),
                expanded_text: None,
                attachments: Vec::new(),
                source_session_id: None,
                source_mailbox: None,
            },
        )
        .expect("the genuine activation should promote the recovery wake");
    let dispatch = match dispatch {
        DispatchTurnResult::DispatchedAfterQueue(dispatch) => dispatch,
        _ => panic!("the recovered wake must stay ahead of the ordinary activation"),
    };
    deliver_turn_dispatch(&state, dispatch)
        .expect_err("the closed runtime channel should reject the recovered wake");

    assert_eq!(
        state
            .mailbox_store
            .read_message(&target_id, &committed.message_id)
            .expect("recovery state should remain readable")
            .notification_state,
        "recoveredWake"
    );
    {
        let inner = state.inner.lock().expect("state mutex poisoned");
        let target = inner
            .sessions
            .iter()
            .find(|record| record.session.id == target_id)
            .expect("target should exist");
        assert_eq!(
            target.queued_prompts.front().map(|queued| queued.source),
            Some(QueuedPromptSource::Mailbox),
            "runtime rejection must immediately recreate the durable recovery wake"
        );
        assert!(
            target
                .queued_prompts
                .iter()
                .any(|queued| queued.pending_prompt.text == "ordinary activation after restart"),
            "the activation that exposed the failed channel must remain queued behind the wake"
        );
    }

    let (runtime, input_rx) =
        test_acp_runtime_handle(AcpAgent::Cursor, "accepted-recovery-retry-runtime");
    state.install_test_acp_runtime_override(AcpAgent::Cursor, runtime);
    let retry = state
        .dispatch_turn(
            &target_id,
            SendMessageRequest {
                text: "second genuine activation".to_owned(),
                expanded_text: None,
                attachments: Vec::new(),
                source_session_id: None,
                source_mailbox: None,
            },
        )
        .expect("a later activation should retry the restored wake");
    let retry = match retry {
        DispatchTurnResult::DispatchedAfterQueue(dispatch) => dispatch,
        _ => panic!("the restored wake must remain ahead of later activations"),
    };
    deliver_turn_dispatch(&state, retry).expect("the replacement runtime should accept the wake");
    assert!(matches!(
        recv_within_guard(&input_rx, "rejected boot recovery wake is immediately requeued: runtime command 1"),
        Ok(AcpRuntimeCommand::Prompt(command)) if command.prompt.contains(&committed.mailbox_id)
    ));
    assert_eq!(
        state
            .mailbox_store
            .read_message(&target_id, &committed.message_id)
            .expect("accepted retry state should remain readable")
            .notification_state,
        "deliveredToIdleSession"
    );
    let inner = state.inner.lock().expect("state mutex poisoned");
    let target = inner
        .sessions
        .iter()
        .find(|record| record.session.id == target_id)
        .expect("target should exist");
    assert!(
        target
            .queued_prompts
            .iter()
            .all(|queued| queued.source != QueuedPromptSource::Mailbox),
        "successful retry must remove the recovery wake exactly once"
    );
}

#[test]
fn boot_dispatches_committed_workflow_queue_heads() {
    let (state, _sender_id, target_id) = mailbox_test_state();
    let input_rx = {
        let mut inner = state.inner.lock().expect("state mutex poisoned");
        let target_index = inner
            .find_session_index(&target_id)
            .expect("target should exist");
        let (runtime, input_rx) =
            test_acp_runtime_handle(AcpAgent::Cursor, "workflow-boot-recovery-runtime");
        state.install_test_acp_runtime_override(AcpAgent::Cursor, runtime);
        let target = inner
            .session_mut_by_index(target_index)
            .expect("target should exist");
        target.session.agent = Agent::Cursor;
        target.session.status = SessionStatus::Idle;
        target.runtime = SessionRuntime::None;
        target.queued_prompts.clear();
        queue_orchestrator_prompt_on_record(
            target,
            PendingPrompt {
                engram_interrupted: false,
                is_engram_retained: false,
                attachments: Vec::new(),
                id: "committed-workflow-resume".to_owned(),
                timestamp: stamp_now(),
                text: "resume committed delegation or orchestrator workflow".to_owned(),
                expanded_text: None,
                source: None,
            },
            Vec::new(),
        );
        input_rx
    };

    state
        .run_post_listen_boot()
        .expect("post-listen boot recovery should run");

    assert!(matches!(
        recv_within_guard(&input_rx, "boot dispatches committed workflow queue heads: runtime command 1"),
        Ok(AcpRuntimeCommand::Prompt(command))
            if command.prompt == "resume committed delegation or orchestrator workflow"
    ));
    let inner = state.inner.lock().expect("state mutex poisoned");
    let target = inner
        .sessions
        .iter()
        .find(|record| record.session.id == target_id)
        .expect("target should exist");
    assert!(target.queued_prompts.is_empty());
    assert_eq!(target.session.status, SessionStatus::Active);
}

#[test]
fn boot_keeps_a_user_queue_barrier_and_workflow_behind_it_dormant() {
    let (state, _sender_id, target_id) = mailbox_test_state();
    let input_rx = {
        let mut inner = state.inner.lock().expect("state mutex poisoned");
        let target_index = inner
            .find_session_index(&target_id)
            .expect("target should exist");
        let (runtime, input_rx) =
            test_acp_runtime_handle(AcpAgent::Cursor, "user-boot-dormancy-runtime");
        state.install_test_acp_runtime_override(AcpAgent::Cursor, runtime);
        let target = inner
            .session_mut_by_index(target_index)
            .expect("target should exist");
        target.session.agent = Agent::Cursor;
        target.session.status = SessionStatus::Idle;
        target.runtime = SessionRuntime::None;
        target.queued_prompts.clear();
        queue_prompt_on_record(
            target,
            PendingPrompt {
                engram_interrupted: false,
                is_engram_retained: false,
                attachments: Vec::new(),
                id: "committed-user-prompt".to_owned(),
                timestamp: stamp_now(),
                text: "remain dormant until genuine activation".to_owned(),
                expanded_text: None,
                source: None,
            },
            Vec::new(),
        );
        queue_orchestrator_prompt_on_record(
            target,
            PendingPrompt {
                engram_interrupted: false,
                is_engram_retained: false,
                attachments: Vec::new(),
                id: "workflow-behind-user-barrier".to_owned(),
                timestamp: stamp_now(),
                text: "remain behind the committed user prompt".to_owned(),
                expanded_text: None,
                source: None,
            },
            Vec::new(),
        );
        input_rx
    };

    state
        .run_post_listen_boot()
        .expect("post-listen boot recovery should run");

    assert!(
        matches!(input_rx.try_recv(), Err(mpsc::TryRecvError::Empty)),
        "boot must not deliver an ordinary user queue head"
    );
    let inner = state.inner.lock().expect("state mutex poisoned");
    let target = inner
        .sessions
        .iter()
        .find(|record| record.session.id == target_id)
        .expect("target should exist");
    assert_eq!(target.queued_prompts.len(), 2);
    assert_eq!(target.queued_prompts[0].source, QueuedPromptSource::User);
    assert_eq!(
        target.queued_prompts[1].source,
        QueuedPromptSource::Orchestrator
    );
    assert_eq!(target.session.status, SessionStatus::Idle);
    assert!(matches!(target.runtime, SessionRuntime::None));
}

#[test]
fn boot_workflow_activation_drains_a_recovered_mailbox_wake_first() {
    let (state, sender_id, target_id) = mailbox_test_state();
    let committed = state
        .mailbox_store
        .append(&MailboxAppendInput {
            sender_session_id: sender_id,
            sender_name: "Sol".to_owned(),
            target_session_id: target_id.clone(),
            target_name: "Fable".to_owned(),
            body: "Unread mailbox body before workflow crash recovery.".to_owned(),
            idempotency_key: "mixed-mailbox-workflow-boot".to_owned(),
            topic: Some("recovery".to_owned()),
            state_stamp: None,
        })
        .expect("mailbox body should commit");
    state
        .mailbox_store
        .set_notification_state(&committed.message_id, "deliveredToIdleSession")
        .expect("the pre-crash wake should be recorded as delivered");

    let input_rx = {
        let mut inner = state.inner.lock().expect("state mutex poisoned");
        let target_index = inner
            .find_session_index(&target_id)
            .expect("target should exist");
        let (runtime, input_rx) =
            test_acp_runtime_handle(AcpAgent::Cursor, "mixed-boot-recovery-runtime");
        state.install_test_acp_runtime_override(AcpAgent::Cursor, runtime);
        let target = inner
            .session_mut_by_index(target_index)
            .expect("target should exist");
        target.session.agent = Agent::Cursor;
        target.session.status = SessionStatus::Idle;
        target.runtime = SessionRuntime::None;
        target.queued_prompts.clear();
        queue_orchestrator_prompt_on_record(
            target,
            PendingPrompt {
                engram_interrupted: false,
                is_engram_retained: false,
                attachments: Vec::new(),
                id: "committed-workflow-behind-mailbox".to_owned(),
                timestamp: stamp_now(),
                text: "resume workflow after recovered mailbox wake".to_owned(),
                expanded_text: None,
                source: None,
            },
            Vec::new(),
        );
        input_rx
    };

    state
        .run_post_listen_boot()
        .expect("post-listen boot recovery should run");

    let runtime_prompt = match recv_within_guard(
        &input_rx,
        "boot workflow activation drains a recovered mailbox wake first: runtime command 1",
    ) {
        Ok(AcpRuntimeCommand::Prompt(command)) => command.prompt,
        Ok(_) => panic!("expected recovered mailbox wake prompt dispatch"),
        Err(err) => panic!("expected recovered mailbox wake dispatch: {err}"),
    };
    assert!(runtime_prompt.contains(&committed.mailbox_id));
    assert!(
        !runtime_prompt.contains("resume workflow after recovered mailbox wake"),
        "the workflow activation must not overtake the recovered mailbox wake"
    );
    let inner = state.inner.lock().expect("state mutex poisoned");
    let target = inner
        .sessions
        .iter()
        .find(|record| record.session.id == target_id)
        .expect("target should exist");
    assert_eq!(target.queued_prompts.len(), 1);
    assert_eq!(
        target.queued_prompts[0].source,
        QueuedPromptSource::Orchestrator
    );
    assert_eq!(
        target.queued_prompts[0].pending_prompt.text,
        "resume workflow after recovered mailbox wake"
    );
    assert_eq!(target.session.status, SessionStatus::Active);
}

#[test]
fn boot_workflow_activation_retries_a_rejected_recovered_wake_once() {
    let (state, sender_id, target_id) = mailbox_test_state();
    let committed = state
        .mailbox_store
        .append(&MailboxAppendInput {
            sender_session_id: sender_id,
            sender_name: "Sol".to_owned(),
            target_session_id: target_id.clone(),
            target_name: "Fable".to_owned(),
            body: "Recovered wake survives one stale runtime before workflow recovery.".to_owned(),
            idempotency_key: "mixed-mailbox-workflow-rejected-boot".to_owned(),
            topic: Some("recovery".to_owned()),
            state_stamp: None,
        })
        .expect("mailbox body should commit");
    state
        .mailbox_store
        .set_notification_state(&committed.message_id, "deliveredToIdleSession")
        .expect("the pre-crash wake should be recorded as delivered");

    let (rejected_runtime, rejected_rx) =
        test_acp_runtime_handle(AcpAgent::Cursor, "rejected-mixed-boot-runtime");
    drop(rejected_rx);
    state.install_test_acp_runtime_override(AcpAgent::Cursor, rejected_runtime);
    let (accepted_runtime, accepted_rx) =
        test_acp_runtime_handle(AcpAgent::Cursor, "accepted-mixed-boot-retry-runtime");
    state.install_test_acp_runtime_override(AcpAgent::Cursor, accepted_runtime);
    {
        let mut inner = state.inner.lock().expect("state mutex poisoned");
        let target_index = inner
            .find_session_index(&target_id)
            .expect("target should exist");
        let target = inner
            .session_mut_by_index(target_index)
            .expect("target should exist");
        target.session.agent = Agent::Cursor;
        target.session.status = SessionStatus::Idle;
        target.runtime = SessionRuntime::None;
        target.queued_prompts.clear();
        queue_orchestrator_prompt_on_record(
            target,
            PendingPrompt {
                engram_interrupted: false,
                is_engram_retained: false,
                attachments: Vec::new(),
                id: "workflow-behind-rejected-recovery-wake".to_owned(),
                timestamp: stamp_now(),
                text: "resume workflow after the recovered wake retry".to_owned(),
                expanded_text: None,
                source: None,
            },
            Vec::new(),
        );
    }

    state
        .run_post_listen_boot()
        .expect("post-listen boot recovery should run");

    assert!(matches!(
        recv_within_guard(&accepted_rx, "boot workflow activation retries a rejected recovered wake once: request accepted 1"),
        Ok(AcpRuntimeCommand::Prompt(command)) if command.prompt.contains(&committed.mailbox_id)
    ));
    assert_eq!(
        state
            .mailbox_store
            .read_message(&target_id, &committed.message_id)
            .expect("accepted retry state should remain readable")
            .notification_state,
        "deliveredToIdleSession"
    );
    let inner = state.inner.lock().expect("state mutex poisoned");
    let target = inner
        .sessions
        .iter()
        .find(|record| record.session.id == target_id)
        .expect("target should exist");
    assert_eq!(target.session.status, SessionStatus::Active);
    assert_eq!(target.queued_prompts.len(), 1);
    assert_eq!(
        target.queued_prompts[0].source,
        QueuedPromptSource::Orchestrator
    );
    assert_eq!(
        target.queued_prompts[0].pending_prompt.text,
        "resume workflow after the recovered wake retry"
    );
}

#[test]
fn boot_requeues_a_rejected_workflow_head_for_a_later_recovery_pass() {
    let (state, _sender_id, target_id) = mailbox_test_state();
    let (rejected_runtime, rejected_rx) =
        test_acp_runtime_handle(AcpAgent::Cursor, "rejected-workflow-head-runtime");
    drop(rejected_rx);
    state.install_test_acp_runtime_override(AcpAgent::Cursor, rejected_runtime);
    {
        let mut inner = state.inner.lock().expect("state mutex poisoned");
        let target_index = inner
            .find_session_index(&target_id)
            .expect("target should exist");
        let target = inner
            .session_mut_by_index(target_index)
            .expect("target should exist");
        target.session.agent = Agent::Cursor;
        target.session.status = SessionStatus::Idle;
        target.runtime = SessionRuntime::None;
        target.queued_prompts.clear();
        queue_orchestrator_prompt_on_record(
            target,
            PendingPrompt {
                engram_interrupted: false,
                is_engram_retained: false,
                attachments: Vec::new(),
                id: "rejected-workflow-head".to_owned(),
                timestamp: stamp_now(),
                text: "retry this committed workflow on the next recovery pass".to_owned(),
                expanded_text: None,
                source: None,
            },
            Vec::new(),
        );
    }

    state
        .run_post_listen_boot()
        .expect("post-listen boot recovery should run");

    {
        let inner = state.inner.lock().expect("state mutex poisoned");
        let target = inner
            .sessions
            .iter()
            .find(|record| record.session.id == target_id)
            .expect("target should exist");
        assert_eq!(target.session.status, SessionStatus::Error);
        assert!(matches!(target.runtime, SessionRuntime::None));
        assert_eq!(target.queued_prompts.len(), 1);
        assert_eq!(
            target.queued_prompts[0].source,
            QueuedPromptSource::Orchestrator
        );
        assert_eq!(
            target.queued_prompts[0].pending_prompt.text,
            "retry this committed workflow on the next recovery pass"
        );
        assert_ne!(
            target.queued_prompts[0].pending_prompt.id, "rejected-workflow-head",
            "a retry needs a fresh transcript message id"
        );
    }

    let (accepted_runtime, accepted_rx) =
        test_acp_runtime_handle(AcpAgent::Cursor, "accepted-workflow-head-retry-runtime");
    state.install_test_acp_runtime_override(AcpAgent::Cursor, accepted_runtime);
    state.dispatch_orphaned_workflow_prompts();

    assert!(matches!(
        recv_within_guard(&accepted_rx, "boot requeues a rejected workflow head for a later recovery pass: request accepted 1"),
        Ok(AcpRuntimeCommand::Prompt(command))
            if command.prompt.contains("retry this committed workflow on the next recovery pass")
    ));
    let inner = state.inner.lock().expect("state mutex poisoned");
    let target = inner
        .sessions
        .iter()
        .find(|record| record.session.id == target_id)
        .expect("target should exist");
    assert_eq!(target.session.status, SessionStatus::Active);
    assert!(target.queued_prompts.is_empty());
}

#[test]
fn mailbox_stop_class_is_rejected_without_persisting_or_waking() {
    let (state, sender_id, target_id) = mailbox_test_state();
    let mut request = mailbox_send_request(&target_id);
    request.class = Some("stop".to_owned());
    let error = state
        .append_mailbox_message_and_notify(&sender_id, request)
        .expect_err("STOP semantics are not active in the foundation");
    assert_eq!(error.status, StatusCode::BAD_REQUEST);
    assert!(error.message.contains("STOP/urgent"));
    assert!(
        state
            .mailbox_store
            .list_for_session(&target_id)
            .expect("mailbox listing should succeed")
            .is_empty()
    );
    let inner = state.inner.lock().expect("state mutex poisoned");
    let target = inner
        .sessions
        .iter()
        .find(|record| record.session.id == target_id)
        .expect("target should exist");
    assert!(target.queued_prompts.is_empty());
}

#[tokio::test]
async fn mailbox_http_routes_append_read_and_acknowledge_without_implicit_read_ack() {
    let (state, sender_id, target_id) = mailbox_test_state();
    let app = app_router(state.clone());
    let send_response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/sessions/{sender_id}/mailboxes/send"))
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({
                        "targetSessionId": target_id,
                        "message": "HTTP durable body",
                        "idempotencyKey": "http-send-1",
                        "class": "routine"
                    }))
                    .expect("send request should serialize"),
                ))
                .expect("send request should build"),
        )
        .await
        .expect("send route should respond");
    assert_eq!(send_response.status(), StatusCode::ACCEPTED);
    let send_body = to_bytes(send_response.into_body(), usize::MAX)
        .await
        .expect("send response body should read");
    let receipt: MailboxAppendReceipt =
        serde_json::from_slice(&send_body).expect("receipt should deserialize");

    let read_response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!(
                    "/api/sessions/{target_id}/mailboxes/{}/read",
                    receipt.mailbox_id
                ))
                .header("content-type", "application/json")
                .body(Body::from(
                    r#"{"afterSequence":0,"limit":20,"issueReceipt":true}"#,
                ))
                .expect("read request should build"),
        )
        .await
        .expect("read route should respond");
    assert_eq!(read_response.status(), StatusCode::OK);
    let read_body = to_bytes(read_response.into_body(), usize::MAX)
        .await
        .expect("read response body should read");
    let read_json: Value =
        serde_json::from_slice(&read_body).expect("message JSON should deserialize");
    assert_eq!(
        read_json["messages"][0]["notificationState"], "queuedBehindActiveTurn",
        "read responses expose the current mutable notification lifecycle"
    );
    assert!(
        read_json["messages"][0]
            .get("notificationDisposition")
            .is_none(),
        "read responses must not reuse the immutable receipt field name"
    );
    let range: MailboxReadResponse =
        serde_json::from_slice(&read_body).expect("messages should deserialize");
    let messages = range.messages;
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0].body, "HTTP durable body");

    let outsider_id = test_session_id(&state, Agent::Codex);
    for request in [
        Request::builder()
            .method("POST")
            .uri(format!(
                "/api/sessions/{outsider_id}/mailboxes/{}/read",
                receipt.mailbox_id
            ))
            .header("content-type", "application/json")
            .body(Body::from(r#"{"afterSequence":0,"limit":20}"#))
            .expect("outsider read request should build"),
        Request::builder()
            .method("POST")
            .uri(format!(
                "/api/sessions/{outsider_id}/mailboxes/{}/acknowledge",
                receipt.mailbox_id
            ))
            .header("content-type", "application/json")
            .body(Body::from(
                r#"{"expectedProcessedThrough":0,"processedThrough":1}"#,
            ))
            .expect("outsider ack request should build"),
    ] {
        let response = app
            .clone()
            .oneshot(request)
            .await
            .expect("non-participant route should respond");
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    let missing_session_list = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/sessions/session-missing/mailboxes")
                .body(Body::empty())
                .expect("missing-session list request should build"),
        )
        .await
        .expect("missing-session list route should respond");
    assert_eq!(missing_session_list.status(), StatusCode::NOT_FOUND);

    let list_response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/api/sessions/{target_id}/mailboxes"))
                .body(Body::empty())
                .expect("list request should build"),
        )
        .await
        .expect("list route should respond");
    let list_body = to_bytes(list_response.into_body(), usize::MAX)
        .await
        .expect("list response body should read");
    let before_ack: Vec<MailboxSummary> =
        serde_json::from_slice(&list_body).expect("mailboxes should deserialize");
    assert_eq!(
        before_ack[0].unread_count, 1,
        "reading bodies must not acknowledge them"
    );

    let ack_response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!(
                    "/api/sessions/{target_id}/mailboxes/{}/acknowledge",
                    receipt.mailbox_id
                ))
                .header("content-type", "application/json")
                .body(Body::from(
                    r#"{"expectedProcessedThrough":0,"processedThrough":1}"#,
                ))
                .expect("ack request should build"),
        )
        .await
        .expect("ack route should respond");
    assert_eq!(ack_response.status(), StatusCode::OK);
    let ack_body = to_bytes(ack_response.into_body(), usize::MAX)
        .await
        .expect("ack response body should read");
    let after_ack: MailboxSummary =
        serde_json::from_slice(&ack_body).expect("ack summary should deserialize");
    assert_eq!(after_ack.unread_count, 0);
    {
        let inner = state.inner.lock().expect("state mutex poisoned");
        let target = inner
            .sessions
            .iter()
            .find(|record| record.session.id == target_id)
            .expect("target should exist");
        assert_eq!(
            target.queued_prompts.len(),
            1,
            "the HTTP acknowledgement must keep the accepted wake"
        );
        assert!(
            target.queued_prompts[0]
                .pending_prompt
                .text
                .contains("already acknowledged"),
            "the kept wake must stop claiming unread mail"
        );
    }

    for (body, expected_status) in [
        (
            json!({
                "targetSessionId": target_id,
                "message": "invalid empty key",
                "idempotencyKey": "",
                "class": "routine"
            }),
            StatusCode::BAD_REQUEST,
        ),
        (
            json!({
                "targetSessionId": target_id,
                "message": "invalid oversized key",
                "idempotencyKey": "x".repeat(257),
                "class": "routine"
            }),
            StatusCode::BAD_REQUEST,
        ),
    ] {
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/api/sessions/{sender_id}/mailboxes/send"))
                    .header("content-type", "application/json")
                    .body(Body::from(
                        serde_json::to_vec(&body).expect("invalid request should serialize"),
                    ))
                    .expect("invalid send request should build"),
            )
            .await
            .expect("invalid send route should respond");
        assert_eq!(response.status(), expected_status);
    }

    let second_send_response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/sessions/{sender_id}/mailboxes/send"))
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({
                        "targetSessionId": target_id,
                        "message": "second message",
                        "idempotencyKey": "mailbox-http-second",
                        "class": "routine"
                    }))
                    .expect("second send should serialize"),
                ))
                .expect("second send request should build"),
        )
        .await
        .expect("second send route should respond");
    assert_eq!(second_send_response.status(), StatusCode::ACCEPTED);

    for (body, expected_status) in [
        (
            r#"{"expectedProcessedThrough":0,"processedThrough":1}"#,
            StatusCode::OK,
        ),
        (
            r#"{"expectedProcessedThrough":0,"processedThrough":2}"#,
            StatusCode::CONFLICT,
        ),
        (
            r#"{"expectedProcessedThrough":1,"processedThrough":0}"#,
            StatusCode::BAD_REQUEST,
        ),
        (
            r#"{"expectedProcessedThrough":1,"processedThrough":3}"#,
            StatusCode::BAD_REQUEST,
        ),
    ] {
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!(
                        "/api/sessions/{target_id}/mailboxes/{}/acknowledge",
                        receipt.mailbox_id
                    ))
                    .header("content-type", "application/json")
                    .body(Body::from(body))
                    .expect("invalid ack request should build"),
            )
            .await
            .expect("invalid ack route should respond");
        assert_eq!(response.status(), expected_status);
    }
}

#[tokio::test]
async fn mailbox_http_send_surfaces_writer_admission_exhaustion_as_retryable_503() {
    let (mut state, sender_id, target_id) = mailbox_test_state();
    let coordination_path = resolve_coordination_persistence_path(state.persistence_path.as_ref());
    // Replacing the field drops the fixture's own store now. Struct update
    // syntax would keep it, and its open database, alive past the state that
    // owns the guarded root.
    state.mailbox_store = Arc::new(
        MailboxStore::open_with_write_admission_timeout(&coordination_path, Duration::ZERO)
            .expect("zero-deadline mailbox store should open"),
    );
    let writer_lock = sqlite_state_write_lock(&coordination_path);
    let (locked_tx, locked_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let holder = std::thread::spawn(move || {
        let _guard = lock_sqlite_state_writer(&writer_lock);
        locked_tx
            .send(())
            .expect("writer-lock observer should remain connected");
        release_rx
            .recv()
            .expect("writer-lock holder should be released");
    });
    locked_rx
        .recv()
        .expect("test should hold the shared writer boundary");

    let response = app_router(state)
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/sessions/{sender_id}/mailboxes/send"))
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::to_vec(&json!({
                        "targetSessionId": target_id,
                        "message": "HTTP admission test",
                        "idempotencyKey": "http-busy-1",
                        "class": "routine"
                    }))
                    .expect("send request should serialize"),
                ))
                .expect("send request should build"),
        )
        .await
        .expect("send route should respond");
    release_tx
        .send(())
        .expect("writer-lock holder should release");
    holder.join().expect("writer-lock holder should join");

    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    let body = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("503 response body should read");
    let body: Value = serde_json::from_slice(&body).expect("503 body should decode");
    assert!(
        body["error"]
            .as_str()
            .is_some_and(|message| message.contains("retry the same request")),
        "writer admission response should preserve retry guidance: {body}"
    );
}
