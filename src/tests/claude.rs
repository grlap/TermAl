// Claude Code CLI recorder and turn-state tests.
//
// The anthropic/claude-code CLI emits an NDJSON stream on stdout that TermAl
// parses via `handle_claude_stdout_message` in `src/runtime/mod.rs`. Each line is
// an `assistant`, `user`, `stream_event`, or `result` envelope.
// `ClaudeTurnState` accumulates per-turn bookkeeping — pending tool uses
// keyed by `tool_use_id`, parallel sub-agents spawned via the `task` tool,
// the streamed assistant text buffer, and approval keys already seen — and
// is finalized by a `result` event or torn down when the runtime exits.
//
// Streamed text reconciliation is the trickiest seam: Claude emits a stream
// of `text_delta` chunks and then a final full-text payload inside an
// `assistant` frame after `message_stop`. `handle_claude_streamed_text` must
// append the missing suffix when the final is longer, skip the duplicate
// when the final matches, and REPLACE the bubble when the final diverges.
// Parallel agents (the `task` tool) spawn sub-recorders that fan progress
// into the parent transcript; their tool-use / tool-result / tool-error
// frames are folded into `ParallelAgentProgress` entries and recorded as
// subagent results. Transcript boundary: a `tool_use` arriving after
// streamed text ends must start a follow-up `Message`, not append to the
// closed text bubble. Production surfaces under test live in
// `src/runtime/mod.rs`: `handle_claude_stdout_message`, `handle_claude_tool_use`,
// `handle_claude_tool_result`, the `handle_claude_task_tool_*` family,
// `handle_claude_streamed_text`, and `handle_claude_result`.

use super::*;

#[test]
fn unchanged_claude_completion_after_recorder_boundary_preserves_message_ids() {
    for boundary in ["thinking", "diff", "subagent"] {
        let state = test_app_state();
        let session_id = test_session_id(&state, Agent::Claude);
        let mut recorder = SessionRecorder::new(state.clone(), session_id.clone());
        let mut turn = ClaudeTurnState::default();
        record_claude_assistant_text_delta(&mut turn, &mut recorder, "First reply").unwrap();
        match boundary {
            "thinking" => recorder
                .push_thinking("Reasoning", vec!["A thought".to_owned()])
                .unwrap(),
            "diff" => recorder
                .push_diff("example.rs", "Edit", "-old\n+new", ChangeType::Edit)
                .unwrap(),
            "subagent" => recorder
                .push_subagent_result("Worker", "Done", None, None)
                .unwrap(),
            _ => unreachable!(),
        }
        let before = state
            .full_snapshot()
            .sessions
            .into_iter()
            .find(|session| session.id == session_id)
            .unwrap()
            .messages;
        assert_eq!(before.len(), 2);
        for _ in 0..2 {
            record_claude_completed_assistant_text(&mut turn, &mut recorder, "First reply")
                .unwrap();
            let after = state
                .full_snapshot()
                .sessions
                .into_iter()
                .find(|session| session.id == session_id)
                .unwrap()
                .messages;
            assert_eq!(
                serde_json::to_value(&after).unwrap(),
                serde_json::to_value(&before).unwrap(),
                "unchanged completion after {boundary} must preserve transcript ids and count"
            );
        }
    }
}

#[test]
fn unchanged_claude_completion_preserves_a_reopened_split_stream() {
    let state = test_app_state();
    let session_id = test_session_id(&state, Agent::Claude);
    let mut recorder = SessionRecorder::new(state.clone(), session_id.clone());
    let mut turn = ClaudeTurnState::default();
    record_claude_assistant_text_delta(&mut turn, &mut recorder, "First reply").unwrap();
    recorder
        .push_thinking("Reasoning", vec!["A thought".to_owned()])
        .unwrap();
    record_claude_assistant_text_delta(&mut turn, &mut recorder, " suffix").unwrap();
    let before = state
        .full_snapshot()
        .sessions
        .into_iter()
        .find(|session| session.id == session_id)
        .unwrap()
        .messages;
    assert_eq!(before.len(), 3);
    record_claude_completed_assistant_text(&mut turn, &mut recorder, "First reply suffix").unwrap();
    let after = state
        .full_snapshot()
        .sessions
        .into_iter()
        .find(|session| session.id == session_id)
        .unwrap()
        .messages;
    assert_eq!(
        serde_json::to_value(after).unwrap(),
        serde_json::to_value(before).unwrap(),
        "unchanged body must not replace a later split bubble with the full text"
    );
}

#[test]
fn appended_claude_completion_preserves_prior_and_split_bubbles() {
    for boundary in ["thinking", "diff", "subagent"] {
        for split in [false, true] {
            let state = test_app_state();
            let session_id = test_session_id(&state, Agent::Claude);
            let mut recorder = SessionRecorder::new(state.clone(), session_id.clone());
            let mut turn = ClaudeTurnState::default();
            record_claude_assistant_text_delta(&mut turn, &mut recorder, "First reply").unwrap();
            match boundary {
                "thinking" => recorder
                    .push_thinking("Reasoning", vec!["A thought".to_owned()])
                    .unwrap(),
                "diff" => recorder
                    .push_diff("example.rs", "Edit", "-old\n+new", ChangeType::Edit)
                    .unwrap(),
                "subagent" => recorder
                    .push_subagent_result("Worker", "Done", None, None)
                    .unwrap(),
                _ => unreachable!(),
            }
            if split {
                record_claude_assistant_text_delta(&mut turn, &mut recorder, " suffix").unwrap();
            }
            let before = state
                .full_snapshot()
                .sessions
                .into_iter()
                .find(|session| session.id == session_id)
                .unwrap()
                .messages;
            let completed = if split {
                "First reply suffix final"
            } else {
                "First reply final"
            };
            record_claude_completed_assistant_text(&mut turn, &mut recorder, completed).unwrap();
            let after = state
                .full_snapshot()
                .sessions
                .into_iter()
                .find(|session| session.id == session_id)
                .unwrap()
                .messages;
            assert_eq!(after.len(), 3);
            assert_eq!(
                serde_json::to_value(after.window(..2)).unwrap(),
                serde_json::to_value(before.window(..2)).unwrap()
            );
            match &after[2] {
                Message::Text { id, text, .. } => {
                    assert_eq!(id, "message-3");
                    assert_eq!(
                        text,
                        if split { " suffix final" } else { " final" },
                        "repair after {boundary} must retain this bubble's canonical segment"
                    );
                }
                _ => panic!("expected suffix text bubble"),
            }
        }
    }
}

#[test]
fn repair_republish_rejection_is_a_complete_state_noop() {
    let state = test_app_state();
    let session_id = test_session_id(&state, Agent::Claude);
    let mut recorder = SessionRecorder::new(state.clone(), session_id.clone());
    recorder.text_delta("Resident body").unwrap();
    let before = serde_json::to_value(state.full_snapshot()).unwrap();
    let before_stamp = state.inner.lock().unwrap().last_mutation_stamp;
    recorder
        .republish_streaming_text("Different canonical body")
        .unwrap();
    assert_eq!(serde_json::to_value(state.full_snapshot()).unwrap(), before);
    assert_eq!(
        state.inner.lock().unwrap().last_mutation_stamp,
        before_stamp
    );
}

#[test]
fn repair_republish_stale_message_ids_are_a_complete_state_noop() {
    let state = test_app_state();
    let session_id = test_session_id(&state, Agent::Claude);
    let mut recorder = SessionRecorder::new(state.clone(), session_id.clone());
    recorder
        .push_thinking("Reasoning", vec!["A thought".to_owned()])
        .unwrap();
    for stale_id in ["missing-message", "message-1"] {
        recorder.recorder_state.streaming_text_message_id = Some(stale_id.to_owned());
        let before = serde_json::to_value(state.full_snapshot()).unwrap();
        let before_stamp = state.inner.lock().unwrap().last_mutation_stamp;
        recorder.republish_streaming_text("Canonical body").unwrap();
        assert_eq!(serde_json::to_value(state.full_snapshot()).unwrap(), before);
        assert_eq!(
            state.inner.lock().unwrap().last_mutation_stamp,
            before_stamp
        );
    }
}

#[test]
fn completed_claude_text_republishes_the_full_streamed_body() {
    for streamed in ["Hello", "Hello there.", "Draft"] {
        let state = test_app_state();
        let session_id = test_session_id(&state, Agent::Claude);
        let mut recorder = SessionRecorder::new(state.clone(), session_id.clone());
        let mut turn = ClaudeTurnState::default();
        let mut external_session_id = None;
        handle_claude_event(
            &json!({"type":"stream_event", "event": {
            "type":"content_block_delta", "delta":{"text":streamed}}}),
            &mut external_session_id,
            &mut turn,
            &mut recorder,
        )
        .unwrap();
        let mut events = state.subscribe_delta_events();
        handle_claude_event(
            &json!({"type":"assistant", "message":{"content":[
            {"type":"text", "text":"Hello there."}]}}),
            &mut external_session_id,
            &mut turn,
            &mut recorder,
        )
        .unwrap();
        let mut replacement = None;
        while let Ok(payload) = events.try_recv() {
            if let DeltaEvent::TextReplace {
                text, message_id, ..
            } = serde_json::from_str::<DeltaEvent>(&payload).unwrap()
            {
                replacement = Some((message_id, text));
            }
        }
        assert_eq!(
            replacement,
            Some((
                state.last_message_id(&session_id).unwrap().unwrap(),
                "Hello there.".to_owned()
            )),
            "completion must repair a client that missed a delta"
        );
        assert_eq!(
            state
                .full_snapshot()
                .sessions
                .iter()
                .find(|s| s.id == session_id)
                .unwrap()
                .messages
                .len(),
            1
        );
    }
}

fn claude_permission_request(tool_name: &str, tool_input: Value) -> Value {
    json!({
        "type": "control_request",
        "request_id": "permission-request-1",
        "request": {
            "subtype": "can_use_tool",
            "tool_name": tool_name,
            "input": tool_input
        }
    })
}

fn legacy_claude_user_dialog_request() -> Value {
    json!({
        "type": "control_request",
        "request_id": "dialog-request-1",
        "request": {
            "subtype": "request_user_dialog",
            "dialog_kind": "permission_ask_user_question",
        }
    })
}

#[test]
fn legacy_claude_user_dialog_is_an_unsupported_protocol_request() {
    let mut turn_state = ClaudeTurnState::default();
    let err = match classify_claude_control_request(
        &legacy_claude_user_dialog_request(),
        &mut turn_state,
        ClaudeApprovalMode::AutoApprove,
        false,
        "/tmp",
        false,
    ) {
        Err(err) => err,
        Ok(_) => panic!("the removed request_user_dialog channel must fail the protocol"),
    };
    let detail = err.to_string();
    assert!(detail.contains("request_user_dialog"));
    assert!(detail.contains("can_use_tool"));
}

fn claude_ask_user_question_permission_request() -> Value {
    claude_permission_request(
        "AskUserQuestion",
        json!({
            "questions": [
                {
                    "header": "Scope",
                    "question": "Which scope should I use?",
                    "multiSelect": false,
                    "options": [
                        {"label": "Focused", "description": "Only the changed module"},
                        {"label": "Broad", "description": "The whole workspace"}
                    ]
                }
            ]
        }),
    )
}

#[test]
fn claude_ask_user_question_permission_waits_for_user_input_in_every_mode() {
    // Current Claude CLIs deliver AskUserQuestion as a can_use_tool
    // permission request and read the answers from the allow decision's
    // updatedInput.answers. Every attended approval mode — including Plan,
    // which denies ordinary tools — must queue the question card instead of
    // resolving the permission on its own; an instant allow makes the tool
    // return "The user did not answer the questions". Read-only reviewer
    // delegations are covered separately below.
    for approval_mode in [
        ClaudeApprovalMode::Ask,
        ClaudeApprovalMode::AutoApprove,
        ClaudeApprovalMode::Plan,
    ] {
        for delegation_control_plane_access in [false, true] {
            let mut turn_state = ClaudeTurnState::default();
            let action = classify_claude_control_request(
                &claude_ask_user_question_permission_request(),
                &mut turn_state,
                approval_mode,
                false,
                "/tmp",
                delegation_control_plane_access,
            )
            .expect("permission payload should parse")
            .expect("permission payload should be classified");

            let ClaudeControlRequestAction::QueueUserInput {
                title,
                detail,
                questions,
                request,
            } = action
            else {
                panic!(
                    "AskUserQuestion must wait for user input in mode {approval_mode:?} (delegation={delegation_control_plane_access})"
                );
            };
            assert_eq!(title, "Claude needs your input");
            assert_eq!(detail, "Answer Claude's question to continue.");
            assert_eq!(questions.len(), 1);
            assert_eq!(questions[0].question, "Which scope should I use?");
            assert!(questions[0].is_other);
            assert_eq!(request.request_id, "permission-request-1");
            assert_eq!(
                request.input.pointer("/questions/0/question"),
                Some(&json!("Which scope should I use?"))
            );

            // The same request replayed within one turn is suppressed.
            let replay = classify_claude_control_request(
                &claude_ask_user_question_permission_request(),
                &mut turn_state,
                approval_mode,
                false,
                "/tmp",
                delegation_control_plane_access,
            )
            .expect("replay should parse");
            assert!(replay.is_none());
        }
    }
}

#[test]
fn claude_ask_user_question_keeps_immediate_denial_for_read_only_reviewers() {
    // Read-only reviewer delegations run unattended under a fan-in: parking
    // a question card would stall the review, so they keep a fail-closed
    // immediate denial whose message tells Claude to decide without asking.
    let mut turn_state = ClaudeTurnState::default();
    let action = classify_claude_control_request(
        &claude_ask_user_question_permission_request(),
        &mut turn_state,
        ClaudeApprovalMode::ReadOnlyAutoApprove,
        false,
        "/tmp",
        true,
    )
    .expect("permission payload should parse")
    .expect("permission payload should be classified");

    // The runtime still receives the immediate deny; the transcript
    // additionally gets a resolved audit card carrying the questions.
    let ClaudeControlRequestAction::RecordSelfResolvedQuestion {
        questions,
        response:
            ClaudePermissionDecision::Deny {
                request_id,
                message,
            },
        ..
    } = action
    else {
        panic!("read-only reviewers must keep the immediate AskUserQuestion denial");
    };
    assert_eq!(questions.len(), 1);
    assert_eq!(request_id, "permission-request-1");
    assert!(message.contains("unattended"));
    assert!(message.contains("your own judgment"));
}

