//! Focused tests for incremental resident transcript byte accounting and
//! durable-prefix-only eviction across count/byte boundaries, oversized body
//! paging, unpersisted output residency, restart loading, and active/watched
//! or pinned sessions.

use super::delegation_support::{
    finish_delegation_child_with_assistant_text, mark_delegation_as_unstructured_explorer,
    test_app_state_with_drained_delegation_codex_runtime,
};
use super::*;

fn text_message(id: &str, text: impl Into<String>) -> Message {
    Message::Text {
        attachments: Vec::new(),
        id: id.to_owned(),
        timestamp: "2026-12-16T06:00:00Z".to_owned(),
        author: Author::Assistant,
        text: text.into(),
        expanded_text: None,
        source: None,
    }
}

fn command_message(id: &str, output: impl Into<String>, status: CommandStatus) -> Message {
    Message::Command {
        id: id.to_owned(),
        timestamp: "2026-12-16T06:00:00Z".to_owned(),
        author: Author::Assistant,
        command: "cargo test".to_owned(),
        command_language: Some("bash".to_owned()),
        output: output.into(),
        output_language: Some("text".to_owned()),
        status,
    }
}

fn approval_message(id: &str, decision: ApprovalDecision) -> Message {
    Message::Approval {
        id: id.to_owned(),
        timestamp: "2026-12-16T06:00:00Z".to_owned(),
        author: Author::Assistant,
        title: "Run command".to_owned(),
        command: "cargo test".to_owned(),
        command_language: Some("bash".to_owned()),
        detail: "needs approval".to_owned(),
        decision,
        supported_decisions: None,
    }
}

fn resident_bytes_sum(messages: &MessageSequence) -> usize {
    messages.iter().map(Message::resident_bytes).sum()
}

fn seed_idle_session(state: &AppState, messages: Vec<Message>) -> String {
    let mut inner = state.inner.lock().unwrap();
    let id = inner
        .create_session(Agent::Codex, None, "/tmp".to_owned(), None, None)
        .session
        .id;
    let index = inner.find_session_index(&id).unwrap();
    let record = inner.session_mut_by_index(index).unwrap();
    replace_session_messages_on_record(record, messages, None);
    record.session.status = SessionStatus::Idle;
    id
}

#[test]
fn byte_budget_evicts_only_complete_prefix_and_preserves_positions_and_ordering() {
    let mut inner = StateInner::new();
    let id = inner
        .create_session(Agent::Codex, None, "/tmp".to_owned(), None, None)
        .session
        .id;
    let index = inner.find_session_index(&id).unwrap();

    let m0 = text_message("m0", "small-0");
    let m1 = command_message("m1", "x".repeat(4096), CommandStatus::Success);
    let m2 = text_message("m2", "small-2");
    let m3 = text_message("m3", "small-3");
    let total_all =
        m0.resident_bytes() + m1.resident_bytes() + m2.resident_bytes() + m3.resident_bytes();
    let tail_two = m2.resident_bytes() + m3.resident_bytes();

    {
        let record = &mut inner.sessions[index];
        for message in [m0, m1, m2, m3] {
            push_message_on_record(record, message);
        }
        // Exact inclusive boundary: total_all fits with zero eviction.
        assert!(
            detach_retained_session_messages_with_budget(record, 64, total_all).is_none(),
            "exact byte budget must retain all messages"
        );
        assert_eq!(record.message_start_index, 0);
        assert_eq!(record.session.messages.len(), 4);
        assert!(record.session.messages_loaded);

        // One byte below total_all evicts only m0 (shortest prefix that fits).
        let detached = detach_retained_session_messages_with_budget(record, 64, total_all - 1);
        assert!(detached.is_some());
        assert_eq!(record.message_start_index, 1);
        assert_eq!(
            record
                .session
                .messages
                .iter()
                .map(Message::id)
                .collect::<Vec<_>>(),
            vec!["m1", "m2", "m3"]
        );
        assert_eq!(record.session.message_count, 4);
        assert!(!record.session.messages_loaded);
        assert_eq!(
            record.message_positions,
            build_message_positions(&record.session.messages)
        );
        assert_eq!(
            record.resident_message_bytes.total_bytes(),
            resident_bytes_sum(&record.session.messages)
        );

        // Budget fitting only the trailing two messages evicts complete prefix [m1],
        // never leaving holes around the oversized middle body.
        let detached = detach_retained_session_messages_with_budget(record, 64, tail_two);
        assert!(detached.is_some());
        assert_eq!(record.message_start_index, 2);
        assert_eq!(
            record
                .session
                .messages
                .iter()
                .map(Message::id)
                .collect::<Vec<_>>(),
            vec!["m2", "m3"]
        );
        assert_eq!(record.session.message_count, 4);
        assert!(!record.session.messages_loaded);
        assert_eq!(global_message_index(record, 0), 2);
        assert_eq!(global_message_index(record, 1), 3);
        assert_eq!(
            record.message_positions,
            build_message_positions(&record.session.messages)
        );
        assert_eq!(record.resident_message_bytes.total_bytes(), tail_two);

        // Count limit and byte limit compose cleanly into a single prefix cut.
        let detached = detach_retained_session_messages_with_budget(record, 1, tail_two);
        assert!(detached.is_some());
        assert_eq!(record.message_start_index, 3);
        assert_eq!(
            record
                .session
                .messages
                .iter()
                .map(Message::id)
                .collect::<Vec<_>>(),
            vec!["m3"]
        );
        assert_eq!(record.session.message_count, 4);

        // Subsequent append preserves global position 4 and ordering.
        let local_index = push_message_on_record(record, text_message("m4", "small-4"));
        assert_eq!(local_index, 1);
        assert_eq!(global_message_index(record, local_index), 4);
        assert_eq!(record.session.message_count, 5);
        assert_eq!(
            record
                .session
                .messages
                .iter()
                .map(Message::id)
                .collect::<Vec<_>>(),
            vec!["m3", "m4"]
        );
        assert_eq!(
            record.resident_message_bytes.total_bytes(),
            resident_bytes_sum(&record.session.messages)
        );
    }
}

#[test]
fn incremental_byte_accounting_measures_only_inserted_or_dirty_messages() {
    let mut inner = StateInner::new();
    let id = inner
        .create_session(Agent::Codex, None, "/tmp".to_owned(), None, None)
        .session
        .id;
    let index = inner.find_session_index(&id).unwrap();
    let record = &mut inner.sessions[index];

    let (_, insert_measurements) = Message::observe_resident_byte_measurements(|| {
        for step in 0..10 {
            push_message_on_record(
                record,
                text_message(&format!("m{step}"), format!("payload-{step}")),
            );
        }
    });
    assert_eq!(
        insert_measurements, 10,
        "each push must measure only the newly inserted message"
    );

    // Coalesced in-place streaming edits to one message must re-measure only
    // that dirty index when trimming checks the budget.
    for chunk in 0..5 {
        if let Some(Message::Text { text, .. }) = record.session.messages.get_mut(9) {
            text.push_str(&format!("-chunk-{chunk}"));
        }
    }
    let (_, dirty_sync_measurements) = Message::observe_resident_byte_measurements(|| {
        assert!(
            detach_retained_session_messages_with_budget(
                record,
                SESSION_IN_MEMORY_MESSAGE_LIMIT,
                SESSION_IN_MEMORY_MESSAGE_MAX_BYTES,
            )
            .is_none()
        );
    });
    assert_eq!(
        dirty_sync_measurements, 1,
        "streaming edits to one message must re-measure only that dirty index"
    );

    // Prefix trim + unchanged recheck must perform zero message re-measurements.
    let (_, trim_measurements) = Message::observe_resident_byte_measurements(|| {
        let detached = detach_retained_session_messages_with_budget(
            record,
            4,
            SESSION_IN_MEMORY_MESSAGE_MAX_BYTES,
        );
        assert!(detached.is_some());
        assert!(
            detach_retained_session_messages_with_budget(
                record,
                4,
                SESSION_IN_MEMORY_MESSAGE_MAX_BYTES,
            )
            .is_none()
        );
    });
    assert_eq!(
        trim_measurements, 0,
        "prefix eviction and clean recheck must reuse cached entry bytes"
    );

    let expected = resident_bytes_sum(&record.session.messages);
    assert_eq!(record.resident_message_bytes.total_bytes(), expected);

    // Copy-on-write session row clone under an immutable SSE snapshot must
    // preserve incremental byte accounting (both for a clean append and for a
    // pending pre-clone in-place edit followed by an append) without rebuilding
    // unchanged messages.
    let _sse_snapshot_1 = inner.sessions.clone();
    let (_, cow_append_measurements) = Message::observe_resident_byte_measurements(|| {
        let record = &mut inner.sessions[index];
        push_message_on_record(record, text_message("m-cow-1", "cow-append-1"));
    });
    assert_eq!(
        cow_append_measurements, 1,
        "append after COW session-row clone must measure only the newly inserted message"
    );

    // Mutate an existing message in place (leaving pending dirtiness), take
    // another immutable SSE snapshot, then append: must measure only the 1
    // pre-clone dirty message plus the 1 newly inserted message.
    if let Some(Message::Text { text, .. }) = inner.sessions[index].session.messages.get_mut(0) {
        text.push_str("-pre-clone-dirty");
    }
    let _sse_snapshot_2 = inner.sessions.clone();
    let (_, cow_dirty_append_measurements) = Message::observe_resident_byte_measurements(|| {
        let record = &mut inner.sessions[index];
        push_message_on_record(record, text_message("m-cow-2", "cow-append-2"));
    });
    assert_eq!(
        cow_dirty_append_measurements, 2,
        "COW session-row clone with pending dirtiness must measure only the dirty index and the new message"
    );

    // Two successive SSE snapshots and copy-on-write row detaches BEFORE byte
    // accounting next synchronizes:
    // 1. Take snapshot A, detach via direct `&mut inner.sessions[index]` and
    //    edit message 0 in place (no sync yet).
    // 2. Take snapshot B of that edited row, detach again via direct
    //    `&mut inner.sessions[index]` and edit message 1 in place (no sync yet).
    // 3. Take snapshot C and append via `&mut inner.sessions[index]`: must
    //    measure only the 2 dirty messages plus the 1 newly appended message,
    //    never rebuilding unchanged messages.
    let _sse_snapshot_3a = inner.sessions.clone();
    if let Some(Message::Text { text, .. }) = inner.sessions[index].session.messages.get_mut(0) {
        text.push_str("-detach-1");
    }
    let _sse_snapshot_3b = inner.sessions.clone();
    if let Some(Message::Text { text, .. }) = inner.sessions[index].session.messages.get_mut(1) {
        text.push_str("-detach-2");
    }
    let _sse_snapshot_3c = inner.sessions.clone();
    let (_, multi_detach_measurements) = Message::observe_resident_byte_measurements(|| {
        let record = &mut inner.sessions[index];
        push_message_on_record(record, text_message("m-cow-3", "cow-append-3"));
    });
    assert_eq!(
        multi_detach_measurements, 3,
        "two successive COW row detaches with in-place edits must measure only the two dirty indices and the newly inserted message"
    );

    // Repeated `session_mut_by_index` detaches under SSE snapshots rebind the
    // accountant identity on each detach in O(1), keeping incremental
    // accounting intact even across more detaches than the dirty-log cap.
    let mut sse_snapshots = Vec::new();
    for step in 0..(64 + 4) {
        sse_snapshots.push(inner.sessions.clone());
        let record = inner.session_mut_by_index(index).unwrap();
        if step == 0
            && let Some(Message::Text { text, .. }) = record.session.messages.get_mut(2)
        {
            text.push_str("-rebound-dirty");
        }
    }
    let (_, rebound_append_measurements) = Message::observe_resident_byte_measurements(|| {
        let record = inner.session_mut_by_index(index).unwrap();
        push_message_on_record(record, text_message("m-cow-rebound", "cow-append-rebound"));
    });
    assert_eq!(
        rebound_append_measurements, 2,
        "rebound session_mut_by_index detaches must preserve incremental accounting beyond the lineage cap"
    );
    drop(sse_snapshots);

    let record = &inner.sessions[index];
    assert_eq!(
        record.resident_message_bytes.total_bytes(),
        resident_bytes_sum(&record.session.messages)
    );
}