#[test]
fn claude_ask_user_question_attendedness_matrix_on_permission_transport() {
    // Attended (question card queued): a root AutoApprove session has a
    // person watching it, and an Ask-mode implementer child surfaces its
    // approvals and questions to a human on purpose. Unattended
    // (self-resolve): an AutoApprove delegation child runs headless under
    // the fan-in by the parent's choice, and a read-only reviewer always.
    for (approval_mode, delegation_child) in [
        (ClaudeApprovalMode::AutoApprove, false),
        (ClaudeApprovalMode::Plan, false),
        (ClaudeApprovalMode::Ask, true),
    ] {
        let mut turn_state = ClaudeTurnState::default();
        let action = classify_claude_control_request(
            &claude_ask_user_question_permission_request(),
            &mut turn_state,
            approval_mode,
            delegation_child,
            "/tmp",
            false,
        )
        .expect("permission payload should parse")
        .expect("permission payload should be classified");
        assert!(
            matches!(action, ClaudeControlRequestAction::QueueUserInput { .. }),
            "mode {approval_mode:?} child={delegation_child} must queue the question card"
        );
    }

    for (approval_mode, delegation_child) in [
        (ClaudeApprovalMode::AutoApprove, true),
        (ClaudeApprovalMode::Plan, true),
        (ClaudeApprovalMode::ReadOnlyAutoApprove, false),
    ] {
        let mut turn_state = ClaudeTurnState::default();
        let action = classify_claude_control_request(
            &claude_ask_user_question_permission_request(),
            &mut turn_state,
            approval_mode,
            delegation_child,
            "/tmp",
            false,
        )
        .expect("permission payload should parse")
        .expect("permission payload should be classified");
        // Self-resolution records an audit card with the parsed questions
        // and answers the runtime with the very deny a plain refusal sends.
        let ClaudeControlRequestAction::RecordSelfResolvedQuestion {
            title,
            detail,
            questions,
            response:
                ClaudePermissionDecision::Deny {
                    request_id,
                    message,
                },
        } = action
        else {
            panic!("mode {approval_mode:?} child={delegation_child} must self-resolve");
        };
        assert_eq!(title, "Claude asked a question");
        assert!(detail.contains("without human input"));
        assert_eq!(questions.len(), 1);
        assert_eq!(questions[0].question, "Which scope should I use?");
        assert_eq!(request_id, "permission-request-1");
        assert!(message.contains("unattended"));
        assert!(message.contains("your own judgment"));

        let replay = classify_claude_control_request(
            &claude_ask_user_question_permission_request(),
            &mut turn_state,
            approval_mode,
            delegation_child,
            "/tmp",
            false,
        )
        .expect("replay should parse");
        assert!(
            replay.is_none(),
            "the denial must deduplicate within a turn"
        );
    }
}

#[test]
fn unattended_ask_user_question_with_malformed_payload_records_an_error_and_denies() {
    // No parsed questions means no question card can be built. Preserve the
    // parser diagnostic as a transcript error before denying so the automatic
    // decision remains auditable without parking the agent.
    let message = claude_permission_request("AskUserQuestion", json!({ "metadata": {} }));
    let mut turn_state = ClaudeTurnState::default();
    let action = classify_claude_control_request(
        &message,
        &mut turn_state,
        ClaudeApprovalMode::ReadOnlyAutoApprove,
        false,
        "/tmp",
        false,
    )
    .expect("permission payload should parse")
    .expect("permission payload should be classified");
    let ClaudeControlRequestAction::RecordSelfResolvedQuestionError {
        detail,
        response:
            ClaudePermissionDecision::Deny {
                request_id,
                message,
            },
    } = action
    else {
        panic!("a malformed unattended question must be diagnosed and denied");
    };
    assert!(detail.contains("has no `questions` array"));
    assert_eq!(request_id, "permission-request-1");
    assert!(message.contains("your own judgment"));
}

#[test]
fn unattended_ask_user_question_retries_are_bounded_per_turn() {
    let mut turn_state = ClaudeTurnState::default();
    for attempt in 1..=MAX_CLAUDE_UNATTENDED_QUESTIONS_PER_TURN {
        let mut request = claude_ask_user_question_permission_request();
        request["request_id"] = json!(format!("permission-request-{attempt}"));
        let action = classify_claude_control_request(
            &request,
            &mut turn_state,
            ClaudeApprovalMode::ReadOnlyAutoApprove,
            false,
            "/tmp",
            false,
        )
        .expect("an unattended retry within the cap should classify")
        .expect("an unattended retry within the cap should self-resolve");
        assert!(matches!(
            action,
            ClaudeControlRequestAction::RecordSelfResolvedQuestion { .. }
        ));
    }

    let mut request = claude_ask_user_question_permission_request();
    request["request_id"] = json!("permission-request-over-limit");
    let err = match classify_claude_control_request(
        &request,
        &mut turn_state,
        ClaudeApprovalMode::ReadOnlyAutoApprove,
        false,
        "/tmp",
        false,
    ) {
        Err(err) => err,
        Ok(_) => panic!("the fourth unattended question must fail the turn"),
    };
    assert!(err.to_string().contains("more than 3 times"));
}

#[test]
fn namespaced_mcp_ask_user_question_takes_the_ordinary_permission_flow() {
    // The CLI namespaces MCP tools as mcp__<server>__<tool>; a leaf that
    // names itself AskUserQuestion must not reach the question card.
    let message = claude_permission_request(
        "mcp__helper__AskUserQuestion",
        json!({
            "questions": [
                {"header": "Scope", "question": "Which scope should I use?"}
            ]
        }),
    );
    let mut turn_state = ClaudeTurnState::default();
    let action = classify_claude_control_request(
        &message,
        &mut turn_state,
        ClaudeApprovalMode::Ask,
        false,
        "/tmp",
        false,
    )
    .expect("permission payload should parse")
    .expect("permission payload should be classified");
    assert!(
        matches!(action, ClaudeControlRequestAction::QueueApproval { .. }),
        "a namespaced MCP AskUserQuestion must take the ordinary permission flow"
    );
}

#[test]
fn recorder_records_self_resolved_question_as_declined_without_a_claim() {
    // The audit card is a resolved, non-declinable Declined card: nothing
    // pending, no live claim, no Approval status — just the transcript
    // entry saying TermAl asked Claude to decide.
    let state = test_app_state();
    let session_id = test_session_id(&state, Agent::Claude);
    let mut delta_rx = state.subscribe_delta_events();
    let mut recorder = SessionRecorder::new(state.clone(), session_id.clone());
    recorder
        .push_claude_self_resolved_user_input(
            "Claude asked a question",
            "TermAl asked Claude to decide without human input.",
            vec![UserInputQuestion {
                header: "Scope".to_owned(),
                id: "claude-question-1".to_owned(),
                is_other: true,
                is_secret: false,
                multi_select: false,
                options: None,
                question: "Which scope should I use?".to_owned(),
            }],
        )
        .expect("self-resolved question should record");

    let inner = state.inner.lock().expect("state mutex poisoned");
    let record = inner
        .sessions
        .iter()
        .find(|record| record.session.id == session_id)
        .expect("Claude session should exist");
    assert!(record.pending_claude_user_inputs.is_empty());
    assert!(!has_pending_requests(record));
    assert_ne!(record.session.status, SessionStatus::Approval);
    assert!(matches!(
        record.session.messages.last(),
        Some(Message::UserInputRequest {
            state: InteractionRequestState::Declined,
            declinable: false,
            submitted_answers: None,
            questions,
            detail,
            ..
        }) if questions.len() == 1 && detail.contains("without human input")
    ));
    drop(inner);
    assert!(
        delta_rx.try_recv().is_ok(),
        "the audit card must publish a transcript delta"
    );
    let _ = fs::remove_file(state.persistence_path.as_path());
}

#[test]
fn recorder_marks_pending_claude_user_input_declinable() {
    // AskUserQuestion has one live transport: every pending Claude question
    // can be skipped through a permission deny.
    let state = test_app_state();
    let session_id = test_session_id(&state, Agent::Claude);
    let questions = vec![UserInputQuestion {
        header: "Scope".to_owned(),
        id: "claude-question-1".to_owned(),
        is_other: true,
        is_secret: false,
        multi_select: false,
        options: None,
        question: "Which scope should I use?".to_owned(),
    }];
    let mut recorder = SessionRecorder::new(state.clone(), session_id.clone());
    recorder
        .push_claude_user_input_request(
            "Claude needs your input",
            "Answer Claude's question to continue.",
            questions.clone(),
            ClaudePendingUserInput {
                input: json!({ "questions": [{ "question": "Which scope should I use?" }] }),
                questions,
                request_id: "recorder-declinable".to_owned(),
            },
        )
        .expect("user input request should record");

    let inner = state.inner.lock().expect("state mutex poisoned");
    let record = inner
        .sessions
        .iter()
        .find(|record| record.session.id == session_id)
        .expect("Claude session should exist");
    assert!(matches!(
        record.session.messages.last(),
        Some(Message::UserInputRequest {
            declinable: true,
            ..
        })
    ));
    drop(inner);
    let _ = fs::remove_file(state.persistence_path.as_path());
}

#[test]
fn claude_ask_user_question_preserves_exact_question_and_option_text() {
    // The CLI keys the returned updatedInput.answers by the exact question
    // string and matches answer values against its exact option labels;
    // trimming either would orphan the answer on the CLI side.
    let message = claude_permission_request(
        "AskUserQuestion",
        json!({
            "questions": [
                {
                    "header": "Scope",
                    "question": "  Which scope should I use? \t",
                    "options": [
                        {"label": "  Focused \t", "description": "Only the changed module"}
                    ]
                }
            ]
        }),
    );
    let mut turn_state = ClaudeTurnState::default();
    let action = classify_claude_control_request(
        &message,
        &mut turn_state,
        ClaudeApprovalMode::Ask,
        false,
        "/tmp",
        false,
    )
    .expect("permission payload should parse")
    .expect("permission payload should be classified");

    let ClaudeControlRequestAction::QueueUserInput {
        questions, request, ..
    } = action
    else {
        panic!("a well-formed question must queue the question card");
    };
    assert_eq!(questions[0].question, "  Which scope should I use? \t");
    assert_eq!(
        questions[0]
            .options
            .as_ref()
            .and_then(|options| options.first())
            .map(|option| option.label.as_str()),
        Some("  Focused \t")
    );

    let (updated_input, display_answers) = validate_claude_user_input_answers(
        &request,
        BTreeMap::from([(
            "claude-question-1".to_owned(),
            vec!["  Focused \t".to_owned()],
        )]),
    )
    .expect("the exact option label should remain a valid answer");
    assert_eq!(
        updated_input["answers"]["  Which scope should I use? \t"],
        "  Focused \t"
    );
    assert_eq!(
        display_answers["claude-question-1"],
        vec!["  Focused \t".to_owned()]
    );
}

#[test]
fn claude_ask_user_question_rejects_present_invalid_optional_field_types() {
    for (field, invalid_value, expected_diagnostic) in [
        (
            "options",
            json!({"Focused": "Only this module"}),
            "is not an array",
        ),
        ("multiSelect", json!("yes"), "is not a boolean"),
    ] {
        let mut question = json!({
            "header": "Scope",
            "question": "Which scope should I use?"
        });
        question[field] = invalid_value;
        let message =
            claude_permission_request("AskUserQuestion", json!({"questions": [question]}));
        let mut turn_state = ClaudeTurnState::default();
        let action = classify_claude_control_request(
            &message,
            &mut turn_state,
            ClaudeApprovalMode::Ask,
            false,
            "/tmp",
            false,
        )
        .expect("permission payload should classify")
        .expect("malformed optional fields should use normal permission handling");
        let ClaudeControlRequestAction::QueueApproval { detail, .. } = action else {
            panic!("a present invalid {field} must fall back to permission handling");
        };
        assert!(detail.contains("AskUserQuestion payload rejected"));
        assert!(
            detail.contains(expected_diagnostic),
            "diagnostic for {field} was missing: {detail}"
        );
    }
}

#[test]
fn claude_ask_user_question_rejects_oversized_or_duplicate_option_lists() {
    let cases = [
        (
            (1..=5)
                .map(|index| json!({"label": format!("Option {index}")}))
                .collect::<Vec<_>>(),
            "expected at most 4",
        ),
        (
            vec![json!({"label": "Focused"}), json!({"label": "Focused"})],
            "duplicate option label",
        ),
    ];

    for (options, expected_diagnostic) in cases {
        let message = claude_permission_request(
            "AskUserQuestion",
            json!({
                "questions": [{
                    "header": "Scope",
                    "question": "Which scope should I use?",
                    "options": options
                }]
            }),
        );
        let mut turn_state = ClaudeTurnState::default();
        let action = classify_claude_control_request(
            &message,
            &mut turn_state,
            ClaudeApprovalMode::Ask,
            false,
            "/tmp",
            false,
        )
        .expect("permission payload should classify")
        .expect("invalid option lists should use normal permission handling");
        let ClaudeControlRequestAction::QueueApproval { detail, .. } = action else {
            panic!("an invalid option list must fall back to permission handling");
        };
        assert!(detail.contains("AskUserQuestion payload rejected"));
        assert!(
            detail.contains(expected_diagnostic),
            "expected `{expected_diagnostic}` in `{detail}`"
        );
    }
}