#[test]
fn oversized_durable_message_evicts_to_budget_and_pages_intact_from_sqlite() {
    let state = test_app_state();
    let oversized_output = "O".repeat(SESSION_IN_MEMORY_MESSAGE_MAX_BYTES + 1);
    let id = seed_idle_session(
        &state,
        vec![
            text_message("m0", "before oversized"),
            command_message("m1", oversized_output.clone(), CommandStatus::Success),
        ],
    );

    // Stale watermark before persistence must keep unpersisted oversized output resident.
    {
        let mut inner = state.inner.lock().unwrap();
        let stale_watermark = inner.last_mutation_stamp.saturating_sub(1);
        inner.trim_persisted_session_tails(stale_watermark, std::slice::from_ref(&id));
        let record = &inner.sessions[inner.find_session_index(&id).unwrap()];
        assert_eq!(record.session.messages.len(), 2);
        assert_eq!(record.message_start_index, 0);
        assert!(record.session.messages_loaded);

        inner.finish_body_sequence_commits();
        persist_state(state.persistence_path.as_ref(), &inner).unwrap();
        let watermark = inner.last_mutation_stamp;
        inner.trim_persisted_session_tails(watermark, std::slice::from_ref(&id));

        let record = &inner.sessions[inner.find_session_index(&id).unwrap()];
        assert!(
            record.session.messages.is_empty(),
            "complete durable prefix including oversized tail must evict within budget"
        );
        assert_eq!(record.resident_message_bytes.total_bytes(), 0);
        assert_eq!(record.message_start_index, 2);
        assert_eq!(record.session.message_count, 2);
        assert!(!record.session.messages_loaded);
        assert!(record.message_positions.is_empty());
    }

    // Transcript paging reads the oversized body intact at its original global position.
    let single_page = state
        .get_session_history(&id, None, None, None, Some(1), false, 1)
        .unwrap();
    assert_eq!(single_page.message_start_index, 1);
    assert_eq!(single_page.messages.len(), 1);
    assert!(matches!(
        &single_page.messages[0],
        Message::Command { id, output, .. } if id == "m1" && output == &oversized_output
    ));

    // Tail read serves both durable messages from SQLite without mutating RAM residency.
    let tail = state.get_session_tail(&id, 20).unwrap();
    assert_eq!(tail.session.messages.len(), 2);
    assert!(tail.session.messages_loaded);
    assert_eq!(tail.session.messages[0].id(), "m0");
    assert_eq!(tail.session.messages[1].id(), "m1");
    {
        let inner = state.inner.lock().unwrap();
        let record = &inner.sessions[inner.find_session_index(&id).unwrap()];
        assert!(record.session.messages.is_empty());
    }

    // Appending a new small message keeps global position 2 and full paging order [m0, m1, m2].
    {
        let mut inner = state.inner.lock().unwrap();
        let index = inner.find_session_index(&id).unwrap();
        let record = inner.session_mut_by_index(index).unwrap();
        let local = push_message_on_record(record, text_message("m2", "after oversized"));
        assert_eq!(local, 0);
        assert_eq!(global_message_index(record, local), 2);
        assert_eq!(record.session.message_count, 3);
        assert!(!record.session.messages_loaded);
        inner.finish_body_sequence_commits();
        persist_state(state.persistence_path.as_ref(), &inner).unwrap();
        let watermark = inner.last_mutation_stamp;
        inner.trim_persisted_session_tails(watermark, std::slice::from_ref(&id));
        let record = &inner.sessions[index];
        assert_eq!(record.session.messages.len(), 1);
        assert_eq!(record.session.messages[0].id(), "m2");
        assert_eq!(record.message_start_index, 2);
    }

    let full_page = state
        .get_session_history(&id, None, None, None, Some(0), false, 10)
        .unwrap();
    assert_eq!(full_page.message_start_index, 0);
    assert_eq!(
        full_page
            .messages
            .iter()
            .map(Message::id)
            .collect::<Vec<_>>(),
        vec!["m0", "m1", "m2"]
    );
    let before_page = state
        .get_session_history(&id, Some("m2"), None, None, None, false, 10)
        .unwrap();
    assert_eq!(before_page.message_start_index, 0);
    assert_eq!(
        before_page
            .messages
            .iter()
            .map(Message::id)
            .collect::<Vec<_>>(),
        vec!["m0", "m1"]
    );
}

#[test]
fn unpersisted_dirty_output_remains_resident_until_matching_watermark_commits() {
    let state = test_app_state();
    let id = seed_idle_session(
        &state,
        vec![
            text_message("m0", "initial-0"),
            command_message("m1", "small", CommandStatus::Success),
        ],
    );

    let persisted_v1 = {
        let mut inner = state.inner.lock().unwrap();
        inner.finish_body_sequence_commits();
        persist_state(state.persistence_path.as_ref(), &inner).unwrap();
        inner.last_mutation_stamp
    };

    // Mutate m1 in-place into an oversized body without persisting yet.
    let updated_output = "D".repeat(SESSION_IN_MEMORY_MESSAGE_MAX_BYTES + 128);
    {
        let mut inner = state.inner.lock().unwrap();
        let index = inner.find_session_index(&id).unwrap();
        let record = inner.session_mut_by_index(index).unwrap();
        if let Some(Message::Command { output, .. }) = record.session.messages.get_mut(1) {
            *output = updated_output.clone();
        }
        record.mark_body_changed("m1");

        // Stale watermark must not evict the unpersisted oversized body.
        inner.trim_persisted_session_tails(persisted_v1, std::slice::from_ref(&id));
        let record = &inner.sessions[index];
        assert_eq!(record.session.messages.len(), 2);
        assert_eq!(record.message_start_index, 0);

        // Once the updated body commits, durable prefix eviction bounds RAM and
        // paging returns the final persisted content.
        inner.finish_body_sequence_commits();
        persist_state(state.persistence_path.as_ref(), &inner).unwrap();
        let persisted_v2 = inner.last_mutation_stamp;
        inner.trim_persisted_session_tails(persisted_v2, std::slice::from_ref(&id));
        let record = &inner.sessions[index];
        assert!(record.session.messages.is_empty());
        assert_eq!(record.message_start_index, 2);
    }

    let page = state
        .get_session_history(&id, None, None, None, Some(1), false, 1)
        .unwrap();
    assert!(matches!(
        &page.messages[0],
        Message::Command { id, output, .. } if id == "m1" && output == &updated_output
    ));
}

#[test]
fn restart_bounds_idle_tail_preserves_paging_and_keeps_interrupted_recovery_tail() {
    let state = test_app_state();
    let oversized = "R".repeat(SESSION_IN_MEMORY_MESSAGE_MAX_BYTES + 64);

    let (idle_id, interrupted_id) = {
        let mut inner = state.inner.lock().unwrap();
        let idle_id = inner
            .create_session(Agent::Codex, None, "/tmp".to_owned(), None, None)
            .session
            .id;
        let idle_idx = inner.find_session_index(&idle_id).unwrap();
        let idle = inner.session_mut_by_index(idle_idx).unwrap();
        replace_session_messages_on_record(
            idle,
            vec![
                text_message("idle-0", "prefix"),
                command_message("idle-1", oversized.clone(), CommandStatus::Success),
                text_message("idle-2", "retained-tail"),
            ],
            None,
        );
        idle.session.status = SessionStatus::Idle;

        let interrupted_id = inner
            .create_session(Agent::Codex, None, "/tmp".to_owned(), None, None)
            .session
            .id;
        let active_idx = inner.find_session_index(&interrupted_id).unwrap();
        let active = inner.session_mut_by_index(active_idx).unwrap();
        replace_session_messages_on_record(
            active,
            vec![
                command_message("act-0", "running-before-oversized", CommandStatus::Running),
                approval_message("act-1", ApprovalDecision::Pending),
                command_message("act-2", oversized.clone(), CommandStatus::Running),
            ],
            None,
        );
        active.session.status = SessionStatus::Active;

        inner.finish_body_sequence_commits();
        persist_state(state.persistence_path.as_ref(), &inner).unwrap();
        (idle_id, interrupted_id)
    };

    let (reopened, _connection) = load_state_from_sqlite_with_timings(
        state.persistence_path.as_ref(),
        true,
        &mut BootStateLoadTimings::new(false),
    )
    .unwrap();
    let mut reopened = reopened.unwrap();
    reopened.recover_interrupted_sessions();

    // Idle root session reloads bounded by byte budget without becoming cold.
    let idle = &reopened.sessions[reopened.find_session_index(&idle_id).unwrap()];
    assert_eq!(idle.message_start_index, 2);
    assert_eq!(idle.session.message_count, 3);
    assert!(!idle.session.messages_loaded);
    assert_eq!(
        idle.session
            .messages
            .iter()
            .map(Message::id)
            .collect::<Vec<_>>(),
        vec!["idle-2"]
    );
    assert!(idle.resident_message_bytes.total_bytes() <= SESSION_IN_MEMORY_MESSAGE_MAX_BYTES);

    // Interrupted Active session kept its full 64-message boot tail so recovery
    // expired pending approval and failed running commands before trimming.
    let recovered = &reopened.sessions[reopened.find_session_index(&interrupted_id).unwrap()];
    assert_eq!(recovered.session.status, SessionStatus::Error);
    assert_eq!(recovered.message_start_index, 0);
    assert_eq!(recovered.session.messages.len(), 4);
    assert!(matches!(
        &recovered.session.messages[0],
        Message::Command {
            status: CommandStatus::Error,
            ..
        }
    ));
    assert!(matches!(
        &recovered.session.messages[1],
        Message::Approval {
            decision: ApprovalDecision::Interrupted,
            ..
        }
    ));
    assert!(matches!(
        &recovered.session.messages[2],
        Message::Command {
            status: CommandStatus::Error,
            ..
        }
    ));

    // Once deferred delegation inventory finishes loading and the recovered
    // Error session is persisted, durable prefix trimming bounds its resident
    // bytes while keeping the recovery notice resident.
    reopened.delegation_inventory = DelegationInventoryState::Ready;
    reopened.finish_body_sequence_commits();
    persist_state(state.persistence_path.as_ref(), &reopened).unwrap();
    let recovered_watermark = reopened.last_mutation_stamp;
    reopened
        .trim_persisted_session_tails(recovered_watermark, std::slice::from_ref(&interrupted_id));
    let recovered = &reopened.sessions[reopened.find_session_index(&interrupted_id).unwrap()];
    assert_eq!(recovered.message_start_index, 3);
    assert_eq!(recovered.session.messages.len(), 1);
    assert!(recovered.resident_message_bytes.total_bytes() <= SESSION_IN_MEMORY_MESSAGE_MAX_BYTES);

    // Mount reopened state into an AppState to verify paging and open-link check.
    let reopened_state = test_app_state();
    {
        let mut guard = reopened_state.inner.lock().unwrap();
        *guard = reopened;
    }
    let mut reopened_state = reopened_state;
    reopened_state.persistence_path = state.persistence_path.clone();

    // Unrelated byte-trimmed root session is not re-hydrated by delegation boot.
    assert!(
        reopened_state
            .read_windows_for_open_links(&[])
            .unwrap()
            .is_empty()
    );

    let paged = reopened_state
        .get_session_history(&idle_id, None, None, None, Some(0), false, 10)
        .unwrap();
    assert_eq!(
        paged.messages.iter().map(Message::id).collect::<Vec<_>>(),
        vec!["idle-0", "idle-1", "idle-2"]
    );
    assert!(matches!(
        &paged.messages[1],
        Message::Command { output, .. } if output == &oversized
    ));
}

#[test]
fn active_watched_and_pinned_sessions_preserve_live_behavior() {
    let state = test_app_state();
    let oversized = "A".repeat(SESSION_IN_MEMORY_MESSAGE_MAX_BYTES + 32);

    // 1. Active / Approval / Stopping sessions keep their full resident window
    //    even after persistence commits an oversized durable output.
    for status in [
        SessionStatus::Active,
        SessionStatus::Approval,
        SessionStatus::Stopping,
    ] {
        let mut inner = state.inner.lock().unwrap();
        let id = inner
            .create_session(Agent::Codex, None, "/tmp".to_owned(), None, None)
            .session
            .id;
        let idx = inner.find_session_index(&id).unwrap();
        let record = inner.session_mut_by_index(idx).unwrap();
        replace_session_messages_on_record(
            record,
            vec![
                text_message("live-0", "prompt"),
                command_message("live-1", oversized.clone(), CommandStatus::Running),
            ],
            None,
        );
        record.session.status = status;
        inner.finish_body_sequence_commits();
        persist_state(state.persistence_path.as_ref(), &inner).unwrap();
        let watermark = inner.last_mutation_stamp;
        inner.trim_persisted_session_tails(watermark, std::slice::from_ref(&id));
        let record = &inner.sessions[idx];
        assert_eq!(
            record.session.messages.len(),
            2,
            "status {status:?} must remain resident during active lifecycle"
        );
        assert_eq!(record.message_start_index, 0);
        assert!(record.session.messages_loaded);
    }

    // 2. Watched session (SSE subscriber) and ColdWindowPin preservation.
    let watched_id = seed_idle_session(
        &state,
        vec![
            text_message("w0", "first"),
            command_message("w1", oversized.clone(), CommandStatus::Success),
            text_message("w2", "latest"),
        ],
    );
    let watermark = {
        let mut inner = state.inner.lock().unwrap();
        inner.finish_body_sequence_commits();
        persist_state(state.persistence_path.as_ref(), &inner).unwrap();
        let watermark = inner.last_mutation_stamp;
        inner.trim_persisted_session_tails(watermark, std::slice::from_ref(&watched_id));
        let record = &inner.sessions[inner.find_session_index(&watched_id).unwrap()];
        assert_eq!(record.message_start_index, 2);
        assert_eq!(record.session.messages.len(), 1);
        assert_eq!(record.session.messages[0].id(), "w2");
        watermark
    };

    // Pinning via hydrate_cold_session_window loads the full window and prevents
    // byte-trimming while pinned; dropping the pin re-bounds the non-cold root.
    let pin = state.hydrate_cold_session_window(&watched_id).unwrap();
    {
        let mut inner = state.inner.lock().unwrap();
        let idx = inner.find_session_index(&watched_id).unwrap();
        assert_eq!(inner.sessions[idx].session.messages.len(), 3);
        inner.trim_persisted_session_tails(watermark, std::slice::from_ref(&watched_id));
        assert_eq!(
            inner.sessions[idx].session.messages.len(),
            3,
            "pinned window must not be byte-trimmed while ColdWindowPin is held"
        );
    }
    drop(pin);
    {
        let mut inner = state.inner.lock().unwrap();
        drop(inner.trim_cold_transcript_candidates(watermark));
        let idx = inner.find_session_index(&watched_id).unwrap();
        let record = &inner.sessions[idx];
        assert_eq!(record.message_start_index, 2);
        assert_eq!(record.session.messages.len(), 1);
        assert_eq!(record.session.messages[0].id(), "w2");
        assert!(record.resident_message_bytes.total_bytes() <= SESSION_IN_MEMORY_MESSAGE_MAX_BYTES);
    }

    // Live SSE subscriber sees exact global message_index and message_count on
    // subsequent appends after byte-budget prefix eviction.
    let mut stream = state.subscribe_stream_events();
    {
        let mut inner = state.inner.lock().unwrap();
        let idx = inner.find_session_index(&watched_id).unwrap();
        let local_index = {
            let record = inner.session_mut_by_index(idx).unwrap();
            push_message_on_record(record, text_message("w3", "streamed-after-trim"))
        };
        let creates = message_created_delta_parts_for_indices(
            inner.session_mut_by_index(idx).unwrap(),
            vec![local_index],
        );
        let revision = inner.revision;
        state.publish_message_created_delta_parts(&inner, revision, creates);
    }
    let event = stream.try_recv().expect("watched SSE delta should arrive");
    let raw = match event {
        SseStreamEvent::Delta(payload) => payload,
        other => panic!("expected delta broadcast, got {other:?}"),
    };
    let delta: DeltaEvent = serde_json::from_str(&raw).unwrap();
    assert!(matches!(
        delta,
        DeltaEvent::MessageCreated {
            ref session_id,
            ref message_id,
            message_index: 3,
            message_count: 4,
            ..
        } if session_id == &watched_id && message_id == "w3"
    ));

    // Watched client tail and history reads remain coherent across evicted + live suffix.
    let tail = state.get_session_tail(&watched_id, 20).unwrap();
    assert_eq!(
        tail.session
            .messages
            .iter()
            .map(Message::id)
            .collect::<Vec<_>>(),
        vec!["w0", "w1", "w2", "w3"]
    );
}

#[test]
fn live_delegation_child_with_attached_runtime_is_not_byte_trimmed_before_settlement() {
    let state = test_app_state_with_drained_delegation_codex_runtime("byte-budget-child-settle");
    let parent_session_id = test_session_id(&state, Agent::Codex);
    let created = state
        .create_read_only_delegation(
            &parent_session_id,
            CreateDelegationRequest {
                prompt: "Return a large explorer report.".to_owned(),
                title: Some("Oversized explorer".to_owned()),
                cwd: None,
                agent: Some(Agent::Codex),
                model: None,
                mode: Some(DelegationMode::Reviewer),
                write_policy: Some(DelegationWritePolicy::ReadOnly),
            },
        )
        .expect("delegation should be created");
    mark_delegation_as_unstructured_explorer(&state, &created.delegation.id);
    let child_id = created.delegation.child_session_id.clone();

    let oversized_output = format!(
        "explorer-final-{}",
        "E".repeat(SESSION_IN_MEMORY_MESSAGE_MAX_BYTES + 64)
    );
    // Simulate turn_lifecycle finishing to Idle while the child's runtime is
    // still attached and a persistence commit + postcommit trim lands BEFORE
    // refresh_delegation_for_child_session settles the delegation.
    let (runtime, _rx) = test_acp_runtime_handle(AcpAgent::OpenCode, "attached-child-runtime");
    {
        let mut inner = state.inner.lock().unwrap();
        let child_idx = inner.find_session_index(&child_id).unwrap();
        let child = inner.session_mut_by_index(child_idx).unwrap();
        child.runtime = SessionRuntime::Acp(runtime);
        push_message_on_record(
            child,
            text_message("child-oversized", oversized_output.clone()),
        );
        child.session.status = SessionStatus::Idle;
        inner.finish_body_sequence_commits();
        persist_state(state.persistence_path.as_ref(), &inner).unwrap();
        let watermark = inner.last_mutation_stamp;
        inner.trim_persisted_session_tails(watermark, std::slice::from_ref(&child_id));

        let child = &inner.sessions[child_idx];
        assert!(
            child
                .session
                .messages
                .iter()
                .any(|message| message.id() == "child-oversized"),
            "unsettled delegation child must retain its final result even with an attached runtime"
        );
        assert!(inner.cold_transcripts.is_candidate(&child_id));
    }

    // Settlement now reads the resident oversized result and completes cleanly.
    state
        .refresh_delegation_for_child_session(&child_id)
        .expect("delegation refresh should succeed");
    let settled = state
        .get_delegation(&parent_session_id, &created.delegation.id)
        .expect("delegation should exist");
    assert_eq!(settled.delegation.status, DelegationStatus::Completed);
    assert!(
        settled
            .delegation
            .result
            .as_ref()
            .is_some_and(|result| result.summary.starts_with("explorer-final-")),
        "delegation must settle with the child's real output, not IdleWithoutResult"
    );

    // Once the child runtime clears and persistence commits, the finished child
    // trims cold cleanly.
    {
        let mut inner = state.inner.lock().unwrap();
        let child_idx = inner.find_session_index(&child_id).unwrap();
        inner.sessions[child_idx].runtime = SessionRuntime::None;
        let watermark = inner.last_mutation_stamp;
        inner.trim_persisted_session_tails(watermark, std::slice::from_ref(&child_id));
        assert!(inner.sessions[child_idx].session.messages.is_empty());
    }
}

#[test]
fn idle_parent_with_open_delegation_retains_card_across_trim_and_updates_on_settlement() {
    let state = test_app_state_with_drained_delegation_codex_runtime("byte-budget-parent-card");
    let parent_session_id = test_session_id(&state, Agent::Codex);
    let created = state
        .create_read_only_delegation(
            &parent_session_id,
            CreateDelegationRequest {
                prompt: "Run review while parent produces large output.".to_owned(),
                title: Some("Parent card hold".to_owned()),
                cwd: None,
                agent: Some(Agent::Codex),
                model: None,
                mode: Some(DelegationMode::Reviewer),
                write_policy: Some(DelegationWritePolicy::ReadOnly),
            },
        )
        .expect("delegation should be created");
    mark_delegation_as_unstructured_explorer(&state, &created.delegation.id);
    let child_id = created.delegation.child_session_id.clone();

    let oversized = "P".repeat(SESSION_IN_MEMORY_MESSAGE_MAX_BYTES + 64);
    {
        let mut inner = state.inner.lock().unwrap();
        let parent_idx = inner.find_session_index(&parent_session_id).unwrap();
        let parent = inner.session_mut_by_index(parent_idx).unwrap();
        push_message_on_record(
            parent,
            command_message("parent-oversized", oversized, CommandStatus::Success),
        );
        push_message_on_record(parent, text_message("parent-tail", "waiting for child"));
        parent.session.status = SessionStatus::Idle;
        inner.finish_body_sequence_commits();
        persist_state(state.persistence_path.as_ref(), &inner).unwrap();
        let watermark = inner.last_mutation_stamp;
        inner.trim_persisted_session_tails(watermark, std::slice::from_ref(&parent_session_id));

        let parent = &inner.sessions[parent_idx];
        assert!(
            parent.session.messages.iter().any(|message| matches!(
                message,
                Message::ParallelAgents { agents, .. }
                    if agents.iter().any(|agent| agent.id == created.delegation.id)
            )),
            "idle parent with an open delegation must retain its ParallelAgents card across byte trim"
        );
        assert!(inner.cold_transcripts.is_candidate(&parent_session_id));
    }

    // Complete the child and settle the delegation: the parent's live card must
    // transition from Running to Completed.
    finish_delegation_child_with_assistant_text(&state, &child_id, "child finished cleanly");
    state
        .refresh_delegation_for_child_session(&child_id)
        .expect("settlement should update the parent card");
    {
        let mut inner = state.inner.lock().unwrap();
        let parent_idx = inner.find_session_index(&parent_session_id).unwrap();
        let card_completed = inner.sessions[parent_idx]
            .session
            .messages
            .iter()
            .any(|message| {
                matches!(
                    message,
                    Message::ParallelAgents { agents, .. }
                        if agents.iter().any(|agent| {
                            agent.id == created.delegation.id
                                && agent.status == ParallelAgentStatus::Completed
                        })
                )
            });
        assert!(
            card_completed,
            "parent delegation card must update to Completed once the child settles"
        );

        // Once the delegation is terminal and persisted, the parent is no longer
        // held and byte-trims back within budget.
        inner.finish_body_sequence_commits();
        persist_state(state.persistence_path.as_ref(), &inner).unwrap();
        let watermark = inner.last_mutation_stamp;
        inner.trim_persisted_session_tails(watermark, std::slice::from_ref(&parent_session_id));
        let parent = &inner.sessions[parent_idx];
        assert!(parent.resident_message_bytes.total_bytes() <= SESSION_IN_MEMORY_MESSAGE_MAX_BYTES);
        assert!(!inner.cold_transcripts.is_candidate(&parent_session_id));
    }
}

#[test]
fn live_test_run_card_owner_stays_resident_through_runtime_trim_and_boot_until_terminal() {
    let state = test_app_state();
    let run_id = "test-byte-budget-live-card";
    let card_msg_id = "card-msg-0";
    let running_snapshot = TestRunCardSnapshot {
        run_id: run_id.to_owned(),
        worktree: "/tmp".to_owned(),
        run_dir: "/tmp/run".to_owned(),
        preset: TestRunPreset::Focused,
        detached: Some(false),
        state: TestRunState::Running,
        unknown_reason: None,
        interrupted: false,
        current_stage: Some("focused".to_owned()),
        started_at: Some("2026-12-16T06:00:00Z".to_owned()),
        ended_at: None,
        exit_code: None,
        stages: Vec::new(),
        stages_omitted: 0,
        error: None,
        error_truncated: false,
        failure: None,
        command: None,
        command_truncated: false,
    };
    let oversized = "T".repeat(SESSION_IN_MEMORY_MESSAGE_MAX_BYTES + 64);

    let owner_id = {
        let mut inner = state.inner.lock().unwrap();
        let owner_id = inner
            .create_session(Agent::Codex, None, "/tmp".to_owned(), None, None)
            .session
            .id;
        let idx = inner.find_session_index(&owner_id).unwrap();
        let record = inner.session_mut_by_index(idx).unwrap();
        replace_session_messages_on_record(
            record,
            vec![
                Message::TestRun {
                    id: card_msg_id.to_owned(),
                    timestamp: "2026-12-16T06:00:00Z".to_owned(),
                    author: Author::Assistant,
                    schema_version: 1,
                    run: running_snapshot.clone(),
                },
                command_message("owner-oversized", oversized.clone(), CommandStatus::Success),
                text_message("owner-tail", "after oversized"),
            ],
            None,
        );
        record.session.status = SessionStatus::Idle;
        inner.test_run_cards.insert(
            run_id.to_owned(),
            TestRunCardRef {
                session_id: owner_id.clone(),
                message_id: card_msg_id.to_owned(),
                terminal: false,
                failure_detail_version: None,
                started_at: Some("2026-12-16T06:00:00Z".to_owned()),
            },
        );
        inner.finish_body_sequence_commits();
        persist_state(state.persistence_path.as_ref(), &inner).unwrap();
        let watermark = inner.last_mutation_stamp;
        inner.trim_persisted_session_tails(watermark, std::slice::from_ref(&owner_id));

        // At runtime, owning a live test-run card holds the resident tail.
        let record = &inner.sessions[idx];
        assert_eq!(record.message_start_index, 0);
        assert_eq!(record.session.messages.len(), 3);
        assert!(inner.cold_transcripts.is_candidate(&owner_id));
        owner_id
    };

    // Across restart, the live test-run card owner keeps its boot tail so the
    // card can transition to Passed instead of being classified Cold.
    let (reopened, connection) = load_state_from_sqlite_with_timings(
        state.persistence_path.as_ref(),
        true,
        &mut BootStateLoadTimings::new(false),
    )
    .unwrap();
    let mut reopened = reopened.unwrap();
    let idx = reopened.find_session_index(&owner_id).unwrap();
    assert_eq!(reopened.sessions[idx].message_start_index, 0);
    assert_eq!(reopened.sessions[idx].session.messages.len(), 3);
    assert!(reopened.cold_transcripts.is_candidate(&owner_id));

    let mut passed_snapshot = running_snapshot;
    passed_snapshot.state = TestRunState::Passed;
    passed_snapshot.exit_code = Some(0);
    passed_snapshot.ended_at = Some("2026-12-16T06:01:00Z".to_owned());
    let delta = update_test_run_card_locked(&mut reopened, run_id, passed_snapshot, None);
    assert!(
        delta.is_some(),
        "live test-run card must stay resident after reboot and update to Passed"
    );
    assert!(matches!(
        &reopened.sessions[idx].session.messages[0],
        Message::TestRun { run, .. } if run.state == TestRunState::Passed
    ));

    // Persist the terminal card while keeping its index entry (terminal=true):
    // the oversized prefix stays held while delegation inventory is still
    // loading, then trims once inventory is Ready without waiting for the
    // terminal card to leave `test_run_cards`, while persisted history retains
    // the Passed card.
    assert!(reopened.test_run_cards.get(run_id).unwrap().terminal);
    reopened.finish_body_sequence_commits();
    persist_state(state.persistence_path.as_ref(), &reopened).unwrap();
    let watermark = reopened.last_mutation_stamp;
    drop(reopened.trim_cold_transcript_candidates(watermark));
    assert_eq!(reopened.sessions[idx].message_start_index, 0);
    assert!(reopened.cold_transcripts.is_candidate(&owner_id));

    reopened.delegation_inventory = DelegationInventoryState::Ready;
    drop(reopened.trim_cold_transcript_candidates(watermark));
    let record = &reopened.sessions[idx];
    assert_eq!(record.message_start_index, 2);
    assert_eq!(record.session.messages.len(), 1);
    assert_eq!(record.session.messages[0].id(), "owner-tail");
    assert!(record.resident_message_bytes.total_bytes() <= SESSION_IN_MEMORY_MESSAGE_MAX_BYTES);
    assert!(!reopened.cold_transcripts.is_candidate(&owner_id));
    assert!(
        reopened.test_run_cards.contains_key(run_id),
        "terminal card entry remains indexed after runtime trim"
    );

    // A second restart with the terminal card still indexed and >2 MiB after it
    // trims the terminal card out of memory at boot while preserving its
    // terminal flag so the first scan permits compaction immediately.
    let (reopened_terminal, _) = load_state_from_sqlite_with_timings(
        state.persistence_path.as_ref(),
        true,
        &mut BootStateLoadTimings::new(false),
    )
    .unwrap();
    let reopened_terminal = reopened_terminal.unwrap();
    let terminal_idx = reopened_terminal.find_session_index(&owner_id).unwrap();
    assert_eq!(
        reopened_terminal.sessions[terminal_idx].message_start_index,
        2
    );
    assert_eq!(
        reopened_terminal.sessions[terminal_idx]
            .session
            .messages
            .len(),
        1
    );
    assert!(
        reopened_terminal
            .test_run_cards
            .get(run_id)
            .is_some_and(|card| card.terminal),
        "boot-evicted terminal test-run card must keep terminal=true"
    );
    let passed_summary = TestRunSummary {
        registration: TestRunRegistrationView {
            restart_would_void_evidence: Some(false),
            ..TestRunRegistrationView::default()
        },
        run_id: run_id.to_owned(),
        project_id: None,
        worktree: "/tmp".to_owned(),
        run_dir: "/tmp/run".to_owned(),
        preset: TestRunPreset::Focused,
        command: None,
        command_truncated: false,
        detached: Some(false),
        state: TestRunState::Passed,
        unknown_reason: None,
        interrupted: false,
        current_stage: None,
        stages: Vec::new(),
        owner_session_id: Some(owner_id.clone()),
        notify_to: None,
        notify_session_id: None,
        started_at: Some("2026-12-16T06:00:00Z".to_owned()),
        ended_at: Some("2026-12-16T06:01:00Z".to_owned()),
        exit_code: Some(0),
        error: None,
        detail_version: None,
    };
    assert!(
        test_run_compaction_eligible(&reopened_terminal, &passed_summary),
        "compaction must accept a run whose terminal card was byte-evicted at boot"
    );

    let stored =
        load_persisted_message_range(state.persistence_path.as_ref(), &owner_id, 0, 1).unwrap();
    assert!(matches!(
        &stored[0].1,
        Message::TestRun { run, .. } if run.state == TestRunState::Passed
    ));

    // Exercise the injectable boot byte-budget boundary directly with a small
    // payload (exact N retains all; N - 1 evicts prefix).
    let small_id = {
        let id = reopened
            .create_session(Agent::Codex, None, "/tmp".to_owned(), None, None)
            .session
            .id;
        let sidx = reopened.find_session_index(&id).unwrap();
        let rec = reopened.session_mut_by_index(sidx).unwrap();
        replace_session_messages_on_record(
            rec,
            vec![text_message("sb0", "aaaa"), text_message("sb1", "bbbbbbbb")],
            None,
        );
        rec.session.status = SessionStatus::Idle;
        reopened.finish_body_sequence_commits();
        persist_state(state.persistence_path.as_ref(), &reopened).unwrap();
        id
    };
    let total_small = text_message("sb0", "aaaa").resident_bytes()
        + text_message("sb1", "bbbbbbbb").resident_bytes();
    let base_persisted = PersistedSessionRecord::from_record(
        &reopened.sessions[reopened.find_session_index(&small_id).unwrap()],
    );
    let mut exact = base_persisted.clone();
    load_persisted_session_tail_with_byte_budget(
        &connection,
        state.persistence_path.as_ref(),
        &mut exact,
        total_small,
        false,
    )
    .unwrap();
    assert_eq!(exact.message_start_index, 0);
    assert_eq!(exact.session.messages.len(), 2);

    let mut minus_one = base_persisted;
    load_persisted_session_tail_with_byte_budget(
        &connection,
        state.persistence_path.as_ref(),
        &mut minus_one,
        total_small - 1,
        false,
    )
    .unwrap();
    assert_eq!(minus_one.message_start_index, 1);
    assert_eq!(minus_one.session.messages.len(), 1);
    assert_eq!(minus_one.session.messages[0].id(), "sb1");
}