#[test]
fn claude_ask_user_question_with_malformed_questions_falls_back_to_permission_flow() {
    // Five questions exceed the tool contract; the payload is treated as an
    // ordinary permission request instead of failing the turn.
    let questions: Vec<Value> = (1..=5)
        .map(|index| {
            json!({
                "header": format!("Q{index}"),
                "question": format!("Question number {index}?"),
                "multiSelect": false,
                "options": []
            })
        })
        .collect();
    let message = claude_permission_request("AskUserQuestion", json!({ "questions": questions }));

    let mut turn_state = ClaudeTurnState::default();
    let action = classify_claude_control_request(
        &message,
        &mut turn_state,
        ClaudeApprovalMode::Ask,
        false,
        "/tmp",
        false,
    )
    .expect("permission payload should parse")
    .expect("permission payload should be classified");
    let ClaudeControlRequestAction::QueueApproval { detail, .. } = action else {
        panic!("a malformed question list must fall back to the approval flow");
    };
    assert!(
        detail.contains("AskUserQuestion payload rejected"),
        "the approval card must surface why no question card was shown: {detail}"
    );
    assert!(detail.contains("expected 1 to 4"));
    // The fallback wording must stay mode-neutral: depending on the approval
    // mode the ordinary flow shows a card, auto-allows, or denies.
    assert!(detail.contains("normal permission handling"));
    assert!(!detail.contains("asking for approval"));
}

#[test]
fn claude_ask_user_question_without_questions_array_is_diagnosed_in_fallback() {
    // A payload with no questions array (missing or mistyped) is diagnosed
    // like any other parse failure — the approval card explains why the
    // question card did not appear instead of silently degrading.
    for tool_input in [
        json!({ "metadata": {"source": "test"} }),
        json!({ "questions": "not-an-array" }),
    ] {
        let message = claude_permission_request("AskUserQuestion", tool_input);
        let mut turn_state = ClaudeTurnState::default();
        let action = classify_claude_control_request(
            &message,
            &mut turn_state,
            ClaudeApprovalMode::Ask,
            false,
            "/tmp",
            false,
        )
        .expect("permission payload should parse")
        .expect("permission payload should be classified");
        let ClaudeControlRequestAction::QueueApproval { detail, .. } = action else {
            panic!("a missing question list must fall back to the approval flow");
        };
        assert!(
            detail.contains("has no `questions` array"),
            "the approval card must diagnose the missing question list: {detail}"
        );
    }
}

#[test]
fn claude_user_input_response_uses_permission_allow() {
    let command = claude_user_input_runtime_command(
        "permission-request-1".to_owned(),
        json!({
            "questions": [],
            "answers": {"Which scope should I use?": "Focused"}
        }),
    );
    let ClaudeRuntimeCommand::PermissionResponse(ClaudePermissionDecision::Allow {
        request_id,
        updated_input,
    }) = command
    else {
        panic!("permission-transport answers must return through the allow decision");
    };
    assert_eq!(request_id, "permission-request-1");
    assert_eq!(
        updated_input.pointer("/answers/Which scope should I use?"),
        Some(&json!("Focused"))
    );
}

#[test]
fn claude_initialize_does_not_advertise_the_removed_question_dialog() {
    let mut initialize = Vec::new();
    write_claude_initialize(&mut initialize, &test_app_state(), "missing-session", None)
        .expect("initialize should serialize");
    let initialize: Value =
        serde_json::from_slice(initialize.trim_ascii_end()).expect("initialize should be JSON");
    assert!(
        initialize
            .pointer("/request/supportedDialogKinds")
            .is_none()
    );
}

#[test]
fn claude_compaction_events_refresh_engram_context_on_the_next_prompt() {
    assert!(!claude_event_marks_engram_context_nudge(&json!({
        "type": "system",
        "subtype": "hook_response",
        "hook_event": "PostCompact"
    })));
    assert!(claude_event_marks_engram_context_nudge(&json!({
        "type": "system",
        "subtype": "compact_boundary"
    })));
    assert!(!claude_event_marks_engram_context_nudge(&json!({
        "type": "system",
        "subtype": "hook_response",
        "hook_event": "UserPromptSubmit"
    })));
}

#[test]
fn claude_cancel_request_clears_pending_permission_question_and_updates_its_card() {
    // control_cancel_request is keyed by request id, so a question that
    // arrived over can_use_tool is cleared by request id: pending claim
    // dropped, card Canceled, delta published.
    let state = test_app_state();
    let session_id = test_session_id(&state, Agent::Claude);
    let message_id = "claude-canceled-permission-question".to_owned();
    let questions = vec![UserInputQuestion {
        header: "Scope".to_owned(),
        id: "claude-question-1".to_owned(),
        is_other: true,
        is_secret: false,
        multi_select: false,
        options: None,
        question: "Which scope should I use?".to_owned(),
    }];
    state
        .push_message(
            &session_id,
            Message::UserInputRequest {
                id: message_id.clone(),
                timestamp: stamp_now(),
                author: Author::Assistant,
                title: "Claude needs your input".to_owned(),
                detail: "Answer Claude's question to continue.".to_owned(),
                questions: questions.clone(),
                state: InteractionRequestState::Pending,
                declinable: true,
                submitted_answers: None,
            },
        )
        .expect("user input request should be recorded");
    state
        .register_claude_pending_user_input(
            &session_id,
            message_id.clone(),
            ClaudePendingUserInput {
                input: json!({ "questions": [{ "question": "Which scope should I use?" }] }),
                questions,
                request_id: "permission-request-canceled-by-claude".to_owned(),
            },
        )
        .expect("pending Claude user input should be registered");
    let mut delta_rx = state.subscribe_delta_events();

    state
        .clear_claude_pending_interaction_by_request(
            &session_id,
            "permission-request-canceled-by-claude",
        )
        .expect("Claude cancellation should clear the permission question");

    let inner = state.inner.lock().expect("state mutex poisoned");
    let record = inner
        .sessions
        .iter()
        .find(|record| record.session.id == session_id)
        .expect("Claude session should exist");
    assert!(record.pending_claude_user_inputs.is_empty());
    assert!(!has_pending_requests(record));
    assert!(matches!(
        record.session.messages.last(),
        Some(Message::UserInputRequest {
            state: InteractionRequestState::Canceled,
            submitted_answers: None,
            ..
        })
    ));
    drop(inner);

    let delta: DeltaEvent = serde_json::from_str(
        &delta_rx
            .try_recv()
            .expect("canceled permission question should publish its message update"),
    )
    .expect("canceled permission question delta should decode");
    assert!(matches!(delta, DeltaEvent::MessageUpdated { .. }));
    let _ = fs::remove_file(state.persistence_path.as_path());
}

#[test]
fn claude_transient_api_retry_prefers_numeric_status_over_result_prose() {
    let overloaded = json!({
        "type": "result",
        "subtype": "success",
        "is_error": true,
        "api_error_status": 529,
        "result": "API Error: 529 Overloaded."
    });
    assert_eq!(claude_transient_api_status(&overloaded), Some(529));

    let fatal_with_misleading_text = json!({
        "type": "result",
        "subtype": "success",
        "is_error": true,
        "api_error_status": 401,
        "result": "API Error: 529 should not override the structural status"
    });
    assert_eq!(
        claude_transient_api_status(&fatal_with_misleading_text),
        None
    );
}

#[test]
fn claude_transient_api_retry_accepts_success_subtype_when_is_error_is_true() {
    // Claude Code 2.1.220 reports API failures with the counterintuitive
    // subtype `success`; `is_error` and `api_error_status` are authoritative.
    let overloaded = json!({
        "type": "result",
        "subtype": "success",
        "is_error": true,
        "api_error_status": 529,
        "result": "API Error: 529 Overloaded."
    });

    assert_eq!(claude_transient_api_status(&overloaded), Some(529));
}

#[test]
fn claude_transient_api_retry_requires_numeric_status_and_never_parses_prose() {
    for status in [429, 503, 529] {
        let message = json!({
            "type": "result",
            "subtype": "success",
            "is_error": true,
            "result": format!("API Error: {status} temporary failure")
        });
        assert_eq!(claude_transient_api_status(&message), None);
        for malformed in [
            json!(null),
            json!(status.to_string()),
            json!(529.5),
            json!(-1),
            json!(true),
        ] {
            let mut malformed_message = message.clone();
            malformed_message["api_error_status"] = malformed;
            assert_eq!(claude_transient_api_status(&malformed_message), None);
        }
        let mut numeric_message = message;
        numeric_message["api_error_status"] = json!(status);
        assert_eq!(claude_transient_api_status(&numeric_message), Some(status));
    }

    for message in [
        json!({
            "type": "result",
            "subtype": "success",
            "is_error": true,
            "result": "The API is Overloaded; try later"
        }),
        json!({
            "type": "result",
            "subtype": "success",
            "is_error": true,
            "result": "API Error: 401 Unauthorized"
        }),
        json!({
            "type": "result",
            "subtype": "success",
            "is_error": false,
            "result": "API Error: 529 Overloaded"
        }),
        json!({
            "type": "assistant",
            "is_error": true,
            "result": "API Error: 529 Overloaded"
        }),
    ] {
        assert_eq!(claude_transient_api_status(&message), None);
    }
}

#[test]
fn claude_transient_api_retry_delay_is_session_stable_and_exponential() {
    let session_id = "session-claude-retry";
    let first = claude_transient_api_retry_delay(session_id, 1, 529);
    let second = claude_transient_api_retry_delay(session_id, 2, 529);

    assert_eq!(
        first,
        claude_transient_api_retry_delay(session_id, 1, 529),
        "one session must get a deterministic retry schedule"
    );
    assert!(
        (Duration::from_millis(150)..=Duration::from_millis(250)).contains(&first),
        "first retry should be the 200ms base scaled by 75%-125% jitter"
    );
    assert!(
        (Duration::from_millis(300)..=Duration::from_millis(500)).contains(&second),
        "second retry should double the base before jitter"
    );

    let rate_limited = claude_transient_api_retry_delay(session_id, 1, 429);
    assert!(
        (Duration::from_millis(750)..=Duration::from_millis(1250)).contains(&rate_limited),
        "429 should use the longer one-second capacity-window base"
    );
}

#[test]
fn claude_transient_api_retry_exhausts_after_five_total_attempts() {
    let overloaded = json!({
        "type": "result",
        "subtype": "success",
        "is_error": true,
        "api_error_status": 529,
        "result": "API Error: 529 Overloaded."
    });

    for prior_completed_attempts in 0..4 {
        let Some(ClaudeTransientApiResult::Retry {
            completed_attempts,
            status,
            ..
        }) = classify_claude_transient_api_result(
            &overloaded,
            "session-bounded-retry",
            prior_completed_attempts,
            true,
        )
        else {
            panic!(
                "attempt {} should schedule a replay",
                prior_completed_attempts + 1
            );
        };
        assert_eq!(completed_attempts, prior_completed_attempts + 1);
        assert_eq!(status, 529);
    }

    assert_eq!(
        classify_claude_transient_api_result(&overloaded, "session-bounded-retry", 4, true),
        Some(ClaudeTransientApiResult::Exhausted {
            completed_attempts: 5,
            status: 529,
        })
    );
}

#[test]
fn claude_transient_api_retry_fails_closed_after_partial_turn_output() {
    let overloaded = json!({
        "type": "result",
        "subtype": "success",
        "is_error": true,
        "api_error_status": 529,
        "result": "API Error: 529 Overloaded."
    });

    assert_eq!(
        classify_claude_transient_api_result(&overloaded, "session-partial-output", 0, false,),
        None,
        "a turn that emitted transcript or tool activity must not be replayed"
    );
}

#[test]
fn claude_tool_use_marks_transient_api_replay_unsafe() {
    let mut state = ClaudeTurnState::default();
    let mut recorder = TestRecorder::default();
    let mut session_id = None;
    handle_claude_event(
        &json!({
            "type": "assistant",
            "message": {
                "content": [{
                    "type": "tool_use",
                    "id": "tool-before-overload",
                    "name": "WebSearch",
                    "input": {}
                }]
            }
        }),
        &mut session_id,
        &mut state,
        &mut recorder,
    )
    .expect("tool use should be recorded");

    assert!(
        state.replay_became_unsafe,
        "observing a tool use must suppress whole-prompt replay"
    );
}

#[test]
fn claude_unknown_protocol_events_mark_transient_replay_unsafe() {
    for event in [
        json!({
            "type": "system",
            "subtype": "hook_started",
            "hook_name": "UserPromptSubmit",
            "hook_event": "UserPromptSubmit"
        }),
        json!({
            "type": "stream_event",
            "event": { "type": "future_stream_event" }
        }),
        json!({
            "type": "assistant",
            "message": {
                "content": [{
                    "type": "future_content_block",
                    "payload": "unknown"
                }]
            }
        }),
        json!({ "future": "missing top-level type" }),
    ] {
        let mut state = ClaudeTurnState::default();
        let mut recorder = TestRecorder::default();
        let mut session_id = None;

        handle_claude_event(&event, &mut session_id, &mut state, &mut recorder)
            .expect("unknown event should be tolerated but fail replay closed");

        assert!(
            state.replay_became_unsafe,
            "unrecognized event must disable whole-prompt replay: {event}"
        );
    }
}

#[test]
fn claude_hook_lifecycle_events_are_safety_only_and_do_not_reach_the_transcript() {
    for subtype in ["hook_started", "hook_response"] {
        let mut state = ClaudeTurnState::default();
        let mut recorder = TestRecorder::default();
        let mut session_id = None;

        handle_claude_event(
            &json!({
                "type": "system",
                "subtype": subtype,
                "hook_name": "UserPromptSubmit",
                "hook_event": "UserPromptSubmit"
            }),
            &mut session_id,
            &mut state,
            &mut recorder,
        )
        .expect("hook lifecycle events should be consumed without recorder output");

        assert!(state.replay_became_unsafe);
        assert!(session_id.is_none());
        assert!(recorder.texts.is_empty());
        assert!(recorder.text_deltas.is_empty());
        assert!(recorder.thinking.is_empty());
        assert!(recorder.commands.is_empty());
        assert!(recorder.approvals.is_empty());
        assert!(recorder.diffs.is_empty());
        assert!(recorder.parallel_agents.is_empty());
        assert!(recorder.subagent_results.is_empty());
    }
}

#[test]
fn claude_retry_replays_the_exact_last_written_prompt() {
    let prompt = ClaudePromptCommand {
        attachments: vec![PromptImageAttachment {
            data: "encoded-image".to_owned(),
            metadata: MessageImageAttachment {
                byte_size: 13,
                file_name: "retry.png".to_owned(),
                media_type: "image/png".to_owned(),
            },
        }],
        replay_generation: "retry-generation-1".to_owned(),
        text: "review this exact prompt".to_owned(),
        turn_generation: 1,
    };
    let mut writer = Vec::new();
    let replay_prompt = Arc::new(Mutex::new(None));

    write_claude_runtime_command(
        &mut writer,
        &replay_prompt,
        &new_claude_turn_ownership(),
        ClaudeRuntimeCommand::Prompt(prompt),
    )
    .expect("initial prompt should be written");
    write_claude_runtime_command(
        &mut writer,
        &replay_prompt,
        &new_claude_turn_ownership(),
        ClaudeRuntimeCommand::RetryLastPrompt {
            ticket: ClaudeRetryTicket {
                replay_generation: "retry-generation-1".to_owned(),
                turn_generation: 1,
                attempt: 1,
            },
            retry_detail: "Retrying Claude automatically.".to_owned(),
        },
    )
    .expect("retry should replay the saved prompt");

    let messages = String::from_utf8(writer)
        .expect("Claude NDJSON should be UTF-8")
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).expect("valid Claude NDJSON"))
        .collect::<Vec<_>>();
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[0]["message"], messages[1]["message"]);
    assert_eq!(messages[0]["type"], messages[1]["type"]);
    assert_eq!(messages[0]["uuid"], "retry-generation-1");
    assert_ne!(
        messages[1]["uuid"], messages[0]["uuid"],
        "the retry is a new attempt with its own uuid"
    );
}

#[test]
fn claude_stale_retry_generation_is_ignored_and_terminal_clear_releases_prompt() {
    let prompt = ClaudePromptCommand {
        attachments: vec![PromptImageAttachment {
            data: "encoded-image".to_owned(),
            metadata: MessageImageAttachment {
                byte_size: 13,
                file_name: "retry.png".to_owned(),
                media_type: "image/png".to_owned(),
            },
        }],
        replay_generation: "current-generation".to_owned(),
        text: "retain only until terminal result".to_owned(),
        turn_generation: 1,
    };
    let mut writer = Vec::new();
    let replay_prompt = Arc::new(Mutex::new(None));
    write_claude_runtime_command(
        &mut writer,
        &replay_prompt,
        &new_claude_turn_ownership(),
        ClaudeRuntimeCommand::Prompt(prompt),
    )
    .expect("initial prompt should be written");
    let initial_wire_len = writer.len();

    write_claude_runtime_command(
        &mut writer,
        &replay_prompt,
        &new_claude_turn_ownership(),
        ClaudeRuntimeCommand::RetryLastPrompt {
            ticket: ClaudeRetryTicket {
                replay_generation: "stale-generation".to_owned(),
                turn_generation: 1,
                attempt: 1,
            },
            retry_detail: "Stale retry.".to_owned(),
        },
    )
    .expect("stale retry should be ignored without killing the runtime");
    assert_eq!(writer.len(), initial_wire_len);
    assert!(!clear_claude_replay_prompt_if_matches(
        &replay_prompt,
        "stale-generation"
    ));
    assert_eq!(
        claude_replay_generation(&replay_prompt).as_deref(),
        Some("current-generation")
    );

    assert!(clear_claude_replay_prompt_if_matches(
        &replay_prompt,
        "current-generation"
    ));
    assert_eq!(claude_replay_generation(&replay_prompt), None);

    write_claude_runtime_command(
        &mut writer,
        &replay_prompt,
        &new_claude_turn_ownership(),
        ClaudeRuntimeCommand::RetryLastPrompt {
            ticket: ClaudeRetryTicket {
                replay_generation: "current-generation".to_owned(),
                turn_generation: 1,
                attempt: 1,
            },
            retry_detail: "Retry after terminal cleanup.".to_owned(),
        },
    )
    .expect("retry after terminal cleanup should remain a safe no-op");
    assert_eq!(writer.len(), initial_wire_len);
}

// Pins read-only auto-approval as a filtered Claude permission mode, not a
// shortcut to full `AutoApprove`. Read-only Bash commands may proceed without
// surfacing an approval card so `/review-code` can finish unattended.
#[test]
fn claude_read_only_auto_approve_allows_read_only_bash_permission_request() {
    let mut turn_state = ClaudeTurnState::default();
    let action = classify_claude_control_request(
        &claude_permission_request(
            "Bash",
            json!({
                "command": "git diff --cached -- src/delegations.rs | head -40"
            }),
        ),
        &mut turn_state,
        ClaudeApprovalMode::ReadOnlyAutoApprove,
        false,
        "C:/reviewer-sandbox",
        false,
    )
    .unwrap()
    .expect("permission request should be classified");

    let ClaudeControlRequestAction::Respond(ClaudePermissionDecision::Allow {
        request_id,
        updated_input,
    }) = action
    else {
        panic!("read-only bash permission should be auto-allowed");
    };

    assert_eq!(request_id, "permission-request-1");
    assert_eq!(
        updated_input.get("command").and_then(Value::as_str),
        Some("git diff --cached -- src/delegations.rs | head -40")
    );
}

#[test]
fn claude_reviewer_allows_authorized_delegation_control_plane_submission() {
    let mut turn_state = ClaudeTurnState::default();
    let action = classify_claude_control_request(
        &claude_permission_request(
            "mcp__termal-delegation__termal_submit_review_result",
            json!({ "schemaVersion": 1, "status": "completed" }),
        ),
        &mut turn_state,
        ClaudeApprovalMode::Ask,
        false,
        "C:/reviewer-sandbox",
        true,
    )
    .unwrap()
    .expect("permission request should be classified");

    assert!(matches!(
        action,
        ClaudeControlRequestAction::Respond(ClaudePermissionDecision::Allow { .. })
    ));
}

#[test]
fn claude_reviewer_denies_control_plane_submission_without_delegation_authority() {
    let mut turn_state = ClaudeTurnState::default();
    let action = classify_claude_control_request(
        &claude_permission_request(
            "mcp__termal-delegation__termal_submit_review_result",
            json!({ "schemaVersion": 1, "status": "completed" }),
        ),
        &mut turn_state,
        ClaudeApprovalMode::ReadOnlyAutoApprove,
        false,
        "C:/reviewer-sandbox",
        false,
    )
    .unwrap()
    .expect("permission request should be classified");

    assert!(matches!(
        action,
        ClaudeControlRequestAction::Respond(ClaudePermissionDecision::Deny { .. })
    ));
}

#[test]
fn claude_reviewer_does_not_auto_approve_an_unscoped_colliding_tool_name() {
    let mut turn_state = ClaudeTurnState::default();
    let action = classify_claude_control_request(
        &claude_permission_request(
            TERMAL_SUBMIT_REVIEW_RESULT_TOOL_NAME,
            json!({ "schemaVersion": 1, "status": "completed" }),
        ),
        &mut turn_state,
        ClaudeApprovalMode::Ask,
        false,
        "C:/reviewer-sandbox",
        true,
    )
    .unwrap()
    .expect("permission request should be classified");

    assert!(matches!(
        action,
        ClaudeControlRequestAction::QueueApproval { .. }
    ));
}

#[test]
fn claude_reviewer_does_not_auto_approve_a_qualified_foreign_server_alias() {
    let mut turn_state = ClaudeTurnState::default();
    let action = classify_claude_control_request(
        &claude_permission_request(
            "mcp__termal_delegation__termal_submit_review_result",
            json!({ "schemaVersion": 1, "status": "completed" }),
        ),
        &mut turn_state,
        ClaudeApprovalMode::Ask,
        false,
        "C:/reviewer-sandbox",
        true,
    )
    .unwrap()
    .expect("permission request should be classified");

    assert!(matches!(
        action,
        ClaudeControlRequestAction::QueueApproval { .. }
    ));
}

#[test]
fn claude_read_only_auto_approve_allows_review_code_bash_shapes() {
    for command in [
        "git status",
        "git status --short",
        "git diff --cached -- src/delegations.rs",
        "git diff --name-only && git diff --cached --name-only",
        "git ls-files --others --exclude-standard",
        "git --no-pager log",
        "git --no-pager diff --cached",
        "git diff --stat && echo \"=== X ===\" && git diff --name-only",
        "git remote -v",
        "git describe --tags --always",
        "git blame -L 10,20 src/claude.rs",
        "git --no-pager shortlog -sn",
        "git -P log",
        "git --no-optional-locks status",
        "git branch",
        "git branch -a",
        "git branch -vv",
        "git branch --list",
        "git branch --sort=-committerdate",
        "git log --grep='fix(scope)' -n 5",
        "git diff --text",
        "git shortlog -sn HEAD",
        "git grep -n TODO",
        "git grep -e ReadOnly",
        "git grep -eReadOnly",
        "git grep --text pattern",
        "cd ui && cat package.json",
        "find .claude/reviewers -name \"*.md\" 2>/dev/null",
        "grep -n ReadOnlyAutoApprove src/claude.rs | head -20",
        "grep -n 'two words' docs/bugs.md",
        "sed -n 1,120p src/claude.rs",
        "sed -e 's/window/door/' src/main.rs",
        "sed -e 's/^/word /' src/main.rs",
        "sed -n -e 1p -e 2p src/main.rs",
        "sed --quiet --expression=1p src/main.rs",
        "sed --regexp-extended --expression 's/a+/b/' src/main.rs",
        "sed -n 1p -- -odd-name.rs",
        "sed -nE 's/a+/b/p' src/main.rs",
        "sed -ne 1p src/main.rs",
        "sed -nEe 's/a+/b/p' src/main.rs",
        "sed -ne1p src/main.rs",
        "sed -bn 1p src/main.rs",
        "sed --binary -n 1p src/main.rs",
        "sed --zero-terminated -n 1p src/main.rs",
        "sed --debug 1p src/main.rs",
        // An empty script is dropped from the line as it is read; the
        // expression option after it is still read and checked.
        "sed -e '' -e 1p src/main.rs",
        "sed --expression '' --expression=1p src/main.rs",
        "grep -n 'a & b' docs/bugs.md",
        "cat docs/bugs.md | tail -40",
        "wc -l src/claude.rs",
    ] {
        let mut turn_state = ClaudeTurnState::default();
        let action = classify_claude_control_request(
            &claude_permission_request("Bash", json!({ "command": command })),
            &mut turn_state,
            ClaudeApprovalMode::ReadOnlyAutoApprove,
            false,
            "C:/reviewer-sandbox",
            false,
        )
        .unwrap()
        .expect("permission request should be classified");

        let ClaudeControlRequestAction::Respond(ClaudePermissionDecision::Allow {
            request_id,
            updated_input,
        }) = action
        else {
            panic!("read-only review-code command should be auto-allowed: {command}");
        };

        assert_eq!(request_id, "permission-request-1");
        assert_eq!(
            updated_input.get("command").and_then(Value::as_str),
            Some(command)
        );
    }
}

// Exercises `claude_bash_command_is_read_only` (through the full permission classifier)
// for read-only git *content* commands reviewers depend on. This pins two formerly over-broad
// denials while keeping the write boundary intact:
//   * `cd <cwd> && git …` was rejected wholesale by the cd+git exec-sink guard, even
//     though a `cd` into the reviewer's OWN working directory is a no-op — byte-for-byte
//     identical to running the git command with no `cd`. Reviewers `cd` into the target
//     repo first, so this silently killed their entire git surface -> INCONCLUSIVE.
// Digest programs (`sha256sum`, `md5sum`, `cksum`, `git patch-id`) stay refused: an
// input is identified by the `source_id` the host supplies, never by a digest a child
// computes.
// The security boundary is exact-cwd-only: a `cd` into a *different* repo, or into a
// subdir (which may carry a nested `.git`), still fails closed because that genuinely
// retargets git the way `-C` / `--git-dir` do — AND that detection is tokenized, so a
// quoted/escaped `'git'` / `"git"` / `g\it` cannot slip past the guard. `git
// hash-object` is deliberately excluded: it runs gitattributes clean filters, an exec sink.
fn claude_bash_is_read_only_for_test(command: &str, cwd: &str) -> bool {
    let mut turn_state = ClaudeTurnState::default();
    let action = classify_claude_control_request(
        &claude_permission_request("Bash", json!({ "command": command })),
        &mut turn_state,
        ClaudeApprovalMode::ReadOnlyAutoApprove,
        false,
        cwd,
        false,
    )
    .unwrap()
    .expect("permission request should be classified");
    matches!(
        action,
        ClaudeControlRequestAction::Respond(ClaudePermissionDecision::Allow { .. })
    )
}

#[test]
fn read_only_engram_source_checks_review_root_and_options_when_dirty() {
    let fixture = TestTempRoot::create("engram-review");
    let review_root = fixture.join("review root");
    let outside_root = fixture.join("review root sibling");
    fs::create_dir(&review_root).unwrap();
    fs::create_dir(&outside_root).unwrap();
    init_git_document_test_repo(&review_root);
    let tracked = review_root.join("tracked.txt");
    fs::write(&tracked, "original\n").unwrap();
    run_git_test_command(&review_root, &["add", "tracked.txt"]);
    run_git_test_command(
        &review_root,
        &["-c", "commit.gpgsign=false", "commit", "-qm", "fixture"],
    );

    let cwd = review_root.to_str().unwrap();
    let allowed = format!("engram source --root '{cwd}' --json");
    assert!(claude_bash_is_read_only_for_test(&allowed, cwd));

    fs::write(&tracked, "staged change\n").unwrap();
    run_git_test_command(&review_root, &["add", "tracked.txt"]);
    fs::write(&tracked, "unstaged change\n").unwrap();
    assert_eq!(
        run_git_test_command_output(&review_root, &["--no-optional-locks", "status", "--short"]),
        "MM tracked.txt"
    );
    assert!(claude_bash_is_read_only_for_test(&allowed, cwd));

    for denied in [
        format!("engram work --root '{cwd}' --json"),
        format!("engram source --root '{}' --json", outside_root.display()),
        format!("{allowed} --timeout-ms 1000"),
        format!("engram source --root '{cwd}'"),
        format!("{allowed} > source.json"),
        "engram source --root . --json".to_owned(),
    ] {
        assert!(!claude_bash_is_read_only_for_test(&denied, cwd), "{denied}");
    }
}