#[test]
fn remote_proxy_keeps_count_only_policy_at_runtime_and_boot_for_tail_reads() {
    let state = test_app_state();
    let oversized = "X".repeat(SESSION_IN_MEMORY_MESSAGE_MAX_BYTES + 64);

    let proxy_id = {
        let mut inner = state.inner.lock().unwrap();
        let id = inner
            .create_session(Agent::Codex, None, "/tmp".to_owned(), None, None)
            .session
            .id;
        let idx = inner.find_session_index(&id).unwrap();
        let record = inner.session_mut_by_index(idx).unwrap();
        record.remote_id = Some("remote-peer".to_owned());
        record.remote_session_id = Some("remote-session-1".to_owned());
        replace_session_messages_on_record(
            record,
            vec![
                command_message("rp-0", oversized, CommandStatus::Success),
                text_message("rp-1", "small-tail"),
            ],
            None,
        );
        record.session.status = SessionStatus::Idle;
        inner.finish_body_sequence_commits();
        persist_state(state.persistence_path.as_ref(), &inner).unwrap();
        let watermark = inner.last_mutation_stamp;
        inner.trim_persisted_session_tails(watermark, std::slice::from_ref(&id));

        // Remote proxy keeps count-only retention so tail=2 returns both rows.
        let record = &inner.sessions[idx];
        assert_eq!(record.message_start_index, 0);
        assert_eq!(record.session.messages.len(), 2);
        assert!(record.session.messages_loaded);
        id
    };

    let tail = state.get_session_tail(&proxy_id, 2).unwrap();
    assert_eq!(
        tail.session
            .messages
            .iter()
            .map(Message::id)
            .collect::<Vec<_>>(),
        vec!["rp-0", "rp-1"]
    );

    // Boot loading also preserves count-only retention for hydrated remote proxies.
    let (reopened, _connection) = load_state_from_sqlite_with_timings(
        state.persistence_path.as_ref(),
        true,
        &mut BootStateLoadTimings::new(false),
    )
    .unwrap();
    let reopened = reopened.unwrap();
    let proxy = &reopened.sessions[reopened.find_session_index(&proxy_id).unwrap()];
    assert_eq!(proxy.message_start_index, 0);
    assert_eq!(proxy.session.messages.len(), 2);
    assert!(proxy.session.messages_loaded);
}

#[test]
fn pending_launcher_output_holds_resident_window_and_wakes_once_on_final_release() {
    let mut state = test_app_state();
    let (persist_tx, persist_rx) = std::sync::mpsc::channel::<PersistRequest>();
    state.persist_tx = persist_tx;
    let oversized = "L".repeat(SESSION_IN_MEMORY_MESSAGE_MAX_BYTES + 64);
    let (session_id, watermark) = {
        let mut inner = state.inner.lock().unwrap();
        let session_id = inner
            .create_session(Agent::Codex, None, "/tmp".to_owned(), None, None)
            .session
            .id;
        let idx = inner.find_session_index(&session_id).unwrap();
        let record = inner.session_mut_by_index(idx).unwrap();
        replace_session_messages_on_record(
            record,
            vec![
                command_message("launcher-card", "running...", CommandStatus::Running),
                command_message("after-launcher", oversized, CommandStatus::Success),
                text_message("tail", "idle while launcher finishes"),
            ],
            None,
        );
        record.session.status = SessionStatus::Idle;
        record
            .pending_launcher_outputs
            .insert("exec-1".to_owned(), LauncherOutputOwner::CodexItem);
        record
            .pending_launcher_outputs
            .insert("exec-2".to_owned(), LauncherOutputOwner::CodexItem);
        inner.finish_body_sequence_commits();
        persist_state(state.persistence_path.as_ref(), &inner).unwrap();
        let watermark = inner.last_mutation_stamp;
        inner.trim_persisted_session_tails(watermark, std::slice::from_ref(&session_id));

        assert_eq!(inner.sessions[idx].message_start_index, 0);
        assert_eq!(inner.sessions[idx].session.messages.len(), 3);
        assert!(inner.cold_transcripts.is_candidate(&session_id));
        (session_id, watermark)
    };
    while persist_rx.try_recv().is_ok() {}

    // Partial release leaves exec-2 pending and sends no persist wake.
    state.finish_late_launcher_output(&session_id, "exec-1");
    assert!(
        persist_rx.try_recv().is_err(),
        "partial launcher release must not wake a persistence pass"
    );

    // Duplicate release of an already-closed id sends no persist wake.
    state.finish_late_launcher_output(&session_id, "exec-1");
    assert!(
        persist_rx.try_recv().is_err(),
        "duplicate launcher release must not wake a persistence pass"
    );

    // Final release with no unrelated session mutation wakes exactly one Delta.
    state.finish_late_launcher_output(&session_id, "exec-2");
    assert!(
        matches!(persist_rx.try_recv(), Ok(PersistRequest::Delta)),
        "final launcher release for a deferred over-budget candidate must wake one Delta"
    );
    assert!(
        persist_rx.try_recv().is_err(),
        "final launcher release must send only one wake"
    );

    // Duplicate release after emptying sends no further wake.
    state.finish_late_launcher_output(&session_id, "exec-2");
    assert!(persist_rx.try_recv().is_err());

    // The recheck does not force an unpersisted trim when a newer mutation
    // exists above the durable watermark, and trims once that watermark catches up.
    {
        let mut inner = state.inner.lock().unwrap();
        let idx = inner.find_session_index(&session_id).unwrap();
        let rec = inner.session_mut_by_index(idx).unwrap();
        push_message_on_record(rec, text_message("unpersisted-tail", "not durable yet"));
        drop(inner.trim_cold_transcript_candidates(watermark));
        assert_eq!(inner.sessions[idx].message_start_index, 0);

        inner.finish_body_sequence_commits();
        persist_state(state.persistence_path.as_ref(), &inner).unwrap();
        let next_watermark = inner.last_mutation_stamp;
        drop(inner.trim_cold_transcript_candidates(next_watermark));
        let record = &inner.sessions[idx];
        assert_eq!(record.message_start_index, 2);
        assert_eq!(record.session.messages.len(), 2);
        assert_eq!(record.session.messages[0].id(), "tail");
        assert_eq!(record.session.messages[1].id(), "unpersisted-tail");
        assert!(record.resident_message_bytes.total_bytes() <= SESSION_IN_MEMORY_MESSAGE_MAX_BYTES);
        assert!(!inner.cold_transcripts.is_candidate(&session_id));
    }
}