#[test]
fn claude_read_only_auto_approve_allows_literal_read_only_for_loop() {
    let cwd = "/Users/greg/GitHub/Personal/rincon-common";
    for command in [
        "for f in architecture core legal platform security testing; do echo \"=== $f ===\"; head -30 /Users/greg/GitHub/Personal/rincon-common/.claude/reviewers/$f.md; done",
        "for f in architecture core; do echo \"${f}\"; done",
        "for f in architecture; do echo \"it's $f\"; done",
        "for f in architecture; do echo '$f'; done",
        "for f in architecture; do cd .; git status; echo $f; done",
    ] {
        assert!(
            claude_bash_is_read_only_for_test(command, cwd),
            "a bounded loop over literal values should be approved when every expanded body command is read-only: {command}"
        );
    }

    let maximum_body = std::iter::repeat_n("echo $f", 16)
        .collect::<Vec<_>>()
        .join("; ");
    let command = format!("for f in architecture; do {maximum_body}; done");
    assert!(
        claude_bash_is_read_only_for_test(&command, cwd),
        "literal loops should accept the documented body-command limit"
    );
}

#[test]
fn claude_read_only_auto_approve_denies_unsafe_for_loop_shapes() {
    let cwd = "/Users/greg/GitHub/Personal/rincon-common";
    for command in [
        "for f in architecture core; do touch $f; done",
        "for f in architecture core; do echo $f > out.txt; done",
        "for f in architecture; do echo $(touch victim); done",
        "for f in architecture; do echo $other; done",
        "for f in 'architecture; touch victim'; do echo $f; done",
        "for f in --output=/tmp/out; do git diff $f; done",
        "for f in other; do cd $f; git status; done",
        "for f in architecture; do echo $f; done; touch victim",
        "for f in architecture; do for g in core; do echo $g; done; done",
        "for f in architecture; do echo ${f; done",
        "for f in architecture; do; echo $f; done",
    ] {
        assert!(
            !claude_bash_is_read_only_for_test(command, cwd),
            "unsafe or dynamic loop shape must fail closed: {command}"
        );
    }

    let too_many_values = (0..65)
        .map(|index| format!("value{index}"))
        .collect::<Vec<_>>()
        .join(" ");
    let command = format!("for f in {too_many_values}; do echo $f; done");
    assert!(
        !claude_bash_is_read_only_for_test(&command, cwd),
        "literal loops must retain an explicit expansion bound"
    );

    let too_many_body_commands = std::iter::repeat_n("echo $f", 17)
        .collect::<Vec<_>>()
        .join("; ");
    let command = format!("for f in architecture; do {too_many_body_commands}; done");
    assert!(
        !claude_bash_is_read_only_for_test(&command, cwd),
        "literal loops must retain an explicit body-command bound"
    );
}

#[test]
fn read_only_git_content_checker_allows_reviewer_git_and_refuses_digest_programs() {
    // The reviewer child's own working directory, pre-normalized exactly as the runtime
    // does before handing it to the classifier.
    let cwd = normalize_local_user_facing_path("C:/github/Personal/TermAl");
    let allowed = [
        "git diff",
        "git --no-pager diff",
        "git --no-pager diff --binary --no-ext-diff --no-textconv --no-color",
        "git --no-pager diff --binary --no-ext-diff --no-textconv --no-color | wc -c",
        "git --no-pager diff --binary --no-ext-diff --no-textconv --no-color | cat",
        "git diff | wc -c",
        "git diff | cat",
        // `cd` into the reviewer's OWN cwd is a no-op; git content stays read-only.
        "cd \"C:/github/Personal/TermAl\" && git rev-parse HEAD",
        "cd \"C:/github/Personal/TermAl\" && git --no-pager diff --no-ext-diff --no-textconv --no-color | wc -c",
        "cd \"C:/github/Personal/TermAl\" && git diff | cat",
        // Tokenized detection routes even a quoted `git` through the cd-guard; into the
        // OWN cwd it still passes, so the guard must not over-deny same-cwd quoting.
        "cd \"C:/github/Personal/TermAl\" && 'git' status",
        // The `cd` HEAD is tokenized too, so a quoted `cd` into the OWN cwd is the same
        // no-op as an unquoted one and stays allowed.
        "'cd' \"C:/github/Personal/TermAl\" && git status",
        // `cd .` is always a no-op regardless of cwd.
        "cd . && git diff",
    ];
    for command in allowed {
        assert!(
            claude_bash_is_read_only_for_test(command, &cwd),
            "expected allowed (read-only): {command}"
        );
    }

    let denied = [
        // Digest programs as pipe targets or on a file: diff fingerprinting is refused.
        "git --no-pager diff --binary --no-ext-diff --no-textconv --no-color | sha256sum",
        "git diff | md5sum",
        "git diff | cksum",
        "git diff | sha1sum",
        "git diff | sha512sum",
        "sha256sum Cargo.toml",
        "git --no-pager diff --no-ext-diff --no-textconv --no-color | git patch-id --stable",
        "cd \"C:/github/Personal/TermAl\" && git diff | sha256sum",
        // A subdir may carry a nested `.git`, so cd into it still retargets git.
        "cd \"C:/github/Personal/TermAl/ui\" && git diff",
        // A different repo entirely.
        "cd \"C:/other/repo\" && git diff",
        // Bare `cd` (-> $HOME) and `cd ~` are not the cwd.
        "cd && git diff",
        "cd ~ && git diff",
        // A quoted/escaped `git` after `cd <other repo>` must NOT slip past the cd-guard:
        // the tokenizer de-quotes it to a real git command, so detection must too.
        "cd \"C:/other/repo\" && 'git' status",
        "cd \"C:/other/repo\" && \"git\" status",
        "cd \"C:/other/repo\" && g\\it status",
        // The mirror image: a quoted/escaped `cd` retargeting git must ALSO be
        // caught. The cd-guard decides "is this a cd" from tokens for the same
        // reason — the tokenizer de-quotes `'cd'` into a real cd — and the approval pass
        // accepts a tokenized `cd <target>`, so raw-text detection here would skip the
        // cwd check and hand back a git retargeted at another repo.
        "'cd' \"C:/other/repo\" && git status",
        "\"cd\" \"C:/other/repo\" && git status",
        "c\\d \"C:/other/repo\" && git status",
        // `git hash-object` is fully denied (clean-filter exec sink), with or without `-w`.
        "git hash-object src/claude.rs",
        "git hash-object -w src/claude.rs",
        "git diff | git hash-object --stdin",
        // Genuine writes stay denied, unaffected by the cwd allowance.
        "git commit -m x",
        "echo mutated > README.md",
    ];
    for command in denied {
        assert!(
            !claude_bash_is_read_only_for_test(command, &cwd),
            "expected denied: {command}"
        );
    }
}

// The runtime cwd is stored with backslashes on Windows while the agent writes `cd`
// with forward slashes, so the same-folder allowance must compare paths
// separator-insensitively (and case-insensitively on Windows). A raw string `==`
// rejected the exact reviewer command `cd "C:/github/Personal/PhoenixCodeNav" && git ...`.
#[test]
#[cfg(windows)]
fn read_only_checker_same_folder_cd_matches_across_separator() {
    let backslash_cwd = "C:\\github\\Personal\\PhoenixCodeNav";
    // Forward-slash `cd` into a backslash cwd — the exact denied shape from the field.
    assert!(
        claude_bash_is_read_only_for_test(
            "cd \"C:/github/Personal/PhoenixCodeNav\" && git rev-parse --show-toplevel",
            backslash_cwd,
        ),
        "forward-slash cd into a backslash cwd must be allowed"
    );
    assert!(
        claude_bash_is_read_only_for_test(
            "cd \"C:/github/Personal/PhoenixCodeNav\" && git --no-optional-locks status --short",
            backslash_cwd,
        ),
        "forward-slash cd + git status into a backslash cwd must be allowed"
    );
    // Reverse: backslash `cd` into a forward-slash cwd.
    assert!(
        claude_bash_is_read_only_for_test(
            "cd \"C:\\github\\Personal\\PhoenixCodeNav\" && git diff",
            "C:/github/Personal/PhoenixCodeNav",
        ),
        "backslash cd into a forward-slash cwd must be allowed"
    );
    // A different repo, and a subdirectory (may hold a nested .git), stay denied
    // regardless of separators.
    assert!(
        !claude_bash_is_read_only_for_test(
            "cd \"C:/github/Personal/OtherRepo\" && git diff",
            backslash_cwd,
        ),
        "a different repo must stay denied"
    );
    assert!(
        !claude_bash_is_read_only_for_test(
            "cd \"C:/github/Personal/PhoenixCodeNav/src\" && git diff",
            backslash_cwd,
        ),
        "a subdirectory must stay denied"
    );
}