#[test]
fn failed_excerpt_retry_and_late_sight_dedupe_survive_byte_budget() {
    let mut state = test_app_state();
    let (persist_tx, persist_rx) = std::sync::mpsc::channel::<PersistRequest>();
    state.persist_tx = persist_tx;
    let run_id = "test-byte-budget-failed-excerpt";
    let card_msg_id = "failed-card-0";
    let t0 = chrono::DateTime::parse_from_rfc3339("2026-12-16T06:00:00Z")
        .unwrap()
        .with_timezone(&chrono::Utc);
    let started_iso = "2026-12-16T06:00:00Z".to_owned();
    let ended_iso = "2026-12-16T06:00:30Z".to_owned();
    let digest = "results-digest-v1".to_owned();
    let oversized = "F".repeat(SESSION_IN_MEMORY_MESSAGE_MAX_BYTES + 64);

    let failed_snapshot_no_excerpt = TestRunCardSnapshot {
        run_id: run_id.to_owned(),
        worktree: "/tmp".to_owned(),
        run_dir: "/tmp/run-failed".to_owned(),
        preset: TestRunPreset::Focused,
        detached: Some(false),
        state: TestRunState::Failed,
        unknown_reason: None,
        interrupted: false,
        current_stage: Some("focused".to_owned()),
        started_at: Some(started_iso.clone()),
        ended_at: Some(ended_iso.clone()),
        exit_code: Some(1),
        stages: Vec::new(),
        stages_omitted: 0,
        error: None,
        error_truncated: false,
        failure: None,
        command: None,
        command_truncated: false,
    };

    let owner_id = {
        let mut inner = state.inner.lock().unwrap();
        let owner_id = inner
            .create_session(Agent::Codex, None, "/tmp".to_owned(), None, None)
            .session
            .id;
        let idx = inner.find_session_index(&owner_id).unwrap();
        let record = inner.session_mut_by_index(idx).unwrap();
        replace_session_messages_on_record(
            record,
            vec![
                Message::TestRun {
                    id: card_msg_id.to_owned(),
                    timestamp: started_iso.clone(),
                    author: Author::System,
                    schema_version: 1,
                    run: failed_snapshot_no_excerpt.clone(),
                },
                command_message(
                    "failed-oversized",
                    oversized.clone(),
                    CommandStatus::Success,
                ),
                text_message("failed-tail", "after failed card"),
            ],
            None,
        );
        record.session.status = SessionStatus::Idle;
        inner.test_runs.cards_enabled = true;
        inner.test_run_cards_epoch = Some("2026-12-16T05:00:00Z".to_owned());
        inner.test_run_cards.insert(
            run_id.to_owned(),
            TestRunCardRef {
                session_id: owner_id.clone(),
                message_id: card_msg_id.to_owned(),
                terminal: true,
                failure_detail_version: None,
                started_at: Some(started_iso.clone()),
            },
        );
        owner_id
    };

    let failed_entry = TestRunEntry {
        summary: TestRunSummary {
            registration: TestRunRegistrationView::default(),
            run_id: run_id.to_owned(),
            project_id: None,
            worktree: "/tmp".to_owned(),
            run_dir: "/tmp/run-failed".to_owned(),
            preset: TestRunPreset::Focused,
            command: None,
            command_truncated: false,
            detached: Some(false),
            state: TestRunState::Failed,
            unknown_reason: None,
            interrupted: false,
            current_stage: Some("focused".to_owned()),
            stages: Vec::new(),
            owner_session_id: Some(owner_id.clone()),
            notify_to: None,
            notify_session_id: None,
            started_at: Some(started_iso.clone()),
            ended_at: Some(ended_iso.clone()),
            exit_code: Some(1),
            error: None,
            detail_version: Some(digest.clone()),
        },
        disk: Arc::new(TestRunDisk {
            run_id: run_id.to_owned(),
            request_identity: None,
            locator_identity: None,
            run_dir: PathBuf::from("/tmp/run-failed"),
            run_dir_display: "/tmp/run-failed".to_owned(),
            run_dir_key: "/tmp/run-failed".to_owned(),
            request_stamp: None,
            results_stamp: None,
            worktree: "/tmp".to_owned(),
            worktree_key: "/tmp".to_owned(),
            preset: TestRunPreset::Focused,
            command: None,
            command_truncated: false,
            detached: Some(false),
            committed_input: false,
            creator_pid: None,
            owner: Some(owner_id.clone()),
            notify_to: None,
            results: Some(TestRunResultsExtract::new(
                &json!({
                    "state": "failed",
                    "started": started_iso,
                    "ended": ended_iso,
                    "exitCode": 1
                }),
                digest.clone(),
            )),
            started_at: Some(started_iso.clone()),
            read_failures: 0,
            results_malformed: false,
            confirmed_unknown: None,
        }),
        discovered_project_id: None,
    };

    // Persist and trim while the failed card's excerpt has NOT been read yet
    // (before cards_needing_excerpt is even populated): the card stays resident.
    {
        let mut inner = state.inner.lock().unwrap();
        inner
            .test_runs
            .entries
            .replace_all(vec![failed_entry.clone()]);
        inner.finish_body_sequence_commits();
        persist_state(state.persistence_path.as_ref(), &inner).unwrap();
        let watermark = inner.last_mutation_stamp;
        inner.trim_persisted_session_tails(watermark, std::slice::from_ref(&owner_id));
        let idx = inner.find_session_index(&owner_id).unwrap();
        assert_eq!(
            inner.sessions[idx].message_start_index, 0,
            "failed card with unread excerpt version must stay resident across runtime trim"
        );
        assert!(inner.cold_transcripts.is_candidate(&owner_id));
    }

    // Boot before first scan also keeps a Failed card with failure_detail_version=None resident.
    {
        let (reopened, _) = load_state_from_sqlite_with_timings(
            state.persistence_path.as_ref(),
            true,
            &mut BootStateLoadTimings::new(false),
        )
        .unwrap();
        let reopened = reopened.unwrap();
        let idx = reopened.find_session_index(&owner_id).unwrap();
        assert_eq!(
            reopened.sessions[idx].message_start_index, 0,
            "boot must keep a Failed card whose failure_detail_version is None resident for retry"
        );
    }

    // Retry succeeds: card receives the excerpt, wakes a recheck, and trims cleanly.
    while persist_rx.try_recv().is_ok() {}
    {
        let mut inner = state.inner.lock().unwrap();
        let mut failures = HashMap::new();
        failures.insert(
            run_id.to_owned(),
            TestRunCardFailureRead::Read {
                digest: digest.clone(),
                failure: Some(TestRunCardFailure {
                    phase: TestRunCardFailurePhase::Stage,
                    name: "focused".to_owned(),
                    excerpt: "assertion failed: expected 1".to_owned(),
                    truncated: false,
                }),
            },
        );
        let changed = HashSet::new();
        state.sync_test_run_cards_at_locked(
            &mut inner,
            std::slice::from_ref(&failed_entry),
            &changed,
            &failures,
            t0 + chrono::TimeDelta::minutes(1),
            &|_, _| {},
        );
        let idx = inner.find_session_index(&owner_id).unwrap();
        assert!(matches!(
            &inner.sessions[idx].session.messages[0],
            Message::TestRun { run, .. }
                if run.failure.as_ref().is_some_and(|f| f.excerpt.contains("assertion failed"))
        ));
        assert_eq!(
            inner
                .test_run_cards
                .get(run_id)
                .unwrap()
                .failure_detail_version,
            Some(digest.clone())
        );

        inner.finish_body_sequence_commits();
        persist_state(state.persistence_path.as_ref(), &inner).unwrap();
        let watermark = inner.last_mutation_stamp;
        inner.trim_persisted_session_tails(watermark, std::slice::from_ref(&owner_id));
        let record = &inner.sessions[idx];
        assert_eq!(record.message_start_index, 2);
        assert_eq!(record.session.messages.len(), 1);
        assert_eq!(record.session.messages[0].id(), "failed-tail");
        assert!(!inner.cold_transcripts.is_candidate(&owner_id));
    }

    // Now the terminal card is Cold with its `started_at` hint. Remove the run
    // from the index inside the 10-minute late-sight window: sync keeps the
    // entry, scheduling defers cleanup until t0 + 10m + 1s, returning inside
    // the window creates NO duplicate card, and expiry past the window cleans up.
    {
        let mut inner = state.inner.lock().unwrap();
        inner.test_runs.entries = TestRunEntries::default();
        let inside_window = t0 + chrono::TimeDelta::minutes(5);
        state.sync_test_run_cards_at_locked(
            &mut inner,
            &[],
            &HashSet::new(),
            &HashMap::new(),
            inside_window,
            &|_, _| {},
        );
        assert!(
            inner.test_run_cards.contains_key(run_id),
            "Cold terminal card must stay deduplicated inside the late-sight window"
        );
        let pending = test_run_cards_pending_work(&inner, &HashMap::new(), inside_window);
        assert!(!pending.immediate);
        assert_eq!(
            pending.earliest_cleanup_at,
            Some(t0 + TEST_RUN_CARD_LATE_SIGHT_WINDOW + chrono::TimeDelta::seconds(1))
        );

        let count_before_return =
            session_message_count(&inner.sessions[inner.find_session_index(&owner_id).unwrap()]);
        let returning_at = t0 + chrono::TimeDelta::minutes(6);
        inner
            .test_runs
            .entries
            .replace_all(vec![failed_entry.clone()]);
        let mut changed = HashSet::new();
        changed.insert(run_id.to_owned());
        state.sync_test_run_cards_at_locked(
            &mut inner,
            std::slice::from_ref(&failed_entry),
            &changed,
            &HashMap::new(),
            returning_at,
            &|_, _| {},
        );
        let count_after_return =
            session_message_count(&inner.sessions[inner.find_session_index(&owner_id).unwrap()]);
        assert_eq!(
            count_after_return, count_before_return,
            "returning inside the late-sight window must not create a duplicate card"
        );

        // Run leaves again; advance past the late-sight window so scheduling
        // requests immediate cleanup and sync removes the expired entry.
        inner.test_runs.entries = TestRunEntries::default();
        state.sync_test_run_cards_at_locked(
            &mut inner,
            &[],
            &HashSet::new(),
            &HashMap::new(),
            returning_at,
            &|_, _| {},
        );
        assert!(inner.test_run_cards.contains_key(run_id));
        let expired_at = t0 + TEST_RUN_CARD_LATE_SIGHT_WINDOW + chrono::TimeDelta::seconds(2);
        let pending_expired = test_run_cards_pending_work(&inner, &HashMap::new(), expired_at);
        assert!(pending_expired.immediate);
        state.sync_test_run_cards_at_locked(
            &mut inner,
            &[],
            &HashSet::new(),
            &HashMap::new(),
            expired_at,
            &|_, _| {},
        );
        assert!(
            !inner.test_run_cards.contains_key(run_id),
            "expired Cold terminal card entry must be removed cleanly"
        );
    }

    // Verify that removing an indexed failed run with an unread excerpt inside
    // the late-sight window wakes `PersistRequest::Delta` on both full and
    // delta scans even though late-sight deduplication keeps the card entry.
    for use_delta_scan in [false, true] {
        let disappear_run_id = if use_delta_scan {
            "test-byte-budget-failed-disappear-delta"
        } else {
            "test-byte-budget-failed-disappear-full"
        };
        let disappear_msg_id = format!("card-{disappear_run_id}");
        let mut disappear_entry = failed_entry.clone();
        disappear_entry.summary.run_id = disappear_run_id.to_owned();
        let mut disk = (*disappear_entry.disk).clone();
        disk.run_id = disappear_run_id.to_owned();
        disappear_entry.disk = Arc::new(disk);

        let mut disappear_snapshot = failed_snapshot_no_excerpt.clone();
        disappear_snapshot.run_id = disappear_run_id.to_owned();

        let disappear_owner = {
            let mut inner = state.inner.lock().unwrap();
            let id = inner
                .create_session(Agent::Codex, None, "/tmp".to_owned(), None, None)
                .session
                .id;
            let idx = inner.find_session_index(&id).unwrap();
            let rec = inner.session_mut_by_index(idx).unwrap();
            replace_session_messages_on_record(
                rec,
                vec![
                    Message::TestRun {
                        id: disappear_msg_id.clone(),
                        timestamp: started_iso.clone(),
                        author: Author::System,
                        schema_version: 1,
                        run: disappear_snapshot,
                    },
                    command_message(
                        "disappear-oversized",
                        oversized.clone(),
                        CommandStatus::Success,
                    ),
                    text_message("disappear-tail", "after failed card"),
                ],
                None,
            );
            rec.session.status = SessionStatus::Idle;
            inner.test_run_cards.insert(
                disappear_run_id.to_owned(),
                TestRunCardRef {
                    session_id: id.clone(),
                    message_id: disappear_msg_id,
                    terminal: true,
                    failure_detail_version: None,
                    started_at: Some(started_iso.clone()),
                },
            );
            disappear_entry.summary.owner_session_id = Some(id.clone());
            inner
                .test_runs
                .entries
                .replace_all(vec![disappear_entry.clone()]);
            // First scan records `cards_needing_excerpt` while excerpt is Unavailable.
            let mut unavailable = HashMap::new();
            unavailable.insert(
                disappear_run_id.to_owned(),
                TestRunCardFailureRead::Unavailable,
            );
            state.sync_test_run_cards_at_locked(
                &mut inner,
                std::slice::from_ref(&disappear_entry),
                &HashSet::new(),
                &unavailable,
                t0 + chrono::TimeDelta::minutes(1),
                &|_, _| {},
            );
            assert!(
                inner
                    .test_runs
                    .cards_needing_excerpt
                    .contains(disappear_run_id)
            );
            inner.finish_body_sequence_commits();
            persist_state(state.persistence_path.as_ref(), &inner).unwrap();
            let watermark = inner.last_mutation_stamp;
            inner.trim_persisted_session_tails(watermark, std::slice::from_ref(&id));
            assert!(inner.cold_transcripts.is_candidate(&id));
            id
        };

        while persist_rx.try_recv().is_ok() {}
        {
            let mut inner = state.inner.lock().unwrap();
            inner.test_runs.entries = TestRunEntries::default();
            if use_delta_scan {
                let mut released = HashSet::new();
                state.sync_test_run_cards_delta_at_locked(
                    &mut inner,
                    &HashSet::new(),
                    &[disappear_run_id.to_owned()],
                    &HashSet::new(),
                    &HashMap::new(),
                    t0 + chrono::TimeDelta::minutes(2),
                    &mut released,
                    &|_, _| {},
                );
            } else {
                state.sync_test_run_cards_at_locked(
                    &mut inner,
                    &[],
                    &HashSet::new(),
                    &HashMap::new(),
                    t0 + chrono::TimeDelta::minutes(2),
                    &|_, _| {},
                );
            }
            assert!(
                inner.test_run_cards.contains_key(disappear_run_id),
                "late-sight dedupe keeps the card entry when run disappears within window"
            );
            assert!(
                matches!(persist_rx.try_recv(), Ok(PersistRequest::Delta)),
                "removing an indexed failed run with unread excerpt must wake Delta (use_delta_scan={use_delta_scan})"
            );
            let watermark = inner.last_mutation_stamp;
            drop(inner.trim_cold_transcript_candidates(watermark));
            let idx = inner.find_session_index(&disappear_owner).unwrap();
            assert_eq!(inner.sessions[idx].message_start_index, 2);
            assert!(!inner.cold_transcripts.is_candidate(&disappear_owner));
        }
    }
}

#[test]
fn boot_checks_durable_card_body_before_evicting_deferred_running_card() {
    let state = test_app_state();
    let run_id = "test-byte-budget-deferred-running";
    let card_msg_id = "deferred-card-0";
    let oversized = "D".repeat(SESSION_IN_MEMORY_MESSAGE_MAX_BYTES + 64);
    let running_snapshot = TestRunCardSnapshot {
        run_id: run_id.to_owned(),
        worktree: "/tmp".to_owned(),
        run_dir: "/tmp/run-deferred".to_owned(),
        preset: TestRunPreset::Focused,
        detached: Some(false),
        state: TestRunState::Running,
        unknown_reason: None,
        interrupted: false,
        current_stage: Some("focused".to_owned()),
        started_at: Some("2026-12-16T06:00:00Z".to_owned()),
        ended_at: None,
        exit_code: None,
        stages: Vec::new(),
        stages_omitted: 0,
        error: None,
        error_truncated: false,
        failure: None,
        command: None,
        command_truncated: false,
    };

    let owner_id = {
        let mut inner = state.inner.lock().unwrap();
        let owner_id = inner
            .create_session(Agent::Codex, None, "/tmp".to_owned(), None, None)
            .session
            .id;
        let idx = inner.find_session_index(&owner_id).unwrap();
        let record = inner.session_mut_by_index(idx).unwrap();
        replace_session_messages_on_record(
            record,
            vec![
                Message::TestRun {
                    id: card_msg_id.to_owned(),
                    timestamp: "2026-12-16T06:00:00Z".to_owned(),
                    author: Author::System,
                    schema_version: 1,
                    run: running_snapshot,
                },
                command_message("deferred-oversized", oversized, CommandStatus::Success),
                text_message("deferred-tail", "after deferred running card"),
            ],
            None,
        );
        record.session.status = SessionStatus::Idle;
        // Simulate metadata committing `terminal: true` while the durable
        // SQLite transcript row still holds `Running`.
        inner.test_run_cards.insert(
            run_id.to_owned(),
            TestRunCardRef {
                session_id: owner_id.clone(),
                message_id: card_msg_id.to_owned(),
                terminal: true,
                failure_detail_version: None,
                started_at: Some("2026-12-16T06:00:00Z".to_owned()),
            },
        );
        inner.finish_body_sequence_commits();
        persist_state(state.persistence_path.as_ref(), &inner).unwrap();
        owner_id
    };

    let (reopened, _) = load_state_from_sqlite_with_timings(
        state.persistence_path.as_ref(),
        true,
        &mut BootStateLoadTimings::new(false),
    )
    .unwrap();
    let reopened = reopened.unwrap();
    let idx = reopened.find_session_index(&owner_id).unwrap();
    assert_eq!(
        reopened.sessions[idx].message_start_index, 0,
        "boot must not byte-evict a durable Running card even when metadata says terminal=true"
    );
    assert_eq!(reopened.sessions[idx].session.messages.len(), 3);
    assert!(
        !reopened.test_run_cards.get(run_id).unwrap().terminal,
        "deferred Running card must stay non-terminal after boot for first-scan reconciliation"
    );
    let passed_summary = TestRunSummary {
        registration: TestRunRegistrationView {
            restart_would_void_evidence: Some(false),
            ..TestRunRegistrationView::default()
        },
        run_id: run_id.to_owned(),
        project_id: None,
        worktree: "/tmp".to_owned(),
        run_dir: "/tmp/run-deferred".to_owned(),
        preset: TestRunPreset::Focused,
        command: None,
        command_truncated: false,
        detached: Some(false),
        state: TestRunState::Passed,
        unknown_reason: None,
        interrupted: false,
        current_stage: None,
        stages: Vec::new(),
        owner_session_id: Some(owner_id),
        notify_to: None,
        notify_session_id: None,
        started_at: Some("2026-12-16T06:00:00Z".to_owned()),
        ended_at: Some("2026-12-16T06:01:00Z".to_owned()),
        exit_code: Some(0),
        error: None,
        detail_version: None,
    };
    assert!(
        !test_run_compaction_eligible(&reopened, &passed_summary),
        "compaction must wait until the durable Running card is reconciled"
    );

    // Metadata-ahead Failed case: metadata has `terminal=true` and
    // `failure_detail_version=Some(new_digest)`, while the durable SQLite
    // `Failed` row still lacks the excerpt (`failure: None`). Boot must hold
    // the card resident and reset `failure_detail_version` to `None` so the
    // first scan reconciles the excerpt instead of evicting the card Cold.
    let failed_ahead_run_id = "test-byte-budget-failed-metadata-ahead";
    let failed_ahead_msg_id = "failed-ahead-card-0";
    let failed_ahead_owner = {
        let mut inner = state.inner.lock().unwrap();
        let id = inner
            .create_session(Agent::Codex, None, "/tmp".to_owned(), None, None)
            .session
            .id;
        let idx = inner.find_session_index(&id).unwrap();
        let rec = inner.session_mut_by_index(idx).unwrap();
        replace_session_messages_on_record(
            rec,
            vec![
                Message::TestRun {
                    id: failed_ahead_msg_id.to_owned(),
                    timestamp: "2026-12-16T06:00:00Z".to_owned(),
                    author: Author::System,
                    schema_version: 1,
                    run: TestRunCardSnapshot {
                        run_id: failed_ahead_run_id.to_owned(),
                        worktree: "/tmp".to_owned(),
                        run_dir: "/tmp/run-failed-ahead".to_owned(),
                        preset: TestRunPreset::Focused,
                        detached: Some(false),
                        state: TestRunState::Failed,
                        unknown_reason: None,
                        interrupted: false,
                        current_stage: Some("focused".to_owned()),
                        started_at: Some("2026-12-16T06:00:00Z".to_owned()),
                        ended_at: Some("2026-12-16T06:00:30Z".to_owned()),
                        exit_code: Some(1),
                        stages: Vec::new(),
                        stages_omitted: 0,
                        error: None,
                        error_truncated: false,
                        failure: None,
                        command: None,
                        command_truncated: false,
                    },
                },
                command_message(
                    "failed-ahead-oversized",
                    "A".repeat(SESSION_IN_MEMORY_MESSAGE_MAX_BYTES + 64),
                    CommandStatus::Success,
                ),
                text_message("failed-ahead-tail", "after metadata-ahead failed card"),
            ],
            None,
        );
        rec.session.status = SessionStatus::Idle;
        inner.test_run_cards.insert(
            failed_ahead_run_id.to_owned(),
            TestRunCardRef {
                session_id: id.clone(),
                message_id: failed_ahead_msg_id.to_owned(),
                terminal: true,
                failure_detail_version: Some("new-uncommitted-digest".to_owned()),
                started_at: Some("2026-12-16T06:00:00Z".to_owned()),
            },
        );
        inner.finish_body_sequence_commits();
        persist_state(state.persistence_path.as_ref(), &inner).unwrap();
        id
    };
    let (reopened_failed_ahead, _) = load_state_from_sqlite_with_timings(
        state.persistence_path.as_ref(),
        true,
        &mut BootStateLoadTimings::new(false),
    )
    .unwrap();
    let reopened_failed_ahead = reopened_failed_ahead.unwrap();
    let fidx = reopened_failed_ahead
        .find_session_index(&failed_ahead_owner)
        .unwrap();
    assert_eq!(
        reopened_failed_ahead.sessions[fidx].message_start_index, 0,
        "boot must keep durable Failed card resident when metadata failure_detail_version may lead the durable row"
    );
    assert_eq!(
        reopened_failed_ahead
            .test_run_cards
            .get(failed_ahead_run_id)
            .unwrap()
            .failure_detail_version,
        None
    );

    // Card older than the 64-message SQLite count tail with metadata ahead of
    // a deferred durable Running card: boot must NOT reinstate unverified
    // `terminal=true` or `failure_detail_version` from metadata, preserving
    // compaction gating across restart.
    let older_than_tail_run_id = "test-byte-budget-older-than-64-tail";
    let older_than_tail_msg_id = "older-tail-card-0";
    let older_than_tail_owner = {
        let mut inner = state.inner.lock().unwrap();
        let id = inner
            .create_session(Agent::Codex, None, "/tmp".to_owned(), None, None)
            .session
            .id;
        let idx = inner.find_session_index(&id).unwrap();
        let rec = inner.session_mut_by_index(idx).unwrap();
        let mut messages = Vec::with_capacity(SQLITE_SESSION_TAIL_MESSAGES + 1);
        messages.push(Message::TestRun {
            id: older_than_tail_msg_id.to_owned(),
            timestamp: "2026-12-16T06:00:00Z".to_owned(),
            author: Author::System,
            schema_version: 1,
            run: TestRunCardSnapshot {
                run_id: older_than_tail_run_id.to_owned(),
                worktree: "/tmp".to_owned(),
                run_dir: "/tmp/run-older-tail".to_owned(),
                preset: TestRunPreset::Focused,
                detached: Some(false),
                state: TestRunState::Running,
                unknown_reason: None,
                interrupted: false,
                current_stage: Some("focused".to_owned()),
                started_at: Some("2026-12-16T06:00:00Z".to_owned()),
                ended_at: None,
                exit_code: None,
                stages: Vec::new(),
                stages_omitted: 0,
                error: None,
                error_truncated: false,
                failure: None,
                command: None,
                command_truncated: false,
            },
        });
        for i in 0..SQLITE_SESSION_TAIL_MESSAGES {
            messages.push(text_message(&format!("older-tail-msg-{i}"), "small"));
        }
        replace_session_messages_on_record(rec, messages, None);
        rec.session.status = SessionStatus::Idle;
        inner.test_run_cards.insert(
            older_than_tail_run_id.to_owned(),
            TestRunCardRef {
                session_id: id.clone(),
                message_id: older_than_tail_msg_id.to_owned(),
                terminal: true,
                failure_detail_version: Some("unverified-digest".to_owned()),
                started_at: Some("2026-12-16T06:00:00Z".to_owned()),
            },
        );
        inner.finish_body_sequence_commits();
        persist_state(state.persistence_path.as_ref(), &inner).unwrap();
        id
    };
    let (reopened_older, _) = load_state_from_sqlite_with_timings(
        state.persistence_path.as_ref(),
        false,
        &mut BootStateLoadTimings::new(false),
    )
    .unwrap();
    let mut reopened_older = reopened_older.unwrap();
    let oidx = reopened_older
        .find_session_index(&older_than_tail_owner)
        .unwrap();
    assert_eq!(reopened_older.sessions[oidx].message_start_index, 1);
    let older_card = reopened_older
        .test_run_cards
        .get(older_than_tail_run_id)
        .unwrap();
    assert!(
        !older_card.terminal,
        "boot must not reinstate unverified terminal=true for cards older than the 64-message tail"
    );
    assert_eq!(older_card.failure_detail_version, None);
    let older_summary = TestRunSummary {
        registration: TestRunRegistrationView {
            restart_would_void_evidence: Some(false),
            ..TestRunRegistrationView::default()
        },
        run_id: older_than_tail_run_id.to_owned(),
        project_id: None,
        worktree: "/tmp".to_owned(),
        run_dir: "/tmp/run-older-tail".to_owned(),
        preset: TestRunPreset::Focused,
        command: None,
        command_truncated: false,
        detached: Some(false),
        state: TestRunState::Passed,
        unknown_reason: None,
        interrupted: false,
        current_stage: None,
        stages: Vec::new(),
        owner_session_id: Some(older_than_tail_owner.clone()),
        notify_to: None,
        notify_session_id: None,
        started_at: Some("2026-12-16T06:00:00Z".to_owned()),
        ended_at: Some("2026-12-16T06:01:00Z".to_owned()),
        exit_code: Some(0),
        error: None,
        detail_version: None,
    };
    assert!(
        !test_run_compaction_eligible(&reopened_older, &older_summary),
        "compaction must stay gated for an unverified card older than the 64-message tail"
    );

    // Despite keeping `terminal == false` for conservative compaction gating,
    // the already-Cold older-than-64 card must NOT disable runtime byte
    // eviction for newer >2 MiB output in that session, nor disable boot byte
    // eviction on a subsequent restart after `terminal: false` is persisted.
    {
        let rec = reopened_older.session_mut_by_index(oidx).unwrap();
        push_message_on_record(
            rec,
            command_message(
                "older-tail-post-restart-oversized",
                "Z".repeat(SESSION_IN_MEMORY_MESSAGE_MAX_BYTES + 64),
                CommandStatus::Success,
            ),
        );
        push_message_on_record(
            rec,
            text_message("older-tail-post-restart-tail", "small suffix"),
        );
        reopened_older.finish_body_sequence_commits();
        persist_state(state.persistence_path.as_ref(), &reopened_older).unwrap();
        let watermark = reopened_older.last_mutation_stamp;
        reopened_older
            .trim_persisted_session_tails(watermark, std::slice::from_ref(&older_than_tail_owner));
        let record = &reopened_older.sessions[oidx];
        assert!(
            record.resident_message_bytes.total_bytes() <= SESSION_IN_MEMORY_MESSAGE_MAX_BYTES,
            "an older-than-64 Cold card with terminal=false must not disable runtime byte eviction"
        );
        assert_eq!(record.session.messages.len(), 1);
        assert_eq!(
            record.session.messages[0].id(),
            "older-tail-post-restart-tail"
        );
        assert!(
            !test_run_compaction_eligible(&reopened_older, &older_summary),
            "compaction gate must stay conservative after runtime byte trimming"
        );
    }

    // Second restart (with `terminal: false` now written to persisted metadata
    // and the oversized message sitting inside the last 64 messages): boot
    // must STILL byte-evict the oversized prefix while keeping compaction gated.
    let (reopened_second, _) = load_state_from_sqlite_with_timings(
        state.persistence_path.as_ref(),
        false,
        &mut BootStateLoadTimings::new(false),
    )
    .unwrap();
    let reopened_second = reopened_second.unwrap();
    let oidx2 = reopened_second
        .find_session_index(&older_than_tail_owner)
        .unwrap();
    assert!(
        reopened_second.sessions[oidx2]
            .resident_message_bytes
            .total_bytes()
            <= SESSION_IN_MEMORY_MESSAGE_MAX_BYTES,
        "an older-than-64 Cold card persisted with terminal=false must not disable boot byte eviction on a second restart"
    );
    assert_eq!(reopened_second.sessions[oidx2].session.messages.len(), 1);
    assert_eq!(
        reopened_second.sessions[oidx2].session.messages[0].id(),
        "older-tail-post-restart-tail"
    );
    assert!(!test_run_compaction_eligible(
        &reopened_second,
        &older_summary
    ));
}

#[test]
fn hydrating_byte_trimmed_window_preserves_active_turn_start_message_count() {
    let state = test_app_state();
    let oversized = "H".repeat(SESSION_IN_MEMORY_MESSAGE_MAX_BYTES + 64);

    let session_id = {
        let mut inner = state.inner.lock().unwrap();
        let session_id = inner
            .create_session(Agent::Codex, None, "/tmp".to_owned(), None, None)
            .session
            .id;
        let idx = inner.find_session_index(&session_id).unwrap();
        let record = inner.session_mut_by_index(idx).unwrap();
        replace_session_messages_on_record(
            record,
            vec![
                text_message("prev-turn-reply", "previous-turn-reply"),
                command_message("prev-oversized", oversized, CommandStatus::Success),
                text_message("prev-tail", "pre-turn tail"),
            ],
            None,
        );
        record.session.status = SessionStatus::Idle;
        inner.finish_body_sequence_commits();
        persist_state(state.persistence_path.as_ref(), &inner).unwrap();
        let watermark = inner.last_mutation_stamp;
        inner.trim_persisted_session_tails(watermark, std::slice::from_ref(&session_id));

        let record = &mut inner.sessions[idx];
        assert_eq!(record.message_start_index, 2);
        assert_eq!(record.session.messages.len(), 1);

        // Start a new active turn on the trimmed window (absolute boundary = 2 + 1 = 3).
        record.session.status = SessionStatus::Active;
        record.active_turn_start_message_count = Some(record.session.messages.len());
        push_message_on_record(
            record,
            command_message("current-turn-cmd", "running", CommandStatus::Running),
        );
        session_id
    };

    let window = state
        .read_local_session_tail_window(&session_id, SESSION_IN_MEMORY_MESSAGE_LIMIT)
        .unwrap();
    let window_repeat = state
        .read_local_session_tail_window(&session_id, SESSION_IN_MEMORY_MESSAGE_LIMIT)
        .unwrap();
    assert_eq!(window.start_index, 0);
    assert_eq!(window.messages.len(), 4);

    {
        let mut inner = state.inner.lock().unwrap();
        let idx = inner.find_session_index(&session_id).unwrap();
        let still_owns =
            file_change_owner_capture_still_owns_after(&mut inner.sessions[idx], |record| {
                install_cold_session_window(record, window).unwrap();
            });
        assert!(
            still_owns,
            "an in-flight file watcher capture must still own the active turn after hydration prepends older messages"
        );
        let record = &inner.sessions[idx];
        assert_eq!(record.message_start_index, 0);
        assert_eq!(record.active_turn_start_message_count, Some(3));
        let active_slice = record
            .session
            .messages
            .window(record.active_turn_start_message_count.unwrap()..);
        assert_eq!(
            active_slice.iter().map(Message::id).collect::<Vec<_>>(),
            vec!["current-turn-cmd"],
            "pre-turn messages must stay outside the active turn slice after hydration"
        );

        // Repeated install of the same window must not shift the boundary again.
        install_cold_session_window(&mut inner.sessions[idx], window_repeat).unwrap();
        assert_eq!(inner.sessions[idx].active_turn_start_message_count, Some(3));
    }
}