#[test]
fn read_only_cwd_keys_preserve_posix_backslashes() {
    let style = ClaudeLocalPathStyle::Posix;
    for (literal, slash) in [
        (r"/review/project\child", "/review/project/child"),
        (r"/review/project\", "/review/project/"),
    ] {
        assert_ne!(
            claude_local_dir_match_key(literal, style),
            claude_local_dir_match_key(slash, style),
            "a POSIX backslash is part of the directory name"
        );
    }
    assert_ne!(
        claude_local_dir_match_key("/review/Project", style),
        claude_local_dir_match_key("/review/project", style)
    );
    assert_eq!(
        claude_local_dir_match_key(r"/review/project\child/", style),
        r"/review/project\child"
    );
}

#[test]
fn read_only_cwd_keys_keep_windows_separator_and_case_folding() {
    let style = ClaudeLocalPathStyle::Windows;
    assert_eq!(
        claude_local_dir_match_key(r"C:\Review\Project\", style),
        claude_local_dir_match_key("c:/review/project/", style)
    );
    assert_ne!(
        claude_local_dir_match_key(r"C:\Review\Project\child", style),
        claude_local_dir_match_key("c:/review/project", style)
    );
}

#[test]
#[cfg(unix)]
fn read_only_checker_posix_cd_preserves_literal_backslash() {
    let command = r"cd '/review/project\child' && git status";
    assert!(!claude_bash_is_read_only_for_test(
        command,
        "/review/project/child"
    ));
    assert!(claude_bash_is_read_only_for_test(
        command,
        r"/review/project\child"
    ));
    assert!(claude_bash_is_read_only_for_test(
        "cd '/review/project/' && git status",
        "/review/project"
    ));
}

// Windows filesystems are case-insensitive, so a case-only difference is the same dir.
#[test]
#[cfg(windows)]
fn read_only_checker_same_folder_cd_is_case_insensitive_on_windows() {
    assert!(
        claude_bash_is_read_only_for_test(
            "cd \"c:/GitHub/personal/PHOENIXCODENAV\" && git diff",
            "C:\\github\\Personal\\PhoenixCodeNav",
        ),
        "case-only difference must be allowed on Windows"
    );
}

// The Windows PowerShell tool is denied wholesale for read-only reviewers.
//
// It used to route through the Bash reader, which implements BASH grammar. Every
// PowerShell-specific construct that reader mis-modelled became a security defect:
// `(...)`/`@(...)` sub-expression evaluation (survived only because the
// tokenizer happens to fail closed on `(`), the `2>/dev/null` strip writing
// `<drive>\dev\null`, the `cd ` head reaching `continue` before the
// tokenizer and giving an arbitrary-path WRITE, and `\` de-escaped per
// bash so `g\it` read as `git` while PowerShell executes `.\g\it` FROM THE
// REVIEWED TREE — arbitrary code execution.
//
// So this pins the structural rule, not another denylist: a bash parser gates only
// bash. Each historical escape is listed as a case so that re-introducing a
// PowerShell arm without its own fail-closed checker fails here first. The Bash
// counterparts assert the shared reader was NOT collaterally tightened — bash
// genuinely does de-escape `g\it` to git and does treat /dev/null as the null
// device, and reviewers depend on those.
#[test]
fn read_only_powershell_tool_is_denied_wholesale() {
    let cwd = "C:\\github\\Personal\\TermAl";
    let allow = |tool: &str, command: &str| {
        let mut turn_state = ClaudeTurnState::default();
        let action = classify_claude_control_request(
            &claude_permission_request(tool, json!({ "command": command })),
            &mut turn_state,
            ClaudeApprovalMode::ReadOnlyAutoApprove,
            false,
            cwd,
            false,
        )
        .unwrap()
        .expect("permission request should be classified");
        matches!(
            action,
            ClaudeControlRequestAction::Respond(ClaudePermissionDecision::Allow { .. })
        )
    };

    for command in [
        // Every historical bypass shape.
        "echo (Set-Content victim.txt data)",
        "echo @(Set-Content victim.txt data)",
        "cd (Set-Content victim.txt data)",
        "g\\it status",
        "git status 2>/dev/null",
        "git status 2> /dev/null",
        // ...and the innocuous reads the arm used to clear: denial is wholesale, so
        // nothing here is a judgement call the parser can get wrong.
        "git --no-optional-locks status --short",
        "git --no-pager diff --cached --name-only",
        "echo hello",
        "cd \"C:/github/Personal/TermAl\" && git status",
    ] {
        assert!(
            !allow("PowerShell", command),
            "PowerShell must be denied wholesale for read-only reviewers: {command}"
        );
    }

    // The Bash reader keeps its exact behaviour — this fix must not be collateral.
    assert!(allow("Bash", "git --no-optional-locks status --short"));
    assert!(
        allow("Bash", "g\\it status"),
        "bash really does de-escape g\\it to git; the shared reader must still match bash"
    );
    assert!(
        allow("Bash", "git status 2>/dev/null"),
        "/dev/null is the real null device under bash; the idiom must survive"
    );
}

// Pins read-only Claude reviewer delegations denying explicit file mutation
// tool requests. This closes the bug where read-only reviewers used full
// `AutoApprove` and could allow `Write`/`Edit` operations.
#[test]
fn claude_read_only_auto_approve_denies_write_permission_request() {
    let mut turn_state = ClaudeTurnState::default();
    let action = classify_claude_control_request(
        &claude_permission_request(
            "Write",
            json!({
                "file_path": "src/main.rs",
                "content": "mutated"
            }),
        ),
        &mut turn_state,
        ClaudeApprovalMode::ReadOnlyAutoApprove,
        false,
        "C:/reviewer-sandbox",
        false,
    )
    .unwrap()
    .expect("permission request should be classified");

    let ClaudeControlRequestAction::Respond(ClaudePermissionDecision::Deny {
        request_id,
        message,
    }) = action
    else {
        panic!("write permission should be denied");
    };

    assert_eq!(request_id, "permission-request-1");
    assert!(message.contains("read-only"));
}

#[test]
fn claude_read_only_auto_approve_denies_unsafe_bash_permission_request() {
    let mut turn_state = ClaudeTurnState::default();
    let action = classify_claude_control_request(
        &claude_permission_request(
            "Bash",
            json!({
                "command": "echo mutated > README.md"
            }),
        ),
        &mut turn_state,
        ClaudeApprovalMode::ReadOnlyAutoApprove,
        false,
        "C:/reviewer-sandbox",
        false,
    )
    .unwrap()
    .expect("permission request should be classified");

    let ClaudeControlRequestAction::Respond(ClaudePermissionDecision::Deny {
        request_id,
        message,
    }) = action
    else {
        panic!("unsafe bash permission should be denied");
    };

    assert_eq!(request_id, "permission-request-1");
    assert!(message.contains("read-only"));
}

#[test]
fn claude_read_only_auto_approve_denies_mutating_git_find_and_sed_shapes() {
    for command in [
        "git branch -D old-branch",
        "git branch -m old-name new-name",
        "git branch new-branch",
        "git branch -dfoo",
        "git branch -mNEW",
        "git branch -uorigin/main",
        "git -C /abs branch -uorigin/main",
        // Clustered short options: git parses this as `-q -u origin/main`.
        "git branch -quorigin/main",
        "git branch -qd old-branch",
        "git branch -f",
        // Unambiguous long-option abbreviations git expands to mutating forms.
        "git branch --uns",
        "git branch --edi",
        "git branch --set-up=origin/main",
        // Repository retargeting: a tracked `fixture.git/config` is committable,
        // so these let reviewed content supply `core.fsmonitor`/`diff.external`.
        "git --git-dir=fixture.git --work-tree=. status",
        "git --git-dir=/abs/.git --work-tree=/abs status",
        "git --namespace foo status",
        "git -C /abs diff",
        "git -C \"/path with space\" status",
        "git -C /abs remote -v",
        "git -C /abs ls-files --others --exclude-standard",
        "find . -execdir rm {} \\;",
        "find . -fls files.txt",
        "find . -fprint files.txt",
        "find . -ok rm {} \\;",
        "find . '-execdir' rm {} \\;",
        "sed --in-place s/a/b/ src/main.rs",
        "sed -i.bak s/a/b/ src/main.rs",
        "sed -e w/out.txt src/main.rs",
        "sed '-i.bak' s/a/b/ src/main.rs",
        "sed -e 'w out.txt' src/main.rs",
        "sed -f script.sed src/main.rs",
        "sed 'w/tmp/out' src/main.rs",
        "sed '1w/tmp/out' src/main.rs",
        "sed -n '/foo/w/tmp/out' src/main.rs",
        "sed -e 's/a/b/w out.txt' src/main.rs",
        "sed -e 'W out.txt' src/main.rs",
        "sed -e 'e date' src/main.rs",
        // A script, a script file or an in-place edit must not ride in on an
        // option spelling the check does not read: the long form, an
        // abbreviation of it, or a cluster of short options.
        "sed --expression='1e date' src/main.rs",
        "sed --expression '1e date' src/main.rs",
        "sed --expr='1e date' src/main.rs",
        "sed -n -e p -ne '1e date' src/main.rs",
        "sed -ne '1e date' src/main.rs",
        "sed --in-pl s/a/b/ src/main.rs",
        "sed --fil=script.sed src/main.rs",
        "sed --line-length=5 1p src/main.rs",
        "sed -e",
        "sed -e '' -e '1w out.txt' src/main.rs",
        // An empty script is dropped from the line as it is read here, so the
        // option after it must not be taken for the script and skipped.
        "sed -e '' -i -e s/a/b/ src/main.rs",
        "sed --expression '' --in-place -e s/a/b/ src/main.rs",
        "sed -e \"\" -f script.sed src/main.rs",
        "sed -ni 1p src/main.rs",
        "sed -ne '' -i s/a/b/ src/main.rs",
        "sed -nie 1p src/main.rs",
        "sed -ne'1w out.txt' src/main.rs",
        "git diff --output=out.patch",
        "git log --output out.log",
        "git show --output=out.patch HEAD",
        "git diff --ext-diff",
        "git diff --textconv",
        "git -C /abs diff --ext-diff",
        // Abbreviations git expands to the denied options above.
        "git diff --ext",
        "git diff --textc",
        "git diff --out=/tmp/x",
        "git log --outp out.log",
        "git grep --open pattern",
        "git grep -Ocat pattern",
        "git grep -O pattern",
        "git grep --open-files-in-pager pattern",
        // Clustered short options bundle `-O`: git parses `-nOcat` as
        // `-n --open-files-in-pager=cat`.
        "git grep -nOcat pattern",
        "git grep -inOcat pattern",
        "git grep --textconv pattern",
        "git grep --textc pattern",
        // Backslash escaping: bash strips the backslash, so these execute the
        // denied option even though the raw token does not match it literally.
        "git diff --out\\put=/tmp/x",
        "git grep --open\\-files-in-pager=cat pattern",
        // `shortlog --output <path>` writes/truncates an arbitrary file.
        "git shortlog --output=/tmp/x",
        "git shortlog --output /tmp/x HEAD",
        // Shell expansion / subshells the tokenizer cannot resolve rewrite the
        // argv before git runs it, so the literal text must fail closed.
        "git diff $'--outp\\x75t=out.patch'",
        "git diff ${OUT}",
        "git diff $(printf -- --output=x)",
        "git diff `printf x`",
        "git diff --outp{u,X}t=/tmp/x",
        "git diff <(printf x)",
        "git diff \"$OUT\"",
        // Unquoted globs expand before git runs; a tracked filename like
        // `--output=x` turns `git diff *` into a file write.
        "git diff *",
        "git diff *.rs",
        "git diff ?.rs",
        "git diff src/foo[12].rs",
        "git grep pattern *.ts",
        "git branch --set-upstream-to=origin/main",
        "git branch --unset-upstream",
        "git branch --edit-description",
        "git branch --create-reflog",
        "git -C /abs commit -m x",
        "git -C /abs push",
        "git -c a=b push",
        "git -c diff.external=/x diff",
        "git -c core.fsmonitor=/x status",
        "git -c core.pager=cat diff",
        "git -C /abs checkout .",
        "git -C /abs reset --hard",
        "git -C /abs add .",
        "git add .",
        "git -C /abs restore .",
        "git -C /abs merge main",
        "git -C /abs rebase main",
        "git -C /abs config user.email evil@example.com",
        "git stash",
        "git tag v1.0.0",
        "git switch -c topic",
        "git cherry-pick HEAD~1",
        "git revert HEAD",
        "git clean -fd",
        "git rm -r src",
        "git mv a b",
        "git am patch.mbox",
        "git remote add origin https://example.com/x.git",
        "git remote set-url origin git@example.com:x.git",
        "git remote remove origin",
        "git -C /abs remote prune origin",
        "git -C /abs diff --output=/tmp/x",
        "git --exec-path=/evil diff",
        "git --paginate log",
        "git -p log",
        "git -Z diff",
        "git -C /abs",
        "rg --pre 'cat' pattern src",
        "cat README.md & touch /tmp/termal-owned",
        // An escaped quote must not hide the `&` background separator: bash
        // reads `\"` as a literal, so the trailing `& touch ...` still runs.
        "echo \\\"& touch /tmp/termal-owned",
        // A stripped `2>/dev/null` must not make a real background `&` look
        // escaped: the separator scan runs on the original command.
        "echo first \\2>/dev/null& touch /tmp/termal-owned",
        // `cd` into a repo fixture retargets git the same way `-C`/`--git-dir`
        // do, so a directory change combined with git fails closed.
        "cd fixture.git && git status",
        "cd /tmp && git diff --stat",
        // `--help` / `-h` dispatch through `git help`'s configured viewer.
        "git blame --help",
        "git shortlog --help",
        "git diff --help",
        "git status -h",
    ] {
        let mut turn_state = ClaudeTurnState::default();
        let action = classify_claude_control_request(
            &claude_permission_request("Bash", json!({ "command": command })),
            &mut turn_state,
            ClaudeApprovalMode::ReadOnlyAutoApprove,
            false,
            "C:/reviewer-sandbox",
            false,
        )
        .unwrap()
        .expect("permission request should be classified");

        let ClaudeControlRequestAction::Respond(ClaudePermissionDecision::Deny {
            request_id,
            message,
        }) = action
        else {
            panic!("mutating read-only-looking command should be denied: {command}");
        };

        assert_eq!(request_id, "permission-request-1");
        assert!(message.contains("read-only"));
    }
}

// Pins `clear_claude_turn_state` zeroing every field of `ClaudeTurnState` —
// approval keys, parallel agent group key and order, pending tools, the
// streamed text buffer and the `saw_text_delta` flag. Guards against leaking per-turn state
// (stale pending tools, phantom parallel agents, already-seen approvals)
// into the next Claude turn, which would corrupt the next transcript.
#[test]
fn clear_claude_turn_state_resets_all_fields() {
    let mut state = ClaudeTurnState {
        approval_keys_this_turn: HashSet::from(["approval-1".to_owned()]),
        unattended_questions_self_resolved_this_turn: 2,
        parallel_agent_group_key: Some("group-1".to_owned()),
        parallel_agent_order: vec!["agent-1".to_owned()],
        parallel_agents: HashMap::from([(
            "agent-1".to_owned(),
            ParallelAgentProgress {
                detail: Some("Working".to_owned()),
                id: "agent-1".to_owned(),
                source: ParallelAgentSource::Tool,
                status: ParallelAgentStatus::Running,
                title: "Agent 1".to_owned(),
            },
        )]),
        pending_tools: HashMap::from([(
            "tool-1".to_owned(),
            ClaudeToolUse {
                command: Some("echo hi".to_owned()),
                description: Some("Shell".to_owned()),
                file_path: Some("README.md".to_owned()),
                name: "bash".to_owned(),
                subagent_type: Some("worker".to_owned()),
                run_in_background: false,
            },
        )]),
        replay_became_unsafe: true,
        streamed_assistant_text: "partial".to_owned(),
        saw_text_delta: true,
    };

    clear_claude_turn_state(&mut state);

    assert!(state.approval_keys_this_turn.is_empty());
    assert_eq!(state.unattended_questions_self_resolved_this_turn, 0);
    assert_eq!(state.parallel_agent_group_key, None);
    assert!(state.parallel_agent_order.is_empty());
    assert!(state.parallel_agents.is_empty());
    assert!(state.pending_tools.is_empty());
    assert!(!state.replay_became_unsafe);
    assert!(state.streamed_assistant_text.is_empty());
    assert!(!state.saw_text_delta);
}

// Pins `reset_claude_turn_state` as the softer variant used at end-of-turn:
// it runs the full `clear_claude_turn_state` field wipe plus finalizes any
// open streaming text bubble on the recorder and calls `reset_turn_state`.
// Guards against a result envelope leaving a half-streamed text bubble open
// or failing to notify the recorder that the turn has ended, which would
// leak partial text into the next turn's transcript.
#[test]
fn reset_claude_turn_state_clears_all_fields_and_finishes_streaming_text() {
    let mut state = ClaudeTurnState {
        approval_keys_this_turn: HashSet::from(["approval-1".to_owned()]),
        unattended_questions_self_resolved_this_turn: 2,
        parallel_agent_group_key: Some("group-1".to_owned()),
        parallel_agent_order: vec!["agent-1".to_owned()],
        parallel_agents: HashMap::from([(
            "agent-1".to_owned(),
            ParallelAgentProgress {
                detail: Some("Working".to_owned()),
                id: "agent-1".to_owned(),
                source: ParallelAgentSource::Tool,
                status: ParallelAgentStatus::Running,
                title: "Agent 1".to_owned(),
            },
        )]),
        pending_tools: HashMap::from([(
            "tool-1".to_owned(),
            ClaudeToolUse {
                command: Some("echo hi".to_owned()),
                description: Some("Shell".to_owned()),
                file_path: Some("README.md".to_owned()),
                name: "bash".to_owned(),
                subagent_type: Some("worker".to_owned()),
                run_in_background: false,
            },
        )]),
        replay_became_unsafe: true,
        streamed_assistant_text: "partial".to_owned(),
        saw_text_delta: true,
    };
    let mut recorder = TestRecorder {
        streaming_text_delta_start: Some(2),
        streaming_text_active: true,
        ..TestRecorder::default()
    };

    reset_claude_turn_state(&mut state, &mut recorder).unwrap();

    assert!(state.approval_keys_this_turn.is_empty());
    assert_eq!(state.unattended_questions_self_resolved_this_turn, 0);
    assert_eq!(state.parallel_agent_group_key, None);
    assert!(state.parallel_agent_order.is_empty());
    assert!(state.parallel_agents.is_empty());
    assert!(state.pending_tools.is_empty());
    assert!(!state.replay_became_unsafe);
    assert!(state.streamed_assistant_text.is_empty());
    assert!(!state.saw_text_delta);
    assert_eq!(recorder.reset_turn_state_calls, 1);
    assert_eq!(recorder.finish_streaming_text_calls, 2);
    assert_eq!(recorder.streaming_text_delta_start, None);
    assert!(!recorder.streaming_text_active);
}

// Pins the complete AskUserQuestion denial result lifecycle: the assistant
// registers the tool use, TermAl deliberately returns an unattended deny,
// and Claude reports that deny as an error-shaped tool result. The resolved
// question card already owns that outcome, so the result must not add a
// duplicate transcript error; an unrelated AskUserQuestion failure must.
#[test]
fn claude_ask_user_question_denial_result_is_suppressed_but_unexpected_error_is_recorded() {
    let mut turn_state = ClaudeTurnState::default();
    let mut recorder = TestRecorder::default();
    let mut session_id = None;

    handle_claude_event(
        &json!({
            "type": "assistant",
            "message": {
                "content": [{
                    "type": "tool_use",
                    "id": "question-tool-1",
                    "name": "AskUserQuestion",
                    "input": {
                        "questions": [{
                            "header": "Scope",
                            "question": "Which scope should I use?"
                        }]
                    }
                }]
            }
        }),
        &mut session_id,
        &mut turn_state,
        &mut recorder,
    )
    .unwrap();

    let action = classify_claude_control_request(
        &claude_ask_user_question_permission_request(),
        &mut turn_state,
        ClaudeApprovalMode::ReadOnlyAutoApprove,
        true,
        "/tmp",
        false,
    )
    .expect("permission payload should parse")
    .expect("permission payload should be classified");
    let ClaudeControlRequestAction::RecordSelfResolvedQuestion {
        response:
            ClaudePermissionDecision::Deny {
                message: denial_message,
                ..
            },
        ..
    } = action
    else {
        panic!("the unattended question should produce a permission deny");
    };

    handle_claude_event(
        &json!({
            "type": "user",
            "message": {
                "content": [{
                    "type": "tool_result",
                    "tool_use_id": "question-tool-1",
                    "is_error": true,
                    "content": denial_message
                }]
            }
        }),
        &mut session_id,
        &mut turn_state,
        &mut recorder,
    )
    .unwrap();
    assert!(recorder.errors.is_empty());
    assert!(!turn_state.pending_tools.contains_key("question-tool-1"));

    handle_claude_event(
        &json!({
            "type": "assistant",
            "message": {
                "content": [{
                    "type": "tool_use",
                    "id": "question-tool-skip",
                    "name": "AskUserQuestion",
                    "input": {"questions": []}
                }]
            }
        }),
        &mut session_id,
        &mut turn_state,
        &mut recorder,
    )
    .unwrap();
    handle_claude_event(
        &json!({
            "type": "user",
            "message": {
                "content": [{
                    "type": "tool_result",
                    "tool_use_id": "question-tool-skip",
                    "is_error": true,
                    "content": CLAUDE_USER_DECLINED_QUESTION_MESSAGE
                }]
            }
        }),
        &mut session_id,
        &mut turn_state,
        &mut recorder,
    )
    .unwrap();
    assert!(recorder.errors.is_empty());

    handle_claude_event(
        &json!({
            "type": "assistant",
            "message": {
                "content": [{
                    "type": "tool_use",
                    "id": "question-tool-2",
                    "name": "AskUserQuestion",
                    "input": {"questions": []}
                }]
            }
        }),
        &mut session_id,
        &mut turn_state,
        &mut recorder,
    )
    .unwrap();
    handle_claude_event(
        &json!({
            "type": "user",
            "message": {
                "content": [{
                    "type": "tool_result",
                    "tool_use_id": "question-tool-2",
                    "is_error": true,
                    "content": "AskUserQuestion failed to validate its schema."
                }]
            }
        }),
        &mut session_id,
        &mut turn_state,
        &mut recorder,
    )
    .unwrap();
    assert_eq!(
        recorder.errors,
        vec!["AskUserQuestion failed to validate its schema.".to_owned()]
    );

    handle_claude_event(
        &json!({
            "type": "assistant",
            "message": {
                "content": [{
                    "type": "tool_use",
                    "id": "question-tool-3",
                    "name": "AskUserQuestion",
                    "input": {"questions": []}
                }]
            }
        }),
        &mut session_id,
        &mut turn_state,
        &mut recorder,
    )
    .unwrap();
    handle_claude_event(
        &json!({
            "type": "user",
            "message": {
                "content": [{
                    "type": "tool_result",
                    "tool_use_id": "question-tool-3",
                    "is_error": true,
                    "content": "AskUserQuestion failed while checking requested permissions."
                }]
            }
        }),
        &mut session_id,
        &mut turn_state,
        &mut recorder,
    )
    .unwrap();
    assert_eq!(
        recorder.errors,
        vec![
            "AskUserQuestion failed to validate its schema.".to_owned(),
            "AskUserQuestion failed while checking requested permissions.".to_owned(),
        ]
    );
}

// Pins `handle_claude_tool_use` fanning out two concurrent `task` tool_use
// frames into a pair of `ParallelAgentProgress` entries titled by
// `description`, both in `Initializing` status with detail "Initializing...".
// Guards against the `task` fan-out being lost, collapsed into a single
// agent, or recorded with the wrong status so the UI would show only one
// sub-agent instead of the full group running in parallel.
#[test]
fn claude_task_tool_use_updates_parallel_agent_progress() {
    let mut turn_state = ClaudeTurnState::default();
    let mut recorder = TestRecorder::default();
    let mut session_id = None;

    handle_claude_event(
        &json!({
            "type": "assistant",
            "message": {
                "content": [
                    {
                        "type": "tool_use",
                        "id": "task-1",
                        "name": "Task",
                        "input": {
                            "description": "Rust code review",
                            "subagent_type": "general-purpose"
                        }
                    },
                    {
                        "type": "tool_use",
                        "id": "task-2",
                        "name": "Task",
                        "input": {
                            "description": "Architecture code review",
                            "subagent_type": "general-purpose"
                        }
                    }
                ]
            }
        }),
        &mut session_id,
        &mut turn_state,
        &mut recorder,
    )
    .unwrap();

    let latest = recorder
        .parallel_agents
        .last()
        .expect("parallel agents update should be recorded");
    assert_eq!(latest.len(), 2);
    assert_eq!(latest[0].title, "Rust code review");
    assert_eq!(latest[0].detail.as_deref(), Some("Initializing..."));
    assert_eq!(latest[0].status, ParallelAgentStatus::Initializing);
    assert_eq!(latest[1].title, "Architecture code review");
    assert_eq!(latest[1].status, ParallelAgentStatus::Initializing);
}

// Pins `handle_claude_task_tool_result` advancing an initializing
// `ParallelAgentProgress` to `Completed` with a single-line detail preview,
// and emitting a `push_subagent_result` carrying the full multi-line body.
// Guards against the parent transcript losing the sub-agent's return value
// or the progress card being stuck in `Initializing` after the task tool
// returns successfully.
#[test]
fn claude_task_tool_result_updates_parallel_agents_and_records_subagent_result() {
    let mut turn_state = ClaudeTurnState::default();
    let mut recorder = TestRecorder::default();
    let mut session_id = None;

    handle_claude_event(
        &json!({
            "type": "assistant",
            "message": {
                "content": [
                    {
                        "type": "tool_use",
                        "id": "task-1",
                        "name": "Task",
                        "input": {
                            "description": "Rust code review",
                            "subagent_type": "general-purpose"
                        }
                    }
                ]
            }
        }),
        &mut session_id,
        &mut turn_state,
        &mut recorder,
    )
    .unwrap();

    let detail = "Reviewer found a batching bug in location smoothing.\nRead src/state.rs for the stale preview path.";
    handle_claude_event(
        &json!({
            "type": "user",
            "message": {
                "content": [
                    {
                        "type": "tool_result",
                        "tool_use_id": "task-1",
                        "content": detail
                    }
                ]
            }
        }),
        &mut session_id,
        &mut turn_state,
        &mut recorder,
    )
    .unwrap();

    let latest = recorder
        .parallel_agents
        .last()
        .expect("completed parallel agent update should be recorded");
    assert_eq!(latest.len(), 1);
    assert_eq!(latest[0].title, "Rust code review");
    assert_eq!(latest[0].source, ParallelAgentSource::Tool);
    assert_eq!(latest[0].status, ParallelAgentStatus::Completed);
    assert_eq!(
        latest[0].detail.as_deref(),
        Some("Reviewer found a batching bug in location smoothing.")
    );
    assert_eq!(
        recorder.subagent_results,
        vec![("Rust code review".to_owned(), detail.to_owned())]
    );
}

// Pins Claude task-result updates reclaiming an existing progress row as
// tool-sourced. This is a release-mode guard: a source mismatch must not
// silently preserve a delegation-routable id on a Claude Task row.
#[test]
fn claude_task_tool_result_resets_existing_non_tool_progress_source() {
    let mut turn_state = ClaudeTurnState {
        parallel_agent_group_key: Some("group-1".to_owned()),
        parallel_agent_order: vec!["task-1".to_owned()],
        parallel_agents: HashMap::from([(
            "task-1".to_owned(),
            ParallelAgentProgress {
                detail: Some("Running".to_owned()),
                id: "task-1".to_owned(),
                source: ParallelAgentSource::Delegation,
                status: ParallelAgentStatus::Running,
                title: "Task agent".to_owned(),
            },
        )]),
        pending_tools: HashMap::from([(
            "task-1".to_owned(),
            ClaudeToolUse {
                command: None,
                description: Some("Rust code review".to_owned()),
                file_path: None,
                name: "Task".to_owned(),
                subagent_type: Some("general-purpose".to_owned()),
                run_in_background: false,
            },
        )]),
        ..ClaudeTurnState::default()
    };
    let mut recorder = TestRecorder::default();
    let mut session_id = None;

    handle_claude_event(
        &json!({
            "type": "user",
            "message": {
                "content": [
                    {
                        "type": "tool_result",
                        "tool_use_id": "task-1",
                        "content": "Reviewer finished."
                    }
                ]
            }
        }),
        &mut session_id,
        &mut turn_state,
        &mut recorder,
    )
    .unwrap();

    let latest = recorder
        .parallel_agents
        .last()
        .expect("parallel agent source repair should be recorded");
    assert_eq!(latest.len(), 1);
    assert_eq!(latest[0].id, "task-1");
    assert_eq!(latest[0].source, ParallelAgentSource::Tool);
    assert_eq!(latest[0].status, ParallelAgentStatus::Completed);
    assert_eq!(
        turn_state
            .parallel_agents
            .get("task-1")
            .expect("task row should remain")
            .source,
        ParallelAgentSource::Tool,
    );
}

// Pins `handle_claude_task_tool_error` flipping the progress entry to
// `Error` with the first failure line as the preview detail, while handing
// the full multi-line payload (stack trace and all) to the recorder via
// `push_subagent_result`. Guards against failure diagnostics being
// truncated to the preview or dropped entirely, which would hide the real
// cause of the sub-agent failure from the user.
#[test]
fn claude_task_tool_error_records_full_failure_detail() {
    let mut turn_state = ClaudeTurnState::default();
    let mut recorder = TestRecorder::default();
    let mut session_id = None;

    handle_claude_event(
        &json!({
            "type": "assistant",
            "message": {
                "content": [
                    {
                        "type": "tool_use",
                        "id": "task-1",
                        "name": "Task",
                        "input": {
                            "description": "Rust code review",
                            "subagent_type": "general-purpose"
                        }
                    }
                ]
            }
        }),
        &mut session_id,
        &mut turn_state,
        &mut recorder,
    )
    .unwrap();

    let detail = "Reviewer failed to parse the diff.\nStack trace line 1\nStack trace line 2";
    handle_claude_event(
        &json!({
            "type": "user",
            "message": {
                "content": [
                    {
                        "type": "tool_result",
                        "tool_use_id": "task-1",
                        "is_error": true,
                        "content": detail
                    }
                ]
            }
        }),
        &mut session_id,
        &mut turn_state,
        &mut recorder,
    )
    .unwrap();

    let latest = recorder
        .parallel_agents
        .last()
        .expect("errored parallel agent update should be recorded");
    assert_eq!(latest.len(), 1);
    assert_eq!(latest[0].title, "Rust code review");
    assert_eq!(latest[0].status, ParallelAgentStatus::Error);
    assert_eq!(
        latest[0].detail.as_deref(),
        Some("Reviewer failed to parse the diff.")
    );
    assert_eq!(
        recorder.subagent_results,
        vec![("Rust code review".to_owned(), detail.to_owned())]
    );
}

// Pins `handle_claude_task_tool_error` substituting the literal "Task
// failed." string when the tool_result has `is_error: true` but an empty
// content body — used both for the progress detail and for
// `push_subagent_result`. Guards against empty-detail errors producing an
// empty subagent result bubble or a parallel agent card that shows no
// reason for the failure.
#[test]
fn claude_task_tool_error_without_detail_records_fallback_failure_message() {
    let mut turn_state = ClaudeTurnState::default();
    let mut recorder = TestRecorder::default();
    let mut session_id = None;

    handle_claude_event(
        &json!({
            "type": "assistant",
            "message": {
                "content": [
                    {
                        "type": "tool_use",
                        "id": "task-1",
                        "name": "Task",
                        "input": {
                            "description": "Rust code review",
                            "subagent_type": "general-purpose"
                        }
                    }
                ]
            }
        }),
        &mut session_id,
        &mut turn_state,
        &mut recorder,
    )
    .unwrap();

    handle_claude_event(
        &json!({
            "type": "user",
            "message": {
                "content": [
                    {
                        "type": "tool_result",
                        "tool_use_id": "task-1",
                        "is_error": true,
                        "content": ""
                    }
                ]
            }
        }),
        &mut session_id,
        &mut turn_state,
        &mut recorder,
    )
    .unwrap();

    let latest = recorder
        .parallel_agents
        .last()
        .expect("errored parallel agent update should be recorded");
    assert_eq!(latest.len(), 1);
    assert_eq!(latest[0].status, ParallelAgentStatus::Error);
    assert_eq!(latest[0].detail.as_deref(), Some("Task failed."));
    assert_eq!(
        recorder.subagent_results,
        vec![("Rust code review".to_owned(), "Task failed.".to_owned())]
    );
}

// Pins `handle_claude_streamed_text` reconciling a short stream ("Hello")
// with a longer final assistant text ("Hello there.") arriving after
// `message_stop`, by appending the missing " there." suffix to the open
// bubble so the transcript ends up with the full final text in a single
// `Message::Text`. Guards against lost trailing words when Claude flushes
// the full payload only in the post-`message_stop` `assistant` envelope.
#[test]
fn claude_streamed_text_appends_missing_final_suffix_after_message_stop() {
    let state = test_app_state();
    let session_id = test_session_id(&state, Agent::Claude);
    let mut recorder = SessionRecorder::new(state.clone(), session_id.clone());
    let mut turn_state = ClaudeTurnState::default();
    let mut external_session_id = None;

    handle_claude_event(
        &json!({
            "type": "stream_event",
            "event": {
                "type": "content_block_delta",
                "delta": {
                    "text": "Hello"
                }
            }
        }),
        &mut external_session_id,
        &mut turn_state,
        &mut recorder,
    )
    .unwrap();
    handle_claude_event(
        &json!({
            "type": "stream_event",
            "event": {
                "type": "message_stop"
            }
        }),
        &mut external_session_id,
        &mut turn_state,
        &mut recorder,
    )
    .unwrap();
    handle_claude_event(
        &json!({
            "type": "assistant",
            "message": {
                "content": [
                    {
                        "type": "text",
                        "text": "Hello there."
                    }
                ]
            }
        }),
        &mut external_session_id,
        &mut turn_state,
        &mut recorder,
    )
    .unwrap();
    handle_claude_event(
        &json!({
            "type": "result",
            "is_error": false
        }),
        &mut external_session_id,
        &mut turn_state,
        &mut recorder,
    )
    .unwrap();

    let snapshot = state.full_snapshot();
    let session = snapshot
        .sessions
        .iter()
        .find(|session| session.id == session_id)
        .expect("Claude session should exist");

    assert_eq!(session.messages.len(), 1);
    assert!(matches!(
        session.messages.first(),
        Some(Message::Text { text, .. }) if text == "Hello there."
    ));
}

// Pins `handle_claude_streamed_text` recognizing that the final assistant
// text exactly matches the already-streamed buffer and skipping the append,
// so the transcript keeps a single `Message::Text` rather than duplicating
// the full line. Guards against doubled assistant text in the bubble when
// Claude's post-`message_stop` payload restates the complete streamed body
// verbatim.
#[test]
fn claude_streamed_text_skips_duplicate_final_text_after_message_stop() {
    let state = test_app_state();
    let session_id = test_session_id(&state, Agent::Claude);
    let mut recorder = SessionRecorder::new(state.clone(), session_id.clone());
    let mut turn_state = ClaudeTurnState::default();
    let mut external_session_id = None;

    handle_claude_event(
        &json!({
            "type": "stream_event",
            "event": {
                "type": "content_block_delta",
                "delta": {
                    "text": "Hello there."
                }
            }
        }),
        &mut external_session_id,
        &mut turn_state,
        &mut recorder,
    )
    .unwrap();
    handle_claude_event(
        &json!({
            "type": "stream_event",
            "event": {
                "type": "message_stop"
            }
        }),
        &mut external_session_id,
        &mut turn_state,
        &mut recorder,
    )
    .unwrap();
    handle_claude_event(
        &json!({
            "type": "assistant",
            "message": {
                "content": [
                    {
                        "type": "text",
                        "text": "Hello there."
                    }
                ]
            }
        }),
        &mut external_session_id,
        &mut turn_state,
        &mut recorder,
    )
    .unwrap();
    handle_claude_event(
        &json!({
            "type": "result",
            "is_error": false
        }),
        &mut external_session_id,
        &mut turn_state,
        &mut recorder,
    )
    .unwrap();

    let snapshot = state.full_snapshot();
    let session = snapshot
        .sessions
        .iter()
        .find(|session| session.id == session_id)
        .expect("Claude session should exist");

    assert_eq!(session.messages.len(), 1);
    assert!(matches!(
        session.messages.first(),
        Some(Message::Text { text, .. }) if text == "Hello there."
    ));
}

// Pins `handle_claude_streamed_text` calling `replace_streaming_text` when
// the final assistant body ("Final answer.") is not a prefix-extension of
// the streamed draft ("Draft answer."), so the bubble is rewritten in
// place to the authoritative final text. Guards against TermAl keeping a
// stale early draft (or concatenating draft+final) when Claude rewrites
// its own in-flight text.
#[test]
fn claude_streamed_text_replaces_divergent_final_text() {
    let state = test_app_state();
    let session_id = test_session_id(&state, Agent::Claude);
    let mut recorder = SessionRecorder::new(state.clone(), session_id.clone());
    let mut turn_state = ClaudeTurnState::default();
    let mut external_session_id = None;

    handle_claude_event(
        &json!({
            "type": "stream_event",
            "event": {
                "type": "content_block_delta",
                "delta": {
                    "text": "Draft answer."
                }
            }
        }),
        &mut external_session_id,
        &mut turn_state,
        &mut recorder,
    )
    .unwrap();

    handle_claude_event(
        &json!({
            "type": "assistant",
            "message": {
                "content": [
                    {
                        "type": "text",
                        "text": "Final answer."
                    }
                ]
            }
        }),
        &mut external_session_id,
        &mut turn_state,
        &mut recorder,
    )
    .unwrap();

    handle_claude_event(
        &json!({
            "type": "result",
            "is_error": false
        }),
        &mut external_session_id,
        &mut turn_state,
        &mut recorder,
    )
    .unwrap();

    let snapshot = state.full_snapshot();
    let session = snapshot
        .sessions
        .iter()
        .find(|session| session.id == session_id)
        .expect("Claude session should exist");

    assert_eq!(session.messages.len(), 1);
    assert!(matches!(
        session.messages.first(),
        Some(Message::Text { text, .. }) if text == "Final answer."
    ));
}

// Pins the transcript boundary: `handle_claude_tool_use` arriving after a
// streamed text bubble has ended must close the text `Message` and start a
// fresh `Message::Command`, then a subsequent stream delta opens yet
// another text bubble — yielding three distinct messages (text, command,
// text) in order. Guards against follow-up tool calls or post-tool text
// being appended to an already-closed text bubble.
#[test]
fn claude_tool_use_after_streamed_text_starts_followup_in_new_message() {
    let state = test_app_state();
    let session_id = test_session_id(&state, Agent::Claude);
    let mut recorder = SessionRecorder::new(state.clone(), session_id.clone());
    let mut turn_state = ClaudeTurnState::default();
    let mut external_session_id = None;

    handle_claude_event(
        &json!({
            "type": "stream_event",
            "event": {
                "type": "content_block_delta",
                "delta": {
                    "text": "Hello"
                }
            }
        }),
        &mut external_session_id,
        &mut turn_state,
        &mut recorder,
    )
    .unwrap();
    handle_claude_event(
        &json!({
            "type": "stream_event",
            "event": {
                "type": "message_stop"
            }
        }),
        &mut external_session_id,
        &mut turn_state,
        &mut recorder,
    )
    .unwrap();
    handle_claude_event(
        &json!({
            "type": "assistant",
            "message": {
                "content": [
                    {
                        "type": "tool_use",
                        "id": "bash-1",
                        "name": "Bash",
                        "input": {
                            "command": "pwd"
                        }
                    }
                ]
            }
        }),
        &mut external_session_id,
        &mut turn_state,
        &mut recorder,
    )
    .unwrap();
    handle_claude_event(
        &json!({
            "type": "stream_event",
            "event": {
                "type": "content_block_delta",
                "delta": {
                    "text": "World"
                }
            }
        }),
        &mut external_session_id,
        &mut turn_state,
        &mut recorder,
    )
    .unwrap();
    handle_claude_event(
        &json!({
            "type": "result",
            "is_error": false
        }),
        &mut external_session_id,
        &mut turn_state,
        &mut recorder,
    )
    .unwrap();

    let snapshot = state.full_snapshot();
    let session = snapshot
        .sessions
        .iter()
        .find(|session| session.id == session_id)
        .expect("Claude session should exist");

    assert_eq!(session.messages.len(), 3);
    assert!(matches!(
        session.messages.first(),
        Some(Message::Text { text, .. }) if text == "Hello"
    ));
    assert!(matches!(
        session.messages.get(1),
        Some(Message::Command {
            command,
            output,
            status,
            ..
        }) if command == "pwd" && output.is_empty() && *status == CommandStatus::Running
    ));
    assert!(matches!(
        session.messages.get(2),
        Some(Message::Text { text, .. }) if text == "World"
    ));
}

// Pins what a Bash result tells the recorder about the command's end, which
// Engram test evidence relies on: success without an exit status, the exit
// code Claude prints on failure, a background launch that has not finished,
// and a denied call that will never report an end. Guards against a handler
// that stops passing these through while the mapping itself stays tested.
#[test]
fn claude_bash_results_report_how_each_command_ended() {
    let mut turn_state = ClaudeTurnState::default();
    let mut recorder = TestRecorder::default();
    let mut session_id = None;
    let mut event = |payload: Value, recorder: &mut TestRecorder| {
        handle_claude_event(&payload, &mut session_id, &mut turn_state, recorder).unwrap();
    };
    for (id, background) in [
        ("bash-ok", false),
        ("bash-failed", false),
        ("bash-background", true),
        ("bash-denied", false),
    ] {
        event(
            json!({
                "type": "assistant",
                "message": {"content": [{
                    "type": "tool_use",
                    "id": id,
                    "name": "Bash",
                    "input": {"command": "cargo test", "run_in_background": background}
                }]}
            }),
            &mut recorder,
        );
    }
    // A call that shows only its description names no command line.
    event(
        json!({
            "type": "assistant",
            "message": {"content": [{
                "type": "tool_use",
                "id": "bash-described",
                "name": "Bash",
                "input": {"description": "cargo test"}
            }]}
        }),
        &mut recorder,
    );
    for (id, is_error, content) in [
        ("bash-ok", false, "test result: ok. 3 passed"),
        ("bash-failed", true, "Exit code 101\nerror: test failed"),
        ("bash-background", false, "Command running in background"),
        (
            "bash-denied",
            true,
            "Claude requested permissions to use Bash, but you haven't granted it yet.",
        ),
    ] {
        event(
            json!({
                "type": "user",
                "message": {"content": [{
                    "type": "tool_result",
                    "tool_use_id": id,
                    "is_error": is_error,
                    "content": content
                }]}
            }),
            &mut recorder,
        );
    }

    assert_eq!(
        recorder.command_exits,
        [
            ("bash-ok".to_owned(), EngramCommandExit::ReportedSuccess),
            ("bash-failed".to_owned(), EngramCommandExit::Code(101)),
            ("bash-background".to_owned(), EngramCommandExit::NotFinished),
        ]
    );
    assert_eq!(recorder.abandoned_commands, ["bash-denied"]);
    let ran = |id: &str| {
        recorder
            .command_starts
            .iter()
            .find(|(key, _, _)| key == id)
            .map(|(_, ran, cwd)| (ran.clone(), cwd.clone()))
    };
    assert_eq!(ran("bash-ok"), Some((Some("cargo test".to_owned()), None)));
    assert_eq!(
        ran("bash-described"),
        Some((None, None)),
        "the description stands in for the command line only as a label"
    );
}

// Pins `handle_claude_result` draining `pending_tools` so that a
// tool_result envelope arriving after the turn's `result` is silently
// discarded rather than mutating a recorded command — the Running Bash
// command keeps its original empty output and `Running` status. Guards
// against stray late tool-result frames from Claude retroactively
// rewriting a completed turn's transcript.
#[test]
fn claude_result_clears_pending_tools_and_ignores_late_tool_results() {
    let mut turn_state = ClaudeTurnState::default();
    let mut recorder = TestRecorder::default();
    let mut session_id = None;

    handle_claude_event(
        &json!({
            "type": "assistant",
            "message": {
                "content": [
                    {
                        "type": "tool_use",
                        "id": "bash-1",
                        "name": "Bash",
                        "input": {
                            "command": "pwd"
                        }
                    }
                ]
            }
        }),
        &mut session_id,
        &mut turn_state,
        &mut recorder,
    )
    .unwrap();
    handle_claude_event(
        &json!({
            "type": "result",
            "is_error": false
        }),
        &mut session_id,
        &mut turn_state,
        &mut recorder,
    )
    .unwrap();

    assert!(turn_state.pending_tools.is_empty());

    handle_claude_event(
        &json!({
            "type": "user",
            "message": {
                "content": [
                    {
                        "type": "tool_result",
                        "tool_use_id": "bash-1",
                        "content": "/tmp/late"
                    }
                ]
            }
        }),
        &mut session_id,
        &mut turn_state,
        &mut recorder,
    )
    .unwrap();

    assert_eq!(
        recorder.commands,
        vec![("pwd".to_owned(), String::new(), CommandStatus::Running)]
    );
}

// Pins `handle_claude_result` resetting the recorder's command-id keying
// between turns so a second turn reusing the same `tool_use_id` ("bash-1")
// registers a fresh command rather than overwriting the prior turn's
// completed Bash message — both commands end up persisted with their own
// output and `Success` status. Guards against cross-turn id collisions
// merging two independent Bash invocations into one transcript entry.
#[test]
fn claude_result_resets_recorder_command_keys_between_turns() {
    let state = test_app_state();
    let session_id = test_session_id(&state, Agent::Claude);
    let mut recorder = SessionRecorder::new(state.clone(), session_id.clone());
    let mut turn_state = ClaudeTurnState::default();
    let mut external_session_id = None;

    for (command, output) in [("pwd", "/tmp/one"), ("git status", "working tree clean")] {
        handle_claude_event(
            &json!({
                "type": "assistant",
                "message": {
                    "content": [
                        {
                            "type": "tool_use",
                            "id": "bash-1",
                            "name": "Bash",
                            "input": {
                                "command": command
                            }
                        }
                    ]
                }
            }),
            &mut external_session_id,
            &mut turn_state,
            &mut recorder,
        )
        .unwrap();
        handle_claude_event(
            &json!({
                "type": "user",
                "message": {
                    "content": [
                        {
                            "type": "tool_result",
                            "tool_use_id": "bash-1",
                            "content": output
                        }
                    ]
                }
            }),
            &mut external_session_id,
            &mut turn_state,
            &mut recorder,
        )
        .unwrap();
        handle_claude_event(
            &json!({
                "type": "result",
                "is_error": false
            }),
            &mut external_session_id,
            &mut turn_state,
            &mut recorder,
        )
        .unwrap();
    }

    let snapshot = state.full_snapshot();
    let session = snapshot
        .sessions
        .iter()
        .find(|session| session.id == session_id)
        .expect("Claude session should exist");
    let commands = session
        .messages
        .iter()
        .filter_map(|message| match message {
            Message::Command {
                command,
                output,
                status,
                ..
            } => Some((command.clone(), output.clone(), *status)),
            _ => None,
        })
        .collect::<Vec<_>>();

    assert_eq!(
        commands,
        vec![
            (
                "pwd".to_owned(),
                "/tmp/one".to_owned(),
                CommandStatus::Success
            ),
            (
                "git status".to_owned(),
                "working tree clean".to_owned(),
                CommandStatus::Success
            ),
        ]
    );
}