#[test]
fn finished_delegation_child_with_settled_orphan_enforces_byte_budget_and_keeps_cold_candidacy() {
    let state = test_app_state();
    let run_id = "test-child-settled-orphan";
    let card_msg_id = "child-orphan-card-0";
    let oversized = "C".repeat(SESSION_IN_MEMORY_MESSAGE_MAX_BYTES + 64);

    let (parent_id, child_id) = {
        let mut inner = state.inner.lock().unwrap();
        let parent_id = inner
            .create_session(Agent::Codex, None, "/tmp".to_owned(), None, None)
            .session
            .id;
        let child_id = inner
            .create_session(Agent::Codex, None, "/tmp".to_owned(), None, None)
            .session
            .id;
        let delegation_id = "delegation-finished-child-orphan".to_owned();
        let cidx = inner.find_session_index(&child_id).unwrap();
        let child = inner.session_mut_by_index(cidx).unwrap();
        child.session.parent_delegation_id = Some(delegation_id.clone());
        child.session.status = SessionStatus::Idle;
        child.runtime = SessionRuntime::None;
        replace_session_messages_on_record(
            child,
            vec![
                Message::TestRun {
                    id: card_msg_id.to_owned(),
                    timestamp: "2026-12-16T06:00:00Z".to_owned(),
                    author: Author::System,
                    schema_version: 1,
                    run: TestRunCardSnapshot {
                        run_id: run_id.to_owned(),
                        worktree: "/tmp".to_owned(),
                        run_dir: "/tmp/run-child-orphan".to_owned(),
                        preset: TestRunPreset::Focused,
                        detached: Some(false),
                        state: TestRunState::Running,
                        unknown_reason: None,
                        interrupted: false,
                        current_stage: Some("focused".to_owned()),
                        started_at: Some("2026-12-16T06:00:00Z".to_owned()),
                        ended_at: None,
                        exit_code: None,
                        stages: Vec::new(),
                        stages_omitted: 0,
                        error: None,
                        error_truncated: false,
                        failure: None,
                        command: None,
                        command_truncated: false,
                    },
                },
                command_message("child-oversized", oversized.clone(), CommandStatus::Success),
                text_message("child-tail", "small child tail"),
            ],
            None,
        );
        inner.delegations.push(DelegationRecord {
            original_project_id: None,
            project_basis_recorded: false,
            id: delegation_id,
            parent_session_id: parent_id.clone(),
            child_session_id: child_id.clone(),
            mode: DelegationMode::Explorer,
            status: DelegationStatus::Completed,
            title: "Finished child".to_owned(),
            prompt: "inspect".to_owned(),
            cwd: "/tmp".to_owned(),
            agent: Agent::Codex,
            model: None,
            write_policy: DelegationWritePolicy::ReadOnly,
            created_at: "2026-12-16T06:00:00Z".to_owned(),
            started_at: Some("2026-12-16T06:00:00Z".to_owned()),
            completed_at: Some("2026-12-16T06:01:00Z".to_owned()),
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
        inner.test_runs.scanned_once = true;
        inner.test_run_cards.insert(
            run_id.to_owned(),
            TestRunCardRef {
                session_id: child_id.clone(),
                message_id: card_msg_id.to_owned(),
                terminal: false,
                failure_detail_version: None,
                started_at: Some("2026-12-16T06:00:00Z".to_owned()),
            },
        );
        inner.finish_body_sequence_commits();
        persist_state(state.persistence_path.as_ref(), &inner).unwrap();
        let watermark = inner.last_mutation_stamp;

        // While the orphan card is still live (`Running`), the child stays
        // resident at full tail and is enrolled as a candidate (`Retry`).
        inner.trim_persisted_session_tails(watermark, std::slice::from_ref(&child_id));
        assert_eq!(inner.sessions[cidx].message_start_index, 0);
        assert_eq!(inner.sessions[cidx].session.messages.len(), 3);
        assert!(inner.cold_transcripts.is_candidate(&child_id));

        // Settle the unindexed orphan to `Unknown(NotIndexed)`: candidate
        // recheck must apply the durable-prefix 2 MiB byte budget while
        // keeping the child enrolled in `candidates` for full cold trim.
        inner
            .test_runs
            .insert_settled_orphan_card(run_id, &child_id);
        drop(inner.trim_cold_transcript_candidates(watermark));
        let child = &inner.sessions[cidx];
        assert_eq!(child.message_start_index, 2);
        assert_eq!(child.session.messages.len(), 1);
        assert_eq!(child.session.messages[0].id(), "child-tail");
        assert!(child.resident_message_bytes.total_bytes() <= SESSION_IN_MEMORY_MESSAGE_MAX_BYTES);
        assert!(
            inner.cold_transcripts.is_candidate(&child_id),
            "byte-trimmed finished child with a card entry must stay enrolled for full cold trim"
        );

        // Appending another >2 MiB output on a settled-orphan child is also
        // bounded directly by `trim_persisted_session_tails` (`Retry` arm).
        let child_mut = inner.session_mut_by_index(cidx).unwrap();
        push_message_on_record(
            child_mut,
            command_message("child-oversized-2", oversized, CommandStatus::Success),
        );
        push_message_on_record(child_mut, text_message("child-tail-2", "second small tail"));
        inner.finish_body_sequence_commits();
        persist_state(state.persistence_path.as_ref(), &inner).unwrap();
        let watermark2 = inner.last_mutation_stamp;
        inner.trim_persisted_session_tails(watermark2, std::slice::from_ref(&child_id));
        let child = &inner.sessions[cidx];
        assert_eq!(child.session.messages.len(), 1);
        assert_eq!(child.session.messages[0].id(), "child-tail-2");
        assert!(child.resident_message_bytes.total_bytes() <= SESSION_IN_MEMORY_MESSAGE_MAX_BYTES);
        assert!(inner.cold_transcripts.is_candidate(&child_id));

        // Once the card entry leaves `test_run_cards`, existing full-cold
        // eligibility still trims the finished child to 0 resident messages.
        inner.test_run_cards.remove(run_id);
        drop(inner.trim_cold_transcript_candidates(watermark2));
        let child = &inner.sessions[cidx];
        assert!(child.session.messages.is_empty());
        assert_eq!(child.message_start_index, 5);
        assert!(!inner.cold_transcripts.is_candidate(&child_id));

        (parent_id, child_id)
    };
    let _ = (parent_id, child_id);
}

#[test]
fn sse_session_snapshot_clone_does_not_strand_over_budget_root_after_file_change_grace() {
    let state = test_app_state();
    let oversized = "S".repeat(SESSION_IN_MEMORY_MESSAGE_MAX_BYTES + 64);
    let before_grace = std::time::Instant::now();
    let grace_deadline = before_grace + std::time::Duration::from_secs(1);
    let past_grace = grace_deadline + std::time::Duration::from_millis(1);

    let (session_id, tracking) = {
        let mut inner = state.inner.lock().unwrap();
        let session_id = inner
            .create_session(Agent::Codex, None, "/tmp".to_owned(), None, None)
            .session
            .id;
        let idx = inner.find_session_index(&session_id).unwrap();
        let tracking = Arc::new(FileChangeTrackingLifetime::new(None));
        let rec = inner.session_mut_by_index(idx).unwrap();
        replace_session_messages_on_record(
            rec,
            vec![
                command_message("sse-oversized", oversized, CommandStatus::Success),
                text_message("sse-tail", "small suffix"),
            ],
            None,
        );
        rec.session.status = SessionStatus::Idle;
        rec.active_turn_file_change_grace_deadline = Some(grace_deadline);
        rec.file_change_tracking = Some(Arc::clone(&tracking));
        inner.finish_body_sequence_commits();
        persist_state(state.persistence_path.as_ref(), &inner).unwrap();
        let watermark = inner.last_mutation_stamp;
        // Enroll as candidate using an explicit instant before `grace_deadline`.
        inner.trim_persisted_session_tails_at(
            watermark,
            std::slice::from_ref(&session_id),
            before_grace,
        );
        assert_eq!(inner.sessions[idx].message_start_index, 0);
        assert!(inner.cold_transcripts.is_candidate(&session_id));
        (session_id, tracking)
    };

    // An explicit in-flight watcher capture DOES hold the session resident past
    // the grace deadline.
    let active_capture = tracking.acquire_capture();
    {
        let mut inner = state.inner.lock().unwrap();
        let watermark = inner.last_mutation_stamp;
        drop(inner.trim_cold_transcript_candidates_at(watermark, past_grace));
        let idx = inner.find_session_index(&session_id).unwrap();
        assert_eq!(inner.sessions[idx].message_start_index, 0);
        assert!(inner.cold_transcripts.is_candidate(&session_id));
    }
    drop(active_capture);

    // Hold an immutable SSE session row snapshot (`CapturedSessionRows` clones
    // `inner.sessions`, so mutably detaching the row clones `file_change_tracking`
    // and raises `Arc::strong_count` above 1 with zero active watcher captures).
    // The post-grace recheck must STILL trim the oversized root under budget.
    {
        let mut inner = state.inner.lock().unwrap();
        let _sse_snapshot_rows = inner.sessions.clone();
        let watermark = inner.last_mutation_stamp;
        drop(inner.trim_cold_transcript_candidates_at(watermark, past_grace));
        let idx = inner.find_session_index(&session_id).unwrap();
        let record = &inner.sessions[idx];
        assert_eq!(
            record.message_start_index, 1,
            "an immutable SSE snapshot clone must not masquerade as an active file-change capture"
        );
        assert_eq!(record.session.messages.len(), 1);
        assert_eq!(record.session.messages[0].id(), "sse-tail");
        assert!(record.resident_message_bytes.total_bytes() <= SESSION_IN_MEMORY_MESSAGE_MAX_BYTES);
        assert!(!inner.cold_transcripts.is_candidate(&session_id));
    }
}

#[test]
fn shared_codex_oversized_streamed_reply_survives_trim_until_completed_turn_cleanup() {
    let mut state = test_app_state();
    let (persist_tx, persist_rx) = mpsc::channel::<PersistRequest>();
    state.persist_tx = persist_tx;
    let session_id = test_session_id(&state, Agent::Codex);
    let (mut runtime, _input_rx, process) =
        test_shared_codex_runtime("shared-codex-oversized-late-final");
    let (manual_sessions, cleanup_rx) = SharedCodexSessions::new_with_manual_cleanup();
    runtime.sessions = manual_sessions;

    {
        let mut inner = state.inner.lock().expect("state mutex poisoned");
        let index = inner
            .find_session_index(&session_id)
            .expect("Codex session should exist");
        inner.sessions[index].runtime = SessionRuntime::Codex(CodexRuntimeHandle {
            runtime_id: runtime.runtime_id.clone(),
            input_tx: runtime.input_tx.clone(),
            process,
            shared_session: Some(SharedCodexSessionHandle {
                runtime: runtime.clone(),
                session_id: session_id.clone(),
            }),
        });
        inner.sessions[index].session.status = SessionStatus::Active;
    }

    runtime
        .sessions
        .lock()
        .expect("shared Codex session mutex poisoned")
        .insert(
            session_id.clone(),
            SharedCodexSessionState {
                thread_id: Some("conversation-oversized".to_owned()),
                ..SharedCodexSessionState::default()
            },
        );
    runtime
        .thread_sessions
        .lock()
        .expect("shared Codex thread mutex poisoned")
        .insert("conversation-oversized".to_owned(), session_id.clone());

    let pending_requests = Arc::new(Mutex::new(HashMap::new()));
    let cmd_tx = mpsc::channel::<CodexRuntimeCommand>().0;
    let oversized_draft = "S".repeat(SESSION_IN_MEMORY_MESSAGE_MAX_BYTES + 64);
    let oversized_final = format!(
        "{}::canonical-final",
        "F".repeat(SESSION_IN_MEMORY_MESSAGE_MAX_BYTES + 64)
    );

    for event in [
        json!({
            "method": "turn/started",
            "params": {
                "threadId": "conversation-oversized",
                "turn": { "id": "turn-oversized" }
            }
        }),
        json!({
            "method": "item/agentMessage/delta",
            "params": {
                "threadId": "conversation-oversized",
                "turnId": "turn-oversized",
                "itemId": "msg-oversized-final",
                "delta": oversized_draft
            }
        }),
        json!({
            "method": "turn/completed",
            "params": {
                "threadId": "conversation-oversized",
                "turn": { "id": "turn-oversized", "error": null }
            }
        }),
    ] {
        handle_shared_codex_app_server_message(
            &event,
            &state,
            &runtime.runtime_id,
            &pending_requests,
            &runtime.sessions,
            &runtime.thread_sessions,
            &cmd_tx,
        )
        .unwrap();
    }

    let mut cleanup = cleanup_rx
        .try_recv()
        .expect("turn/completed should schedule a completed-turn cleanup");
    assert!(
        cleanup.window_pin.is_some(),
        "completed-turn cleanup must hold the resident window pin until it fires"
    );

    // Persist and run trim + post-file-change-grace candidate recheck BEFORE
    // the completed-turn cleanup fires: the oversized streamed reply must stay
    // resident at its original position with its original message ID.
    let original_msg_id = {
        let mut inner = state.inner.lock().unwrap();
        let idx = inner.find_session_index(&session_id).unwrap();
        inner.finish_body_sequence_commits();
        persist_state(state.persistence_path.as_ref(), &inner).unwrap();
        let watermark = inner.last_mutation_stamp;
        inner.trim_persisted_session_tails(watermark, std::slice::from_ref(&session_id));
        let past_file_change_grace = std::time::Instant::now() + Duration::from_secs(2);
        drop(inner.trim_cold_transcript_candidates_at(watermark, past_file_change_grace));

        let record = &inner.sessions[idx];
        assert_eq!(record.message_start_index, 0);
        assert_eq!(record.session.messages.len(), 1);
        record.session.messages[0].id().to_owned()
    };

    // Deliver the late canonical final update: it must succeed in place,
    // preserving message ID, position 0, and updating the body.
    handle_shared_codex_app_server_message(
        &json!({
            "method": "item/completed",
            "params": {
                "threadId": "conversation-oversized",
                "turnId": "turn-oversized",
                "item": {
                    "id": "msg-oversized-final",
                    "type": "agentMessage",
                    "text": oversized_final
                }
            }
        }),
        &state,
        &runtime.runtime_id,
        &pending_requests,
        &runtime.sessions,
        &runtime.thread_sessions,
        &cmd_tx,
    )
    .unwrap();

    {
        let mut inner = state.inner.lock().unwrap();
        let idx = inner.find_session_index(&session_id).unwrap();
        let record = &inner.sessions[idx];
        assert_eq!(record.message_start_index, 0);
        assert_eq!(record.session.messages.len(), 1);
        assert_eq!(record.session.messages[0].id(), original_msg_id);
        assert!(matches!(
            &record.session.messages[0],
            Message::Text { text, .. } if text.ends_with("::canonical-final")
        ));
        inner.finish_body_sequence_commits();
        persist_state(state.persistence_path.as_ref(), &inner).unwrap();
    }

    // Drain prior persist messages, then fire the completed-turn cleanup: the
    // pin drops, sends a Delta wake, and trimming now evicts back within budget
    // while paged history retains the canonical final body.
    while persist_rx.try_recv().is_ok() {}
    cleanup.due_at = std::time::Instant::now();
    let mut pending = vec![cleanup];
    assert!(run_due_shared_codex_completed_turn_cleanups(
        &Arc::downgrade(&runtime.sessions),
        &mut pending,
    ));
    assert!(pending.is_empty());
    assert!(
        matches!(persist_rx.try_recv(), Ok(PersistRequest::Delta)),
        "completed-turn cleanup must wake one persistence recheck when releasing its pin"
    );

    {
        let mut inner = state.inner.lock().unwrap();
        let idx = inner.find_session_index(&session_id).unwrap();
        let watermark = inner.last_mutation_stamp;
        let past_file_change_grace = std::time::Instant::now() + Duration::from_secs(2);
        drop(inner.trim_cold_transcript_candidates_at(watermark, past_file_change_grace));
        assert!(
            inner.sessions[idx].resident_message_bytes.total_bytes()
                <= SESSION_IN_MEMORY_MESSAGE_MAX_BYTES
        );
    }

    let history = state
        .get_session_history(&session_id, None, None, None, Some(0), true, 16)
        .unwrap();
    assert_eq!(history.messages.len(), 1);
    assert_eq!(history.messages[0].id(), original_msg_id);
    assert!(matches!(
        &history.messages[0],
        Message::Text { text, .. } if text.ends_with("::canonical-final")
    ));

    // A shrinking canonical replacement (oversized streamed draft replaced by
    // short final text) must release the old oversized String heap capacity so
    // retained allocation stays within the resident byte budget while keeping
    // the original message ID and global position.
    let shrink_draft = "D".repeat(SESSION_IN_MEMORY_MESSAGE_MAX_BYTES + 64);
    for event in [
        json!({
            "method": "turn/started",
            "params": {
                "threadId": "conversation-oversized",
                "turn": { "id": "turn-shrink" }
            }
        }),
        json!({
            "method": "item/agentMessage/delta",
            "params": {
                "threadId": "conversation-oversized",
                "turnId": "turn-shrink",
                "itemId": "msg-shrink-final",
                "delta": shrink_draft
            }
        }),
    ] {
        handle_shared_codex_app_server_message(
            &event,
            &state,
            &runtime.runtime_id,
            &pending_requests,
            &runtime.sessions,
            &runtime.thread_sessions,
            &cmd_tx,
        )
        .unwrap();
    }
    let (shrink_msg_id, shrink_global_pos) = {
        let inner = state.inner.lock().unwrap();
        let idx = inner.find_session_index(&session_id).unwrap();
        let record = &inner.sessions[idx];
        let local_idx = record.session.messages.len() - 1;
        let Message::Text { id, text, .. } = &record.session.messages[local_idx] else {
            panic!("expected streamed text message");
        };
        assert!(text.capacity() > SESSION_IN_MEMORY_MESSAGE_MAX_BYTES);
        (id.clone(), record.message_start_index + local_idx)
    };
    handle_shared_codex_app_server_message(
        &json!({
            "method": "item/completed",
            "params": {
                "threadId": "conversation-oversized",
                "turnId": "turn-shrink",
                "item": {
                    "id": "msg-shrink-final",
                    "type": "agentMessage",
                    "text": "short canonical final"
                }
            }
        }),
        &state,
        &runtime.runtime_id,
        &pending_requests,
        &runtime.sessions,
        &runtime.thread_sessions,
        &cmd_tx,
    )
    .unwrap();
    {
        let inner = state.inner.lock().unwrap();
        let idx = inner.find_session_index(&session_id).unwrap();
        let record = &inner.sessions[idx];
        let local_idx = record.session.messages.len() - 1;
        assert_eq!(record.message_start_index + local_idx, shrink_global_pos);
        let Message::Text { id, text, .. } = &record.session.messages[local_idx] else {
            panic!("expected replaced text message");
        };
        assert_eq!(id, &shrink_msg_id);
        assert_eq!(text, "short canonical final");
        assert!(
            text.capacity() < SESSION_IN_MEMORY_MESSAGE_MAX_BYTES,
            "shrinking replacement must release oversized draft heap capacity (got {})",
            text.capacity()
        );
        assert!(record.resident_message_bytes.total_bytes() <= SESSION_IN_MEMORY_MESSAGE_MAX_BYTES);
    }

    // Complete `turn-shrink` (now an ordinary <= 2 MiB local root): releasing
    // its owned completed-turn pin after persistence drains must NOT send an
    // unnecessary `PersistRequest::Delta` wake because no trim was deferred.
    handle_shared_codex_app_server_message(
        &json!({
            "method": "turn/completed",
            "params": {
                "threadId": "conversation-oversized",
                "turn": { "id": "turn-shrink", "error": null }
            }
        }),
        &state,
        &runtime.runtime_id,
        &pending_requests,
        &runtime.sessions,
        &runtime.thread_sessions,
        &cmd_tx,
    )
    .unwrap();
    let mut quiet_cleanup = cleanup_rx
        .try_recv()
        .expect("turn/completed should schedule cleanup for under-budget turn");
    {
        let mut inner = state.inner.lock().unwrap();
        inner.finish_body_sequence_commits();
        persist_state(state.persistence_path.as_ref(), &inner).unwrap();
        let watermark = inner.last_mutation_stamp;
        inner.trim_persisted_session_tails(watermark, std::slice::from_ref(&session_id));
        assert!(
            !inner.cold_transcripts.is_candidate(&session_id),
            "under-budget root must not be enrolled as a deferred trim candidate"
        );
    }
    while persist_rx.try_recv().is_ok() {}
    quiet_cleanup.due_at = std::time::Instant::now();
    let mut pending_quiet = vec![quiet_cleanup];
    assert!(run_due_shared_codex_completed_turn_cleanups(
        &Arc::downgrade(&runtime.sessions),
        &mut pending_quiet,
    ));
    assert!(pending_quiet.is_empty());
    assert!(
        persist_rx.try_recv().is_err(),
        "releasing a pin that protected an ordinary under-budget window must not queue an extra persistence pass"
    );
}

#[test]
fn boot_preserves_unrepaired_delegation_marker_for_write_safeguard_and_trims_after_repair() {
    let state = test_app_state();
    let parent_id = test_session_id(&state, Agent::Codex);
    let child_id = {
        let mut inner = state.inner.lock().unwrap();
        let child = inner
            .create_session(Agent::Codex, None, "/tmp".to_owned(), None, None)
            .session
            .id;
        let delegation_id = "delegation-marker-byte-budget";
        let dummy = DelegationRecord {
            original_project_id: None,
            project_basis_recorded: false,
            id: delegation_id.to_owned(),
            parent_session_id: parent_id.clone(),
            child_session_id: child.clone(),
            mode: DelegationMode::Reviewer,
            status: DelegationStatus::Running,
            title: "Marker child".to_owned(),
            prompt: "Review".to_owned(),
            cwd: "/tmp".to_owned(),
            agent: Agent::Codex,
            model: None,
            write_policy: DelegationWritePolicy::ReadOnly,
            created_at: stamp_now(),
            started_at: Some(stamp_now()),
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
        };
        let marker_prompt = build_delegation_prompt(&dummy);
        let idx = inner.find_session_index(&child).unwrap();
        let rec = inner.session_mut_by_index(idx).unwrap();
        push_message_on_record(
            rec,
            Message::Text {
                attachments: Vec::new(),
                id: "marker-msg-0".to_owned(),
                timestamp: stamp_now(),
                author: Author::You,
                text: marker_prompt,
                expanded_text: None,
                source: None,
            },
        );
        push_message_on_record(
            rec,
            command_message(
                "marker-oversized",
                "M".repeat(SESSION_IN_MEMORY_MESSAGE_MAX_BYTES + 64),
                CommandStatus::Success,
            ),
        );
        push_message_on_record(rec, text_message("marker-tail", "small-tail"));
        // Orphaned marker-only child: no parent_delegation_id and no delegation row.
        rec.session.parent_delegation_id = None;
        rec.session.status = SessionStatus::Idle;
        inner.finish_body_sequence_commits();
        persist_state(state.persistence_path.as_ref(), &inner).unwrap();
        child
    };

    // Reopen with deferred delegation inventory: boot must keep `messages[0]`
    // resident so marker-based child-link repair restores `parent_delegation_id`
    // and keeps writes denied by the missing-delegation safeguard.
    let (reopened_inner, _) = load_state_from_sqlite_with_timings(
        state.persistence_path.as_ref(),
        true,
        &mut BootStateLoadTimings::new(false),
    )
    .unwrap();
    let reopened_inner = reopened_inner.unwrap();
    let idx = reopened_inner.find_session_index(&child_id).unwrap();
    assert_eq!(
        reopened_inner.sessions[idx].message_start_index, 0,
        "boot byte eviction must preserve an unrepaired delegation bootstrap marker at messages[0]"
    );
    assert_eq!(
        reopened_inner.sessions[idx].session.messages[0].id(),
        "marker-msg-0"
    );

    let mut reopened = state.clone();
    let (persist_tx, _persist_rx) = mpsc::channel::<PersistRequest>();
    reopened.persist_tx = persist_tx;
    *reopened.inner.lock().unwrap() = reopened_inner;
    reopened.load_delegation_inventory_after_listen().unwrap();

    {
        let mut inner = reopened.inner.lock().unwrap();
        let idx = inner.find_session_index(&child_id).unwrap();
        assert_eq!(
            inner.sessions[idx].session.parent_delegation_id.as_deref(),
            Some("delegation-marker-byte-budget"),
            "deferred inventory repair must restore parent_delegation_id from the preserved marker"
        );
        assert!(
            crate::delegations::read_only_session_delegation_block_locked(&inner, Some(&child_id))
                .is_some(),
            "missing-delegation write safeguard must stay active after byte-budgeted restart"
        );
        // Once persisted, normal byte eviction trims the oversized prefix while
        // keeping `parent_delegation_id` and write denial intact.
        inner.finish_body_sequence_commits();
        persist_state(reopened.persistence_path.as_ref(), &inner).unwrap();
        let watermark = inner.last_mutation_stamp;
        inner.trim_persisted_session_tails(watermark, std::slice::from_ref(&child_id));
        assert!(
            inner.sessions[idx].resident_message_bytes.total_bytes()
                <= SESSION_IN_MEMORY_MESSAGE_MAX_BYTES
        );
        assert!(
            crate::delegations::read_only_session_delegation_block_locked(&inner, Some(&child_id))
                .is_some(),
            "write safeguard must remain active after post-repair byte eviction"
        );
    }
}

#[test]
fn deferred_inventory_enrolls_installed_oversized_child_window_for_byte_eviction() {
    let state = test_app_state();
    let child_id = {
        let mut inner = state.inner.lock().unwrap();
        let child = inner
            .create_session(Agent::Codex, None, "/tmp".to_owned(), None, None)
            .session
            .id;
        let idx = inner.find_session_index(&child).unwrap();
        let rec = inner.session_mut_by_index(idx).unwrap();
        // Valid saved parent_delegation_id with no delegation row in SQLite,
        // and a single newest message exceeding 2 MiB so boot leaves its
        // resident byte window empty.
        rec.session.parent_delegation_id = Some("delegation-absent-row".to_owned());
        rec.session.status = SessionStatus::Idle;
        push_message_on_record(
            rec,
            command_message(
                "only-oversized",
                "Z".repeat(SESSION_IN_MEMORY_MESSAGE_MAX_BYTES + 64),
                CommandStatus::Success,
            ),
        );
        inner.finish_body_sequence_commits();
        persist_state(state.persistence_path.as_ref(), &inner).unwrap();
        child
    };

    let (reopened_inner, _) = load_state_from_sqlite_with_timings(
        state.persistence_path.as_ref(),
        true,
        &mut BootStateLoadTimings::new(false),
    )
    .unwrap();
    let reopened_inner = reopened_inner.unwrap();
    let idx = reopened_inner.find_session_index(&child_id).unwrap();
    assert!(
        reopened_inner.sessions[idx].session.messages.is_empty(),
        "newest message alone > 2 MiB must boot with an empty resident byte window"
    );
    assert!(
        !reopened_inner.cold_transcripts.is_candidate(&child_id),
        "empty-window child starts absent from boot candidate sets"
    );

    let mut reopened = state.clone();
    let (persist_tx, persist_rx) = mpsc::channel::<PersistRequest>();
    reopened.persist_tx = persist_tx;
    *reopened.inner.lock().unwrap() = reopened_inner;
    while persist_rx.try_recv().is_ok() {}

    reopened.load_delegation_inventory_after_listen().unwrap();

    assert!(
        matches!(persist_rx.try_recv(), Ok(PersistRequest::Delta)),
        "deferred inventory installing an over-budget window must wake a persistence recheck"
    );
    {
        let mut inner = reopened.inner.lock().unwrap();
        assert!(
            inner.cold_transcripts.is_candidate(&child_id),
            "installed over-budget window must be enrolled in cold_transcripts.candidates"
        );
        let watermark = inner.last_mutation_stamp;
        drop(inner.trim_cold_transcript_candidates(watermark));
        let idx = inner.find_session_index(&child_id).unwrap();
        assert!(
            inner.sessions[idx].resident_message_bytes.total_bytes()
                <= SESSION_IN_MEMORY_MESSAGE_MAX_BYTES,
            "post-publication candidate trim must evict the installed oversized window back within budget"
        );
        assert!(!inner.cold_transcripts.is_candidate(&child_id));
    }
}
