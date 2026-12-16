//! Structured delegated-review result protocol coverage.
//!
//! These tests keep prompt injection, typed submission, durable recovery,
//! lifecycle promotion, and fail-closed behavior together at the protocol
//! boundary rather than coupling them to generic mailbox or delegation tests.

use super::delegation_support::{
    finish_delegation_child_with_assistant_text, install_delegation_codex_runtime,
    install_required_review_delegation, structured_review_request,
    test_app_state_with_drained_delegation_codex_runtime,
};
use super::mailboxes::mailbox_test_state;
use super::*;

fn structured_review_test_app_state() -> AppState {
    test_app_state_with_drained_delegation_codex_runtime("structured-review-test-runtime")
}

#[test]
fn structured_review_snapshots_workspace_observations_without_attribution() {
    let (state, _root_sender_id, parent) = mailbox_test_state();
    let (delegation_id, child_id) = install_required_review_delegation(&state, &parent);
    let observe = |path: &str| {
        let mut inner = state.inner.lock().unwrap();
        let index = inner.find_session_index(&child_id).unwrap();
        let id = inner.next_message_id();
        push_message_on_record(
            &mut inner.sessions[index],
            Message::FileChanges {
                id,
                timestamp: stamp_now(),
                author: Author::Assistant,
                title: "Observed workspace changes".to_owned(),
                files: vec![FileChangeSummaryEntry {
                    path: path.to_owned(),
                    kind: WorkspaceFileChangeKind::Modified,
                }],
            },
        );
    };
    observe(".tmp/peer/src/lib.rs");
    state
        .submit_delegation_review_result(&child_id, structured_review_request())
        .unwrap();
    finish_delegation_child_with_assistant_text(&state, &child_id, "Finished review.");
    state
        .refresh_delegation_for_child_session(&child_id)
        .unwrap();

    let persisted = load_state(state.persistence_path.as_path())
        .unwrap()
        .unwrap();
    let saved = persisted
        .delegations
        .iter()
        .find(|d| d.id == delegation_id)
        .unwrap();
    let result = saved.result.as_ref().unwrap();
    assert!(result.changed_files.is_empty());
    assert_eq!(result.observed_workspace_changes, [".tmp/peer/src/lib.rs"]);
    assert_eq!(result.summary, "One medium issue found.");
    assert_eq!(result.findings.len(), 1);

    observe("after-review.rs");
    let packet = state
        .get_delegation_result(&parent, &delegation_id)
        .unwrap();
    assert_eq!(
        packet.result.observed_workspace_changes,
        [".tmp/peer/src/lib.rs"]
    );
    assert!(packet.result.changed_files.is_empty());
}

#[test]
fn delegation_terminal_paths_preserve_pending_watcher_observations() {
    for terminal_path in [
        "child removal",
        "parent removal",
        "structured removal",
        "failure",
        "cancel",
        "missing result",
    ] {
        for read_only in [true, false] {
            let (state, _sender, parent) = mailbox_test_state();
            state.select_test_scripted_engram_budget_clock();
            let (id, child) = install_required_review_delegation(&state, &parent);
            let root = state.persistence_path.parent().unwrap().to_path_buf();
            let path = root.join("peer-change.rs").to_string_lossy().into_owned();
            {
                let mut inner = state.inner.lock().unwrap();
                let index = inner.find_session_index(&child).unwrap();
                let record = &mut inner.sessions[index];
                record.session.workdir = root.to_string_lossy().into_owned();
                record.session.status = SessionStatus::Active;
                record.active_turn_start_message_count = Some(record.session.messages.len());
                if !read_only {
                    let index = inner.find_delegation_index(&id).unwrap();
                    inner.delegations[index].write_policy = DelegationWritePolicy::SharedWorktree {
                        owned_paths: vec![".".to_owned()],
                    };
                }
            }
            state.record_active_turn_file_changes(&[WorkspaceFileChangeEvent {
                path: path.clone(),
                kind: WorkspaceFileChangeKind::Modified,
                root_path: None,
                session_id: Some(child.clone()),
                mtime_ms: None,
                size_bytes: None,
            }]);
            {
                let inner = state.inner.lock().unwrap();
                let index = inner.find_session_index(&child).unwrap();
                assert!(
                    inner.sessions[index]
                        .active_turn_file_changes
                        .contains_key(&path)
                );
                assert!(
                    child_workspace_observed_changes(&inner.sessions[index].session).is_empty()
                );
            }
            match terminal_path {
                "child removal" => {
                    state.kill_session(&child).unwrap();
                }
                "parent removal" => {
                    state.kill_session(&parent).unwrap();
                }
                "structured removal" => {
                    state
                        .submit_delegation_review_result(&child, structured_review_request())
                        .unwrap();
                    state.kill_session(&child).unwrap();
                }
                "missing result" => {
                    finish_delegation_child_with_assistant_text(&state, &child, "No typed result.");
                    state.refresh_delegation_for_child_session(&child).unwrap();
                }
                _ => {
                    let mut inner = state.inner.lock().unwrap();
                    let index = inner.find_delegation_index(&id).unwrap();
                    if terminal_path == "failure" {
                        mark_delegation_failed_locked(&mut inner, index, "runtime failed").unwrap();
                    } else {
                        mark_delegation_canceled_locked(&mut inner, index, None).unwrap();
                    }
                }
            }
            let inner = state.inner.lock().unwrap();
            let result = inner
                .delegations
                .iter()
                .find(|d| d.id == id)
                .unwrap()
                .result
                .as_ref()
                .unwrap();
            assert!(result.changed_files.is_empty(), "{terminal_path}");
            assert_eq!(
                result.observed_workspace_changes,
                if read_only { vec![path] } else { vec![] },
                "{terminal_path}, readOnly={read_only}"
            );
            assert_eq!(result.observed_workspace_changes_omitted, 0);
        }
    }
}

#[test]
fn structured_review_bounds_observation_paths_and_accounts_for_omissions() {
    for path_suffix in ["x".to_owned(), "\u{1}".repeat(1000), "界".repeat(20_000)] {
        let (state, _sender, parent) = mailbox_test_state();
        state.select_test_scripted_engram_budget_clock();
        let (id, child) = install_required_review_delegation(&state, &parent);
        {
            let mut inner = state.inner.lock().unwrap();
            let index = inner.find_session_index(&child).unwrap();
            for n in 0..500 {
                inner.sessions[index].active_turn_file_changes.insert(
                    format!("{n:04}/{path_suffix}"),
                    WorkspaceFileChangeKind::Modified,
                );
            }
        }
        state
            .submit_delegation_review_result(&child, structured_review_request())
            .unwrap();
        state.kill_session(&child).unwrap();
        let result = state.get_delegation_result(&parent, &id).unwrap().result;
        assert!(result.changed_files.is_empty());
        assert!(result.observed_workspace_changes.len() <= MAX_DELEGATION_OBSERVED_PATHS);
        assert!(
            serde_json::to_vec(&result.observed_workspace_changes)
                .unwrap()
                .len()
                <= MAX_DELEGATION_OBSERVED_PATH_BYTES + 2
        );
        assert_eq!(
            result.observed_workspace_changes.len() + result.observed_workspace_changes_omitted,
            500
        );
        assert_eq!(result.summary, "One medium issue found.");
        assert_eq!(result.findings.len(), 1);
        // Repeated legacy-compatible reads must not count omitted paths twice.
        assert_eq!(
            state.get_delegation_result(&parent, &id).unwrap().result,
            result
        );
    }
}

#[test]
fn structured_result_is_durable_before_child_archive_and_active_review_is_not_released() {
    let (state, _root_sender_id, parent) = mailbox_test_state();
    let (delegation_id, child_id) = install_required_review_delegation(&state, &parent);
    let (runtime, input_rx, process) = test_shared_codex_runtime("structured-release-order");
    install_single_wire_codex_fixture(&state, Some(runtime.clone()));
    {
        let mut inner = state.inner.lock().unwrap();
        let index = inner.find_session_index(&child_id).unwrap();
        let child = &mut inner.sessions[index];
        child.runtime = SessionRuntime::Codex(CodexRuntimeHandle {
            runtime_id: runtime.runtime_id.clone(),
            input_tx: runtime.input_tx.clone(),
            process,
            shared_session: Some(SharedCodexSessionHandle {
                runtime,
                session_id: child_id.clone(),
            }),
        });
        child.session.status = SessionStatus::Active;
    }
    state
        .set_external_session_id(&child_id, "structured-thread".to_owned())
        .unwrap();
    state
        .submit_delegation_review_result(&child_id, structured_review_request())
        .unwrap();
    state
        .refresh_delegation_for_child_session(&child_id)
        .unwrap();
    assert!(
        input_rx.try_recv().is_err(),
        "an active review must keep its tools even after submitting"
    );
    finish_delegation_child_with_assistant_text(&state, &child_id, "Finished review.");
    state
        .refresh_delegation_for_child_session(&child_id)
        .unwrap();
    let command = recv_within_guard(&input_rx, "durable terminal review archive")
        .expect("terminal review enqueued archive");
    let CodexRuntimeCommand::JsonRpcRequest {
        method,
        response_tx,
        ..
    } = command
    else {
        panic!("archive expected")
    };
    assert_eq!(method, "thread/archive");
    let persisted = load_state(state.persistence_path.as_path())
        .unwrap()
        .unwrap();
    let delegation = persisted
        .delegations
        .iter()
        .find(|record| record.id == delegation_id)
        .unwrap();
    assert_eq!(
        delegation.review_result_schema_version,
        Some(DELEGATION_REVIEW_RESULT_SCHEMA_VERSION)
    );
    assert_eq!(
        delegation.result.as_ref().unwrap().summary,
        "One medium issue found."
    );
    response_tx.send(Ok(json!({}))).unwrap();
    assert_eq!(
        state
            .wait_for_codex_child_release(&child_id)
            .unwrap()
            .unwrap(),
        CodexReleaseOutcome::Archived
    );
}

#[test]
fn reviewer_delegation_prompt_injects_termal_owned_result_protocol() {
    let record = DelegationRecord {
        original_project_id: None,
        project_basis_recorded: false,
        id: "delegation-marker-test".to_owned(),
        parent_session_id: "session-parent".to_owned(),
        child_session_id: "session-child".to_owned(),
        mode: DelegationMode::Reviewer,
        status: DelegationStatus::Running,
        title: "Marker Test".to_owned(),
        prompt: "Run this repository's own review command.".to_owned(),
        cwd: "/tmp/termal-marker-test".to_owned(),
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
        review_result_submission_attempt: 1,
        acceptance_evaluation: None,
        attempt: DelegationAttemptState::default(),
    };
    let prompt = build_delegation_prompt(&record);
    assert!(prompt.contains("Read-only startup recovery required by project instructions"));
    assert!(prompt.contains("Do not mutate the tracker or query it to reconcile review findings"));
    assert!(prompt.contains("the parent owns that work"));

    assert!(
        prompt.contains(DELEGATED_CHILD_SESSION_MARKER),
        "delegation runtime prompt must expose the delegated-session marker"
    );
    assert!(
        prompt.contains("TERMAL_STRUCTURED_REVIEW_RESULT_V1"),
        "TermAl must inject the structured result protocol independently of repository commands"
    );
    assert!(
        prompt.contains("TermAl control plane, not a workspace mutation"),
        "the built-in protocol must distinguish control-plane delivery from workspace writes"
    );
    assert!(
        prompt.contains("termal_submit_review_result"),
        "TermAl must tell every reviewer child how to submit the typed result"
    );
}

#[test]
fn non_reviewer_delegation_prompt_does_not_inject_review_result_protocol() {
    let record = DelegationRecord {
        original_project_id: None,
        project_basis_recorded: false,
        id: "delegation-explorer-prompt".to_owned(),
        parent_session_id: "session-parent".to_owned(),
        child_session_id: "session-child".to_owned(),
        mode: DelegationMode::Explorer,
        status: DelegationStatus::Running,
        title: "Explorer".to_owned(),
        prompt: "Inspect one subsystem.".to_owned(),
        cwd: "/tmp/termal-explorer".to_owned(),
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

    let prompt = build_delegation_prompt(&record);
    assert!(!prompt.contains("TERMAL_STRUCTURED_REVIEW_RESULT_V1"));
    assert!(!prompt.contains("termal_submit_review_result"));
}

#[test]
fn reviewer_spawn_requires_structured_result_without_repository_prompt_marker() {
    let state = structured_review_test_app_state();
    let parent_session_id = test_session_id(&state, Agent::Codex);
    let created = state
        .create_read_only_delegation(
            &parent_session_id,
            CreateDelegationRequest {
                prompt: "Use the repository's review workflow.".to_owned(),
                title: Some("Repository-owned review".to_owned()),
                cwd: None,
                agent: Some(Agent::Codex),
                model: None,
                mode: Some(DelegationMode::Reviewer),
                write_policy: Some(DelegationWritePolicy::ReadOnly),
            },
        )
        .expect("reviewer delegation should be created");

    let inner = state.inner.lock().expect("state mutex poisoned");
    let delegation = inner
        .delegations
        .iter()
        .find(|record| record.id == created.delegation.id)
        .expect("delegation should exist");
    assert_eq!(delegation.mode, DelegationMode::Reviewer);
    assert_eq!(delegation.review_result_submission_attempt, 1);
    drop(inner);
    assert!(state.delegation_control_plane_capability_allowed(
        &created.delegation.child_session_id,
        DelegationControlPlaneCapability::SubmitReviewResult,
    ));

    let _ = fs::remove_file(state.persistence_path.as_path());
}

#[test]
fn codex_reviewer_auto_accepts_only_authorized_review_result_control_plane_request() {
    let state = structured_review_test_app_state();
    let parent_session_id = test_session_id(&state, Agent::Codex);
    let created = state
        .create_read_only_delegation(
            &parent_session_id,
            CreateDelegationRequest {
                prompt: "Review the current changes.".to_owned(),
                title: Some("Control-plane review".to_owned()),
                cwd: None,
                agent: Some(Agent::Codex),
                model: None,
                mode: Some(DelegationMode::Reviewer),
                write_policy: Some(DelegationWritePolicy::ReadOnly),
            },
        )
        .expect("reviewer delegation should be created");
    let request = json!({
        "id": "review-submit-approval",
        "params": {
            "threadId": "thread-reviewer",
            "turnId": "turn-reviewer",
            "serverName": TERMAL_DELEGATION_MCP_SERVER_NAME,
            "mode": "form",
            "message": "Approval copy is not part of the authorization contract.",
            "requestedSchema": {
                "type": "object",
                "properties": {},
                "additionalProperties": false
            },
            "_meta": {
                "codex_approval_kind": "mcp_tool_call",
                "tool_description": TERMAL_SUBMIT_REVIEW_RESULT_TOOL_DESCRIPTION,
                "tool_params": { "schemaVersion": 1 }
            }
        }
    });
    let (input_tx, input_rx) = mpsc::channel();

    assert!(
        try_auto_respond_delegation_control_plane_request(
            "mcpServer/elicitation/request",
            &request,
            &state,
            &created.delegation.child_session_id,
            &input_tx,
        )
        .expect("authorized control-plane request should be handled")
    );
    let response = recv_within_guard(
        &input_rx,
        "Codex should receive an automatic control-plane response",
    )
    .expect("Codex should receive an automatic control-plane response");
    assert!(matches!(
        response,
        CodexRuntimeCommand::JsonRpcResponse {
            response: CodexJsonRpcResponseCommand {
                request_id,
                payload: CodexJsonRpcResponsePayload::Result(result),
            }
        } if request_id == json!("review-submit-approval")
            && result == json!({ "action": "accept", "content": {} })
    ));

    let mut unrelated = request;
    unrelated["params"]["_meta"]["tool_description"] = json!("Different tool");
    assert!(
        !try_auto_respond_delegation_control_plane_request(
            "mcpServer/elicitation/request",
            &unrelated,
            &state,
            &created.delegation.child_session_id,
            &input_tx,
        )
        .expect("unrelated MCP request should remain interactive")
    );

    let _ = fs::remove_file(state.persistence_path.as_path());
}

#[test]
fn delegation_review_retry_accepts_the_persisted_legacy_projection() {
    let (state, _root_sender_id, parent_session_id) = mailbox_test_state();
    let (delegation_id, child_session_id) =
        install_required_review_delegation(&state, &parent_session_id);
    let mut request = structured_review_request();
    request.notes = vec!["Inspected only Rust sources; frontend was not verified".to_owned()];
    let first = state
        .submit_delegation_review_result(&child_session_id, request.clone())
        .unwrap();
    let legacy_notes = vec![
        request.notes[0].clone(),
        "Inspected src/example.rs".to_owned(),
    ];
    {
        let mut inner = state.inner.lock().unwrap();
        let record = inner
            .delegations
            .iter_mut()
            .find(|record| record.id == delegation_id)
            .unwrap();
        let result = record.submitted_review_result.as_mut().unwrap();
        result.files_inspected.clear();
        result.notes = legacy_notes.clone();
        result.notes.extend(
            request
                .suggested_tracker_updates
                .iter()
                .map(|note| format!("Suggested tracker update: {note}")),
        );
    }
    let retry = state
        .submit_delegation_review_result(&child_session_id, request)
        .unwrap();
    assert!(retry.duplicate);
    assert_eq!(retry.message_id, first.message_id);
    let inner = state.inner.lock().unwrap();
    let record = inner
        .delegations
        .iter()
        .find(|record| record.id == delegation_id)
        .unwrap();
    let result = record.submitted_review_result.as_ref().unwrap();
    assert!(
        result.files_inspected.is_empty(),
        "legacy prose must not be reclassified"
    );
    assert_eq!(&result.notes[..2], &legacy_notes);
}

#[test]
fn delegation_review_retry_rejects_results_different_from_both_projections() {
    for legacy in [false, true] {
        for changed_field in ["note", "file"] {
            let (state, _root_sender_id, parent_session_id) = mailbox_test_state();
            let (delegation_id, child_session_id) =
                install_required_review_delegation(&state, &parent_session_id);
            let mut request = structured_review_request();
            request.notes = vec!["Scope note".to_owned()];
            request.files_inspected = vec!["src/example.rs".to_owned()];
            request.suggested_tracker_updates.clear();
            state
                .submit_delegation_review_result(&child_session_id, request.clone())
                .unwrap();
            let corrupted = {
                let mut inner = state.inner.lock().unwrap();
                let record = inner
                    .delegations
                    .iter_mut()
                    .find(|record| record.id == delegation_id)
                    .unwrap();
                let result = record.submitted_review_result.as_mut().unwrap();
                if legacy {
                    result.files_inspected.clear();
                    result.notes.push("Inspected src/example.rs".to_owned());
                }
                if changed_field == "note" {
                    result.notes[0] = "Different scope note".to_owned();
                } else if legacy {
                    result.notes[1] = "Inspected src/different.rs".to_owned();
                } else {
                    result.files_inspected[0] = "src/different.rs".to_owned();
                }
                result.clone()
            };
            let error = state
                .submit_delegation_review_result(&child_session_id, request)
                .unwrap_err();
            assert_eq!(
                error.status,
                StatusCode::CONFLICT,
                "legacy={legacy}; changed={changed_field}"
            );
            assert_eq!(
                error.message,
                "delegation already submitted a different structured review result"
            );
            let inner = state.inner.lock().unwrap();
            let record = inner
                .delegations
                .iter()
                .find(|record| record.id == delegation_id)
                .unwrap();
            assert_eq!(record.submitted_review_result.as_ref(), Some(&corrupted));
        }
    }
}

#[test]
fn structured_review_result_uses_durable_mailbox_and_bypasses_prose_parser() {
    let (state, _root_sender_id, parent_session_id) = mailbox_test_state();
    let (delegation_id, child_session_id) =
        install_required_review_delegation(&state, &parent_session_id);

    let first = state
        .submit_delegation_review_result(&child_session_id, structured_review_request())
        .expect("structured result should be accepted");
    assert!(!first.duplicate);
    assert_eq!(first.notification_disposition, "durableButNotWoken");
    let duplicate = state
        .submit_delegation_review_result(&child_session_id, structured_review_request())
        .expect("an exact retry should be idempotent");
    assert!(duplicate.duplicate);
    assert_eq!(duplicate.message_id, first.message_id);

    let stored = state
        .mailbox_store
        .read_delegation_review_result_for_recovery(
            &child_session_id,
            &delegation_review_result_idempotency_key(&delegation_id, 1),
        )
        .expect("recovery lookup should succeed")
        .expect("the durable result envelope should remain available to recovery");
    assert_eq!(
        stored.topic.as_deref(),
        Some(DELEGATION_REVIEW_RESULT_TOPIC)
    );
    assert_eq!(
        stored.state_stamp.as_deref(),
        Some(format!("{delegation_id}:1").as_str())
    );
    let envelope: DelegationReviewMailboxResult =
        serde_json::from_str(&stored.body).expect("mailbox body should be strict JSON");
    assert_eq!(envelope.kind, DELEGATION_REVIEW_RESULT_KIND);
    assert_eq!(envelope.submission_attempt, 1);
    assert_eq!(envelope.findings.len(), 1);
    assert!(
        state
            .mailbox_store
            .wakeups_for_session(
                &parent_session_id,
                MailboxWakeupRecovery::AllUnreadAfterBoot,
            )
            .expect("boot recovery query should succeed")
            .is_empty(),
        "structured review transport must stay non-waking after restart"
    );

    {
        let inner = state.inner.lock().expect("state mutex poisoned");
        let parent = inner
            .sessions
            .iter()
            .find(|record| record.session.id == parent_session_id)
            .expect("parent should exist");
        assert!(
            parent.queued_prompts.is_empty(),
            "review-result transport must not wake the parent before fan-in"
        );
    }

    finish_delegation_child_with_assistant_text(
        &state,
        &child_session_id,
        "## Result\nStatus: completed\nSummary: One high issue exists.\nFindings:\n- None",
    );
    let result = state
        .get_delegation_result(&parent_session_id, &delegation_id)
        .expect("completed structured review should have a result")
        .result;
    assert_eq!(result.status, DelegationStatus::Completed);
    assert_eq!(result.summary, "One medium issue found.");
    assert_eq!(result.findings.len(), 1);
    assert_eq!(result.findings[0].severity, "Medium");
    assert_eq!(result.files_inspected, vec!["src/example.rs".to_owned()]);
    let inner = state.inner.lock().expect("state mutex poisoned");
    let record = inner
        .delegations
        .iter()
        .find(|record| record.id == delegation_id)
        .expect("delegation should remain persisted");
    assert_eq!(
        record.review_result_schema_version,
        Some(DELEGATION_REVIEW_RESULT_SCHEMA_VERSION)
    );
    drop(inner);

    {
        let mut inner = state.inner.lock().expect("state mutex poisoned");
        let index = inner
            .find_delegation_index(&delegation_id)
            .expect("delegation should exist");
        rearm_terminal_delegation_for_followup_locked(&mut inner, index)
            .expect("completed review should rearm");
        state.commit_locked(&mut inner).unwrap();
    }
    let mut followup_request = structured_review_request();
    followup_request.summary = "Follow-up review is clean.".to_owned();
    followup_request.findings.clear();
    let followup = state
        .submit_delegation_review_result(&child_session_id, followup_request)
        .expect("a rearmed review should receive a new idempotency scope");
    assert!(!followup.duplicate);
    assert_eq!(followup.sequence, first.sequence + 1);
    let followup_message = state
        .mailbox_store
        .read_delegation_review_result_for_recovery(
            &child_session_id,
            &delegation_review_result_idempotency_key(&delegation_id, 2),
        )
        .expect("follow-up recovery lookup should succeed")
        .expect("follow-up result envelope should be readable by recovery");
    assert_eq!(followup_message.message_id, followup.message_id);
    assert_eq!(
        followup_message.state_stamp.as_deref(),
        Some(format!("{delegation_id}:2").as_str())
    );
    finish_delegation_child_with_assistant_text(
        &state,
        &child_session_id,
        "## Result\nStatus: completed\nSummary: One high issue exists.\nFindings:\n- None",
    );
    let followup_result = state
        .get_delegation_result(&parent_session_id, &delegation_id)
        .expect("clean structured follow-up should complete")
        .result;
    assert_eq!(followup_result.summary, "Follow-up review is clean.");
    assert!(
        followup_result.findings.is_empty(),
        "an explicit empty structured list is the only clean authority"
    );
}

#[test]
fn structured_review_submission_rejects_a_rearmed_attempt_before_recording() {
    let (state, _root_sender_id, parent_session_id) = mailbox_test_state();
    let (_delegation_id, child_session_id) =
        install_required_review_delegation(&state, &parent_session_id);
    let submission = state
        .validate_delegation_review_submission(&child_session_id, structured_review_request())
        .expect("initial attempt should validate");

    {
        let mut inner = state.inner.lock().expect("state mutex poisoned");
        let index = inner
            .find_delegation_index_by_child_session_id(&child_session_id)
            .expect("delegation should exist");
        inner.delegations[index].review_result_submission_attempt += 1;
        state.commit_locked(&mut inner).unwrap();
    }

    let error = state
        .record_delegation_review_submission(&submission)
        .expect_err("an earlier attempt must not attach to a rearmed delegation");
    assert_eq!(error.status, StatusCode::CONFLICT);
    assert!(error.message.contains("submit a fresh structured result"));

    let inner = state.inner.lock().expect("state mutex poisoned");
    let record = inner
        .delegations
        .iter()
        .find(|record| record.child_session_id == child_session_id)
        .expect("delegation should remain available");
    assert!(record.submitted_review_result.is_none());
}

#[test]
fn concurrent_different_review_submissions_promote_the_mailbox_winner() {
    let (state, _root_sender_id, parent_session_id) = mailbox_test_state();
    let (delegation_id, child_session_id) =
        install_required_review_delegation(&state, &parent_session_id);

    // Validate both requests before either one reaches durable storage. This
    // pins the narrow race where two callers hold valid snapshots for the
    // same delegation attempt.
    let first_submission = state
        .validate_delegation_review_submission(&child_session_id, structured_review_request())
        .expect("first submission should validate");
    let mut different_request = structured_review_request();
    different_request.summary = "A different low issue found.".to_owned();
    different_request.findings[0].severity = "Low".to_owned();
    different_request.findings[0].message =
        "Only the payload stored in the mailbox may reach delegation state.".to_owned();
    let second_submission = state
        .validate_delegation_review_submission(&child_session_id, different_request)
        .expect("second submission should validate against the same attempt");

    let results =
        phase_sync::run_concurrently([first_submission, second_submission].into_iter().map(
            |submission| {
                let state = state.clone();
                move || state.persist_validated_delegation_review_submission(&submission)
            },
        ));

    let mut accepted = None;
    let mut rejected = None;
    for result in results {
        match result {
            Ok(receipt) => {
                assert!(accepted.replace(receipt).is_none(), "only one payload wins");
            }
            Err(error) => {
                assert!(rejected.replace(error).is_none(), "only one payload loses");
            }
        }
    }
    let accepted = accepted.expect("one payload should commit");
    let rejected = rejected.expect("the differing payload should conflict");
    assert_eq!(rejected.status, StatusCode::CONFLICT);
    assert!(rejected.message.contains("different mailbox message"));

    let stored_message = state
        .mailbox_store
        .read_delegation_review_result_for_recovery(
            &child_session_id,
            &delegation_review_result_idempotency_key(&delegation_id, 1),
        )
        .expect("recovery lookup should succeed")
        .expect("the winning mailbox envelope should be readable by recovery");
    assert_eq!(stored_message.message_id, accepted.message_id);
    let stored_envelope: DelegationReviewMailboxResult =
        serde_json::from_str(&stored_message.body).expect("stored envelope should be valid JSON");
    let expected_result = delegation_result_from_review_envelope(&stored_envelope);
    let inner = state.inner.lock().expect("state mutex poisoned");
    let record = inner
        .delegations
        .iter()
        .find(|record| record.child_session_id == child_session_id)
        .expect("delegation should remain available");
    assert_eq!(
        record.submitted_review_result.as_deref(),
        Some(&expected_result)
    );
}

#[test]
fn durable_review_envelope_repairs_terminal_observation_before_state_recording() {
    let (state, _root_sender_id, parent_session_id) = mailbox_test_state();
    let (delegation_id, child_session_id) =
        install_required_review_delegation(&state, &parent_session_id);
    let submission = state
        .validate_delegation_review_submission(&child_session_id, structured_review_request())
        .expect("review submission should validate");
    let input = MailboxAppendInput {
        sender_session_id: submission.child_session_id.clone(),
        sender_name: submission.sender_name.clone(),
        target_session_id: submission.parent_session_id.clone(),
        target_name: submission.target_name.clone(),
        body: serde_json::to_string(&submission.envelope).expect("review envelope should encode"),
        idempotency_key: delegation_review_result_idempotency_key(
            &submission.delegation_id,
            submission.submission_attempt,
        ),
        topic: Some(DELEGATION_REVIEW_RESULT_TOPIC.to_owned()),
        state_stamp: Some(format!(
            "{}:{}",
            submission.delegation_id, submission.submission_attempt
        )),
    };
    let appended = state
        .mailbox_store
        .append_delegation_review_result(&input)
        .expect("mailbox append should commit before the simulated interruption");
    drop(submission);
    state
        .mailbox_store
        .record_initial_dispatch_outcome(&appended.receipt.message_id, "durableButNotWoken")
        .expect("non-waking review envelope should finalize");

    finish_delegation_child_with_assistant_text(
        &state,
        &child_session_id,
        "Reviewer prose is not the authoritative result.",
    );
    {
        let mut inner = state.inner.lock().expect("state mutex poisoned");
        let index = inner
            .find_delegation_index(&delegation_id)
            .expect("delegation should exist");
        let delta = refresh_delegation_from_child_locked(&mut inner, index)
            .expect("terminal observation should initially fail closed");
        assert!(matches!(delta, DelegationLifecycleDelta::Failed { .. }));
        state.commit_locked(&mut inner).unwrap();
    }

    let result = state
        .get_delegation_result(&parent_session_id, &delegation_id)
        .expect("status read should recover and promote the durable envelope")
        .result;
    assert_eq!(result.status, DelegationStatus::Completed);
    assert_eq!(result.summary, "One medium issue found.");
    assert_eq!(result.findings.len(), 1);
    assert_eq!(result.findings[0].severity, "Medium");
    let inner = state.inner.lock().expect("state mutex poisoned");
    let record = inner
        .delegations
        .iter()
        .find(|record| record.id == delegation_id)
        .expect("delegation should remain available");
    assert_eq!(
        record.review_result_schema_version,
        Some(DELEGATION_REVIEW_RESULT_SCHEMA_VERSION)
    );
}

#[test]
fn durable_review_envelope_recovery_updates_byte_evicted_parent_card_and_retries_hydration_conflict()
 {
    let (state, _root_sender_id, parent_session_id) = mailbox_test_state();
    let (delegation_id, child_session_id) =
        install_required_review_delegation(&state, &parent_session_id);
    let original_card_id = {
        let mut inner = state.inner.lock().expect("state mutex poisoned");
        let index = inner
            .find_delegation_index(&delegation_id)
            .expect("delegation should exist");
        let delegation = inner.delegations[index].clone();
        let Some(ParentDelegationCardDelta::Created { message_id, .. }) =
            add_parent_delegation_card_locked(&mut inner, &delegation)
        else {
            panic!("parent delegation card should be created");
        };
        state.commit_locked(&mut inner).unwrap();
        message_id
    };

    // Persist a valid durable structured review envelope before simulated
    // interruption, then let terminal observation fail closed (updating the
    // parent card to Error).
    let submission = state
        .validate_delegation_review_submission(&child_session_id, structured_review_request())
        .expect("review submission should validate");
    let input = MailboxAppendInput {
        sender_session_id: submission.child_session_id.clone(),
        sender_name: submission.sender_name.clone(),
        target_session_id: submission.parent_session_id.clone(),
        target_name: submission.target_name.clone(),
        body: serde_json::to_string(&submission.envelope).expect("review envelope should encode"),
        idempotency_key: delegation_review_result_idempotency_key(
            &submission.delegation_id,
            submission.submission_attempt,
        ),
        topic: Some(DELEGATION_REVIEW_RESULT_TOPIC.to_owned()),
        state_stamp: Some(format!(
            "{}:{}",
            submission.delegation_id, submission.submission_attempt
        )),
    };
    let appended = state
        .mailbox_store
        .append_delegation_review_result(&input)
        .expect("mailbox append should commit before simulated interruption");
    drop(submission);
    state
        .mailbox_store
        .record_initial_dispatch_outcome(&appended.receipt.message_id, "durableButNotWoken")
        .expect("non-waking review envelope should finalize");
    finish_delegation_child_with_assistant_text(
        &state,
        &child_session_id,
        "Reviewer prose is not the authoritative result.",
    );
    {
        let mut inner = state.inner.lock().expect("state mutex poisoned");
        // Record a FileChanges observation on the reviewer child before the
        // provisional Failed settlement so it is snapshotted into the Failed
        // result, plus an indexed terminal test-run card so the child stays
        // in Retry (byte-trimming rather than full-cold trimming).
        let cidx = inner.find_session_index(&child_session_id).unwrap();
        let child = inner.session_mut_by_index(cidx).unwrap();
        push_message_on_record(
            child,
            Message::FileChanges {
                id: "child-observed-file-change".to_owned(),
                timestamp: stamp_now(),
                author: Author::Assistant,
                title: "Observed workspace changes".to_owned(),
                files: vec![FileChangeSummaryEntry {
                    path: "src/observed_before_trim.rs".to_owned(),
                    kind: WorkspaceFileChangeKind::Modified,
                }],
            },
        );
        inner.test_run_cards.insert(
            "test-review-child-terminal-card".to_owned(),
            TestRunCardRef {
                session_id: child_session_id.clone(),
                message_id: "child-terminal-card-msg".to_owned(),
                terminal: true,
                failure_detail_version: None,
                started_at: Some(stamp_now()),
            },
        );
        let index = inner
            .find_delegation_index(&delegation_id)
            .expect("delegation should exist");
        let delta = refresh_delegation_from_child_locked(&mut inner, index)
            .expect("terminal observation should initially fail closed");
        assert!(matches!(delta, DelegationLifecycleDelta::Failed { .. }));
        assert_eq!(
            inner.delegations[index]
                .result
                .as_ref()
                .expect("provisional failed result")
                .observed_workspace_changes,
            vec!["src/observed_before_trim.rs".to_owned()]
        );
        // Append oversized output + small tail on both the idle parent and
        // idle child so byte trimming evicts both the parent Error card and
        // the child FileChanges row while keeping them within the newest 64
        // messages.
        let cidx = inner.find_session_index(&child_session_id).unwrap();
        let child = inner.session_mut_by_index(cidx).unwrap();
        push_message_on_record(
            child,
            Message::Command {
                id: "review-child-oversized".to_owned(),
                timestamp: stamp_now(),
                author: Author::Assistant,
                command: "cargo test".to_owned(),
                command_language: Some("bash".to_owned()),
                output: "C".repeat(SESSION_IN_MEMORY_MESSAGE_MAX_BYTES + 64),
                output_language: Some("text".to_owned()),
                status: CommandStatus::Success,
            },
        );
        push_message_on_record(
            child,
            Message::Text {
                attachments: Vec::new(),
                id: "review-child-tail".to_owned(),
                timestamp: stamp_now(),
                author: Author::Assistant,
                text: "child tail after failed review".to_owned(),
                expanded_text: None,
                source: None,
            },
        );
        child.session.status = SessionStatus::Idle;
        let pidx = inner.find_session_index(&parent_session_id).unwrap();
        let parent = inner.session_mut_by_index(pidx).unwrap();
        push_message_on_record(
            parent,
            Message::Command {
                id: "review-recovery-oversized".to_owned(),
                timestamp: stamp_now(),
                author: Author::Assistant,
                command: "cargo test".to_owned(),
                command_language: Some("bash".to_owned()),
                output: "R".repeat(SESSION_IN_MEMORY_MESSAGE_MAX_BYTES + 64),
                output_language: Some("text".to_owned()),
                status: CommandStatus::Success,
            },
        );
        push_message_on_record(
            parent,
            Message::Text {
                attachments: Vec::new(),
                id: "review-recovery-tail".to_owned(),
                timestamp: stamp_now(),
                author: Author::Assistant,
                text: "parent tail after failed review".to_owned(),
                expanded_text: None,
                source: None,
            },
        );
        parent.session.status = SessionStatus::Idle;
        inner.finish_body_sequence_commits();
        persist_state(state.persistence_path.as_ref(), &inner).unwrap();
        let watermark = inner.last_mutation_stamp;
        inner.trim_persisted_session_tails(
            watermark,
            &[parent_session_id.clone(), child_session_id.clone()],
        );
        let pidx = inner.find_session_index(&parent_session_id).unwrap();
        assert!(
            inner.sessions[pidx].message_start_index > 0,
            "byte trimming should evict the failed parent card"
        );
        assert!(
            inner.sessions[pidx]
                .session
                .messages
                .iter()
                .all(|message| message.id() != original_card_id),
            "parent card must be cold before durable envelope recovery"
        );
        let cidx = inner.find_session_index(&child_session_id).unwrap();
        assert!(
            inner.sessions[cidx].message_start_index > 0,
            "byte trimming should evict the child FileChanges row"
        );
        assert!(
            inner.sessions[cidx]
                .session
                .messages
                .iter()
                .all(|message| message.id() != "child-observed-file-change"),
            "child FileChanges row must be cold before durable envelope recovery"
        );
    }

    // A concurrent mutation on the parent while reading SQLite causes a
    // hydration conflict: recovery must NOT swallow it as obsolete or record a
    // probe miss, leaving the durable envelope retryable.
    let hook_state = state.clone();
    let hook_parent = parent_session_id.clone();
    crate::cold_transcript::TEST_BEFORE_INSTALL_COLD_WINDOW.with(|slot| {
        *slot.borrow_mut() = Some(Box::new(move || {
            let mut inner = hook_state.inner.lock().expect("state mutex poisoned");
            let pidx = inner.find_session_index(&hook_parent).unwrap();
            let parent = inner.session_mut_by_index(pidx).unwrap();
            push_message_on_record(
                parent,
                Message::Text {
                    attachments: Vec::new(),
                    id: "review-recovery-concurrent-edit".to_owned(),
                    timestamp: stamp_now(),
                    author: Author::Assistant,
                    text: "concurrent edit during hydration".to_owned(),
                    expanded_text: None,
                    source: None,
                },
            );
            inner.finish_body_sequence_commits();
            persist_state(hook_state.persistence_path.as_ref(), &inner).unwrap();
        }));
    });
    let Err(conflict) = state.get_delegation_result(&parent_session_id, &delegation_id) else {
        panic!("hydration conflict must surface for retry instead of being swallowed");
    };
    assert_eq!(conflict.status, StatusCode::CONFLICT);
    {
        let inner = state.inner.lock().expect("state mutex poisoned");
        let record = inner
            .delegations
            .iter()
            .find(|record| record.id == delegation_id)
            .expect("delegation should remain available");
        assert_eq!(record.status, DelegationStatus::Failed);
        assert_eq!(record.review_result_recovery_probe_attempt, None);
    }

    // Retrying recovery now hydrates the parent and child windows, promotes
    // the delegation to Completed, preserves observedWorkspaceChanges, and
    // updates the original parent card in place.
    let result = state
        .get_delegation_result(&parent_session_id, &delegation_id)
        .expect("retry after hydration conflict should recover and promote the durable envelope")
        .result;
    assert_eq!(result.status, DelegationStatus::Completed);
    assert_eq!(result.summary, "One medium issue found.");
    assert_eq!(result.findings.len(), 1);
    assert_eq!(
        result.observed_workspace_changes,
        vec!["src/observed_before_trim.rs".to_owned()],
        "durable review recovery must preserve observedWorkspaceChanges even after child byte eviction"
    );
    {
        let mut inner = state.inner.lock().expect("state mutex poisoned");
        assert!(
            inner.cold_transcripts.is_candidate(&parent_session_id),
            "pin release after hydrating an oversized parent must re-enroll it for trimming"
        );
        assert!(
            inner.cold_transcripts.is_candidate(&child_session_id),
            "pin release after hydrating an oversized child must re-enroll it for trimming"
        );
        inner.finish_body_sequence_commits();
        persist_state(state.persistence_path.as_ref(), &inner).unwrap();
        let watermark = inner.last_mutation_stamp;
        drop(inner.trim_cold_transcript_candidates(watermark));
        let pidx = inner.find_session_index(&parent_session_id).unwrap();
        assert!(
            inner.sessions[pidx].resident_message_bytes.total_bytes()
                <= SESSION_IN_MEMORY_MESSAGE_MAX_BYTES,
            "oversized parent must trim back within budget after updated card persists"
        );
        let cidx = inner.find_session_index(&child_session_id).unwrap();
        assert!(
            inner.sessions[cidx].resident_message_bytes.total_bytes()
                <= SESSION_IN_MEMORY_MESSAGE_MAX_BYTES,
            "oversized child must trim back within budget after recovery persists"
        );
    }

    let history = state
        .get_session_history(&parent_session_id, None, None, None, Some(0), true, 64)
        .expect("parent history paging should succeed");
    let matching_cards: Vec<_> = history
        .messages
        .iter()
        .filter_map(|message| match message {
            Message::ParallelAgents { id, agents, .. } if id == &original_card_id => {
                agents.iter().find(|agent| agent.id == delegation_id)
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        matching_cards.len(),
        1,
        "durable history must keep the original parent card ID"
    );
    assert_eq!(
        matching_cards[0].status,
        ParallelAgentStatus::Completed,
        "paged parent history must show Completed on the original card after durable review recovery"
    );
    assert_eq!(
        matching_cards[0].detail.as_deref(),
        Some("One medium issue found.")
    );
}

#[test]
fn durable_review_envelope_recovery_degrades_on_missing_persisted_position_gap() {
    let (state, _root_sender_id, parent_session_id) = mailbox_test_state();
    let (delegation_id, child_session_id) =
        install_required_review_delegation(&state, &parent_session_id);
    {
        let mut inner = state.inner.lock().expect("state mutex poisoned");
        let index = inner.find_delegation_index(&delegation_id).unwrap();
        let delegation = inner.delegations[index].clone();
        add_parent_delegation_card_locked(&mut inner, &delegation);
        state.commit_locked(&mut inner).unwrap();
    }
    let submission = state
        .validate_delegation_review_submission(&child_session_id, structured_review_request())
        .expect("review submission should validate");
    let input = MailboxAppendInput {
        sender_session_id: submission.child_session_id.clone(),
        sender_name: submission.sender_name.clone(),
        target_session_id: submission.parent_session_id.clone(),
        target_name: submission.target_name.clone(),
        body: serde_json::to_string(&submission.envelope).unwrap(),
        idempotency_key: delegation_review_result_idempotency_key(
            &submission.delegation_id,
            submission.submission_attempt,
        ),
        topic: Some(DELEGATION_REVIEW_RESULT_TOPIC.to_owned()),
        state_stamp: Some(format!(
            "{}:{}",
            submission.delegation_id, submission.submission_attempt
        )),
    };
    let appended = state
        .mailbox_store
        .append_delegation_review_result(&input)
        .unwrap();
    drop(submission);
    state
        .mailbox_store
        .record_initial_dispatch_outcome(&appended.receipt.message_id, "durableButNotWoken")
        .unwrap();
    finish_delegation_child_with_assistant_text(&state, &child_session_id, "Review done.");
    {
        let mut inner = state.inner.lock().expect("state mutex poisoned");
        let index = inner.find_delegation_index(&delegation_id).unwrap();
        assert!(matches!(
            refresh_delegation_from_child_locked(&mut inner, index),
            Some(DelegationLifecycleDelta::Failed { .. })
        ));
        let pidx = inner.find_session_index(&parent_session_id).unwrap();
        let parent = inner.session_mut_by_index(pidx).unwrap();
        push_message_on_record(
            parent,
            Message::Command {
                id: "gap-oversized".to_owned(),
                timestamp: stamp_now(),
                author: Author::Assistant,
                command: "cargo test".to_owned(),
                command_language: Some("bash".to_owned()),
                output: "G".repeat(SESSION_IN_MEMORY_MESSAGE_MAX_BYTES + 64),
                output_language: Some("text".to_owned()),
                status: CommandStatus::Success,
            },
        );
        push_message_on_record(
            parent,
            Message::Text {
                attachments: Vec::new(),
                id: "gap-tail".to_owned(),
                timestamp: stamp_now(),
                author: Author::Assistant,
                text: "tail".to_owned(),
                expanded_text: None,
                source: None,
            },
        );
        parent.session.status = SessionStatus::Idle;
        inner.finish_body_sequence_commits();
        persist_state(state.persistence_path.as_ref(), &inner).unwrap();
        let watermark = inner.last_mutation_stamp;
        inner.trim_persisted_session_tails(watermark, std::slice::from_ref(&parent_session_id));
        let pidx = inner.find_session_index(&parent_session_id).unwrap();
        assert!(inner.sessions[pidx].message_start_index > 0);
    }

    // Create a persistent missing-position gap in SQLite for the parent
    // session (which causes the history reader to return HTTP 409).
    {
        let connection = rusqlite::Connection::open(state.persistence_path.as_path()).unwrap();
        let deleted = connection
            .execute(
                "DELETE FROM messages WHERE session_id = ?1 AND position = 0",
                rusqlite::params![&parent_session_id],
            )
            .unwrap();
        assert_eq!(deleted, 1);
    }

    // Confirm the history read itself reports HTTP 409, yet durable review
    // recovery degrades presentation hydration best-effort and delivers the
    // authoritative Completed result instead of looping on 409.
    let Err(history_err) = state.read_cold_session_window(&parent_session_id) else {
        panic!("missing persisted position 0 must fail cold history read");
    };
    assert_eq!(history_err.status, StatusCode::CONFLICT);

    let result = state
        .get_delegation_result(&parent_session_id, &delegation_id)
        .expect("missing parent history position must not block authoritative review recovery")
        .result;
    assert_eq!(result.status, DelegationStatus::Completed);
    assert_eq!(result.summary, "One medium issue found.");
    assert_eq!(result.findings.len(), 1);
}

#[test]
fn durable_review_envelope_recovery_reconciles_omission_cap_without_double_counting_for_hydrated_and_cold_children()
 {
    for fully_cold_child in [false, true] {
        let (state, _root_sender_id, parent_session_id) = mailbox_test_state();
        let (delegation_id, child_session_id) =
            install_required_review_delegation(&state, &parent_session_id);
        let submission = state
            .validate_delegation_review_submission(&child_session_id, structured_review_request())
            .expect("review submission should validate");
        let input = MailboxAppendInput {
            sender_session_id: submission.child_session_id.clone(),
            sender_name: submission.sender_name.clone(),
            target_session_id: submission.parent_session_id.clone(),
            target_name: submission.target_name.clone(),
            body: serde_json::to_string(&submission.envelope).unwrap(),
            idempotency_key: delegation_review_result_idempotency_key(
                &submission.delegation_id,
                submission.submission_attempt,
            ),
            topic: Some(DELEGATION_REVIEW_RESULT_TOPIC.to_owned()),
            state_stamp: Some(format!(
                "{}:{}",
                submission.delegation_id, submission.submission_attempt
            )),
        };
        let appended = state
            .mailbox_store
            .append_delegation_review_result(&input)
            .unwrap();
        drop(submission);
        state
            .mailbox_store
            .record_initial_dispatch_outcome(&appended.receipt.message_id, "durableButNotWoken")
            .unwrap();
        finish_delegation_child_with_assistant_text(&state, &child_session_id, "Review done.");

        let total_paths = MAX_DELEGATION_OBSERVED_PATHS + 1;
        let expected_omitted = 1usize;
        {
            let mut inner = state.inner.lock().expect("state mutex poisoned");
            let cidx = inner.find_session_index(&child_session_id).unwrap();
            let child = inner.session_mut_by_index(cidx).unwrap();
            let files = (0..total_paths)
                .map(|i| FileChangeSummaryEntry {
                    path: format!("p/{i:03}"),
                    kind: WorkspaceFileChangeKind::Modified,
                })
                .collect();
            push_message_on_record(
                child,
                Message::FileChanges {
                    id: "child-many-observed".to_owned(),
                    timestamp: stamp_now(),
                    author: Author::Assistant,
                    title: "Observed workspace changes".to_owned(),
                    files,
                },
            );
            if !fully_cold_child {
                inner.test_run_cards.insert(
                    "test-review-cap-card".to_owned(),
                    TestRunCardRef {
                        session_id: child_session_id.clone(),
                        message_id: "cap-card-msg".to_owned(),
                        terminal: true,
                        failure_detail_version: None,
                        started_at: Some(stamp_now()),
                    },
                );
            }
            let index = inner.find_delegation_index(&delegation_id).unwrap();
            assert!(matches!(
                refresh_delegation_from_child_locked(&mut inner, index),
                Some(DelegationLifecycleDelta::Failed { .. })
            ));
            let provisional = inner.delegations[index]
                .result
                .as_ref()
                .expect("provisional failed result");
            assert_eq!(
                provisional.observed_workspace_changes.len(),
                MAX_DELEGATION_OBSERVED_PATHS
            );
            assert_eq!(
                provisional.observed_workspace_changes_omitted,
                expected_omitted
            );

            let cidx = inner.find_session_index(&child_session_id).unwrap();
            let child = inner.session_mut_by_index(cidx).unwrap();
            if !fully_cold_child {
                push_message_on_record(
                    child,
                    Message::Command {
                        id: "cap-child-oversized".to_owned(),
                        timestamp: stamp_now(),
                        author: Author::Assistant,
                        command: "cargo test".to_owned(),
                        command_language: Some("bash".to_owned()),
                        output: "M".repeat(SESSION_IN_MEMORY_MESSAGE_MAX_BYTES + 64),
                        output_language: Some("text".to_owned()),
                        status: CommandStatus::Success,
                    },
                );
                push_message_on_record(
                    child,
                    Message::Text {
                        attachments: Vec::new(),
                        id: "cap-child-tail".to_owned(),
                        timestamp: stamp_now(),
                        author: Author::Assistant,
                        text: "tail".to_owned(),
                        expanded_text: None,
                        source: None,
                    },
                );
            }
            child.session.status = SessionStatus::Idle;
            inner.finish_body_sequence_commits();
            persist_state(state.persistence_path.as_ref(), &inner).unwrap();
            let watermark = inner.last_mutation_stamp;
            inner.trim_persisted_session_tails(watermark, std::slice::from_ref(&child_session_id));
            let cidx = inner.find_session_index(&child_session_id).unwrap();
            assert!(inner.sessions[cidx].message_start_index > 0);
            if fully_cold_child {
                assert!(
                    inner.sessions[cidx].session.messages.is_empty(),
                    "finished child without card should trim fully cold"
                );
            }
        }

        crate::cold_transcript::TEST_COLD_WINDOW_READS.with(|c| c.set(0));
        let result = state
            .get_delegation_result(&parent_session_id, &delegation_id)
            .expect("durable review recovery should succeed")
            .result;
        let cold_reads = crate::cold_transcript::TEST_COLD_WINDOW_READS.with(|c| c.get());
        if fully_cold_child {
            assert_eq!(
                cold_reads, 0,
                "fully cold child must rely on carried-forward observations without reading SQLite"
            );
        } else {
            assert_eq!(
                cold_reads, 1,
                "byte-trimmed child should hydrate once before recovery"
            );
        }
        assert_eq!(result.status, DelegationStatus::Completed);
        assert_eq!(
            result.observed_workspace_changes.len(),
            MAX_DELEGATION_OBSERVED_PATHS
        );
        assert_eq!(
            result.observed_workspace_changes_omitted, expected_omitted,
            "omitted observation count must not double-count (fully_cold_child={fully_cold_child})"
        );
    }
}

#[test]
fn invalid_durable_review_envelope_is_quarantined_without_bricking_lifecycle_apis() {
    let (state, _root_sender_id, parent_session_id) = mailbox_test_state();
    let (delegation_id, child_session_id) =
        install_required_review_delegation(&state, &parent_session_id);
    let submission = state
        .validate_delegation_review_submission(&child_session_id, structured_review_request())
        .expect("review submission metadata should validate");
    let input = MailboxAppendInput {
        sender_session_id: submission.child_session_id.clone(),
        sender_name: submission.sender_name.clone(),
        target_session_id: submission.parent_session_id.clone(),
        target_name: submission.target_name.clone(),
        body: "{not-valid-json".to_owned(),
        idempotency_key: delegation_review_result_idempotency_key(
            &submission.delegation_id,
            submission.submission_attempt,
        ),
        topic: Some(DELEGATION_REVIEW_RESULT_TOPIC.to_owned()),
        state_stamp: Some(format!(
            "{}:{}",
            submission.delegation_id, submission.submission_attempt
        )),
    };
    state
        .mailbox_store
        .append_delegation_review_result(&input)
        .expect("corrupt fixture should model an already-durable artifact");
    drop(submission);
    finish_delegation_child_with_assistant_text(
        &state,
        &child_session_id,
        "Reviewer prose remains available for output paging.",
    );

    let status = state
        .get_delegation(&parent_session_id, &delegation_id)
        .expect("status must survive a corrupt durable envelope");
    assert_eq!(status.delegation.status, DelegationStatus::Failed);
    assert!(
        status
            .delegation
            .review_result_recovery_error
            .as_deref()
            .is_some_and(|reason| reason.contains("JSON is invalid"))
    );
    assert_eq!(
        status.delegation.review_result_recovery_probe_attempt,
        Some(1)
    );

    let result = state
        .get_delegation_result(&parent_session_id, &delegation_id)
        .expect("result must remain readable after quarantine")
        .result;
    assert_eq!(result.status, DelegationStatus::Failed);
    assert!(
        result
            .notes
            .iter()
            .any(|note| note.contains("quarantined during recovery"))
    );
    state
        .get_delegation_result_output(
            &parent_session_id,
            &delegation_id,
            0,
            MIN_DELEGATION_RESULT_OUTPUT_PAGE_BYTES,
        )
        .expect("full output must remain pageable after quarantine");
    state
        .cancel_delegation(&parent_session_id, &delegation_id)
        .expect("cancel must remain idempotently readable for the failed delegation");

    install_delegation_codex_runtime(&state, "quarantined-review-followup");
    let followup = state
        .followup_delegation(
            &parent_session_id,
            &delegation_id,
            "Review the corrected attempt.".to_owned(),
        )
        .expect("follow-up must rearm instead of being blocked by the quarantined artifact");
    assert_eq!(followup.delegation.status, DelegationStatus::Running);
    assert_eq!(followup.delegation.review_result_submission_attempt, 2);
    assert_eq!(
        followup.delegation.review_result_recovery_probe_attempt,
        None
    );
    assert_eq!(followup.delegation.review_result_recovery_error, None);

    state
        .submit_delegation_review_result(&child_session_id, structured_review_request())
        .expect("the rearmed attempt should accept a valid structured result");
    finish_delegation_child_with_assistant_text(
        &state,
        &child_session_id,
        "The corrected attempt completed.",
    );
    let recovered = state
        .get_delegation_result(&parent_session_id, &delegation_id)
        .expect("the next attempt's valid envelope should promote normally")
        .result;
    assert_eq!(recovered.status, DelegationStatus::Completed);
    assert_eq!(recovered.summary, "One medium issue found.");
}

#[test]
fn mismatched_durable_review_envelope_is_quarantined_without_an_api_error() {
    let (state, _root_sender_id, parent_session_id) = mailbox_test_state();
    let (delegation_id, child_session_id) =
        install_required_review_delegation(&state, &parent_session_id);
    let submission = state
        .validate_delegation_review_submission(&child_session_id, structured_review_request())
        .expect("review submission metadata should validate");
    let input = MailboxAppendInput {
        sender_session_id: submission.child_session_id.clone(),
        sender_name: submission.sender_name.clone(),
        target_session_id: submission.parent_session_id.clone(),
        target_name: submission.target_name.clone(),
        body: serde_json::to_string(&submission.envelope).expect("envelope should encode"),
        idempotency_key: delegation_review_result_idempotency_key(
            &submission.delegation_id,
            submission.submission_attempt,
        ),
        topic: Some(DELEGATION_REVIEW_RESULT_TOPIC.to_owned()),
        state_stamp: Some("wrong-attempt-stamp".to_owned()),
    };
    state
        .mailbox_store
        .append_delegation_review_result(&input)
        .expect("mismatched fixture should model an already-durable artifact");
    drop(submission);
    finish_delegation_child_with_assistant_text(
        &state,
        &child_session_id,
        "Reviewer prose is not authoritative.",
    );

    let status = state
        .get_delegation(&parent_session_id, &delegation_id)
        .expect("metadata mismatch must not escape as an API error");
    assert_eq!(status.delegation.status, DelegationStatus::Failed);
    assert!(
        status
            .delegation
            .review_result_recovery_error
            .as_deref()
            .is_some_and(|reason| reason.contains("metadata does not match"))
    );
}

#[test]
fn durable_review_recovery_propagates_primary_state_persistence_failures() {
    let (mut state, _root_sender_id, parent_session_id) = mailbox_test_state();
    let (delegation_id, child_session_id) =
        install_required_review_delegation(&state, &parent_session_id);
    let submission = state
        .validate_delegation_review_submission(&child_session_id, structured_review_request())
        .expect("review submission metadata should validate");
    let input = MailboxAppendInput {
        sender_session_id: submission.child_session_id.clone(),
        sender_name: submission.sender_name.clone(),
        target_session_id: submission.parent_session_id.clone(),
        target_name: submission.target_name.clone(),
        body: serde_json::to_string(&submission.envelope).expect("envelope should encode"),
        idempotency_key: delegation_review_result_idempotency_key(
            &submission.delegation_id,
            submission.submission_attempt,
        ),
        topic: Some(DELEGATION_REVIEW_RESULT_TOPIC.to_owned()),
        state_stamp: Some(format!(
            "{}:{}",
            submission.delegation_id, submission.submission_attempt
        )),
    };
    state
        .mailbox_store
        .append_delegation_review_result(&input)
        .expect("fixture should leave the validated envelope durable but unprojected");
    finish_delegation_child_with_assistant_text(
        &state,
        &child_session_id,
        "Reviewer prose is not authoritative.",
    );

    let failing_persistence_path = test_temp_dir().join(format!(
        "termal-review-recovery-persist-failure-{}",
        Uuid::new_v4()
    ));
    fs::create_dir_all(&failing_persistence_path)
        .expect("failing persistence directory should exist");
    state.shutdown_persist_blocking();
    state.persistence_path = Arc::new(failing_persistence_path.clone());

    let error = match state.get_delegation_result(&parent_session_id, &delegation_id) {
        Ok(_) => panic!("a genuine primary-state projection failure must block lifecycle refresh"),
        Err(error) => error,
    };
    assert_eq!(error.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(
        error
            .message
            .contains("failed to persist structured delegation review result")
    );
    let inner = state.inner.lock().expect("state mutex poisoned");
    let record = inner
        .delegations
        .iter()
        .find(|record| record.id == delegation_id)
        .expect("delegation should remain available");
    assert_eq!(record.status, DelegationStatus::Running);
    assert!(
        record.submitted_review_result.is_some(),
        "the accepted envelope may stay provisional, but fan-in must not advance"
    );
    drop(inner);
    remove_test_directory(failing_persistence_path);
}

#[tokio::test]
async fn structured_review_envelopes_stay_out_of_routine_mailbox_surfaces() {
    let (state, _root_sender_id, parent_session_id) = mailbox_test_state();
    let (_delegation_id, child_session_id) =
        install_required_review_delegation(&state, &parent_session_id);
    let submission = state
        .validate_delegation_review_submission(&child_session_id, structured_review_request())
        .expect("review submission metadata should validate");
    let receipt = state
        .persist_validated_delegation_review_submission(&submission)
        .expect("structured review result should persist");
    let idempotency_key = delegation_review_result_idempotency_key(
        &submission.delegation_id,
        submission.submission_attempt,
    );
    assert!(
        state
            .mailbox_store
            .read_delegation_review_result_for_recovery(&child_session_id, &idempotency_key)
            .expect("the dedicated recovery read should succeed")
            .is_some(),
        "presentation filtering must not hide the durable row from recovery"
    );
    {
        let connection = state
            .mailbox_store
            .connection()
            .expect("mailbox connection should be available");
        let participants = mailbox_participants(&connection, &receipt.mailbox_id)
            .expect("mailbox participants should decode");
        assert_eq!(
            participants
                .iter()
                .find(|participant| participant.session_id == parent_session_id)
                .expect("parent should participate")
                .processed_through,
            0,
            "control-plane filtering must not advance the parent's cursor"
        );
    }

    let Json(summaries) = list_mailboxes(AxumPath(parent_session_id.clone()), State(state.clone()))
        .await
        .expect("parent mailbox listing should succeed");
    assert!(
        summaries
            .iter()
            .all(|summary| summary.id != receipt.mailbox_id),
        "a control-plane-only mailbox must not appear as routine unread work"
    );
    let Json(messages) = read_mailbox(
        AxumPath((parent_session_id.clone(), receipt.mailbox_id.clone())),
        State(state.clone()),
        Json(ReadMailboxRequest {
            read_key: None,
            issue_receipt: true,
            after_sequence: Some(0),
            limit: 20,
        }),
    )
    .await
    .expect("routine mailbox read should succeed");
    assert!(messages.messages.is_empty());
    assert!(
        state
            .mailbox_store
            .unread_wakeup_for_mailbox(&parent_session_id, &receipt.mailbox_id)
            .expect("wakeup lookup should succeed")
            .is_none()
    );
    assert!(
        state
            .mailbox_store
            .unread_wakeups_for_session(&parent_session_id)
            .expect("session wakeup lookup should succeed")
            .is_empty()
    );

    let ordinary = state
        .mailbox_store
        .append(&MailboxAppendInput {
            sender_session_id: child_session_id,
            sender_name: submission.sender_name,
            target_session_id: parent_session_id.clone(),
            target_name: submission.target_name,
            body: "Visible coordination update.".to_owned(),
            idempotency_key: "visible-after-review-result".to_owned(),
            topic: Some("coordination".to_owned()),
            state_stamp: None,
        })
        .expect("ordinary message should share the mailbox safely")
        .receipt;
    assert_eq!(ordinary.mailbox_id, receipt.mailbox_id);
    state
        .mailbox_store
        .append_delegation_review_result(&MailboxAppendInput {
            sender_session_id: submission.child_session_id,
            sender_name: "Structured reviewer".to_owned(),
            target_session_id: parent_session_id.clone(),
            target_name: "Fable".to_owned(),
            body: "Later technical envelope.".to_owned(),
            idempotency_key: "later-review-control-envelope".to_owned(),
            topic: Some(DELEGATION_REVIEW_RESULT_TOPIC.to_owned()),
            state_stamp: None,
        })
        .expect("a later control-plane row should append without becoming visible");

    let Json(summaries) = list_mailboxes(AxumPath(parent_session_id.clone()), State(state.clone()))
        .await
        .expect("parent mailbox listing should include ordinary content");
    assert_eq!(summaries.len(), 1);
    assert_eq!(summaries[0].unread_count, 1);
    assert_eq!(summaries[0].latest_sequence, ordinary.sequence);
    assert_eq!(
        summaries[0].latest_message_preview.as_deref(),
        Some("Visible coordination update.")
    );
    let wakeups = state
        .mailbox_store
        .unread_wakeups_for_session(&parent_session_id)
        .expect("session wakeup lookup should succeed");
    assert_eq!(wakeups.len(), 1);
    assert_eq!(wakeups[0].sequence, ordinary.sequence);
    assert_eq!(wakeups[0].unread_count, 1);
    let Json(messages) = read_mailbox(
        AxumPath((parent_session_id, receipt.mailbox_id)),
        State(state),
        Json(ReadMailboxRequest {
            read_key: None,
            issue_receipt: true,
            after_sequence: Some(0),
            limit: 20,
        }),
    )
    .await
    .expect("routine mailbox read should include ordinary content");
    assert_eq!(messages.messages.len(), 1);
    assert_eq!(messages.messages[0].body, "Visible coordination update.");
}

#[test]
fn stale_recovery_probe_cannot_cross_a_submission_attempt_boundary() {
    let (state, _root_sender_id, parent_session_id) = mailbox_test_state();
    let (delegation_id, child_session_id) =
        install_required_review_delegation(&state, &parent_session_id);
    {
        let mut inner = state.inner.lock().expect("state mutex poisoned");
        let index = inner
            .find_delegation_index(&delegation_id)
            .expect("delegation should exist");
        inner.delegations[index].review_result_submission_attempt = 2;
        inner.mark_delegation_mutated(index);
        state.commit_locked(&mut inner).unwrap();
    }

    state
        .record_delegation_review_recovery_probe(
            &child_session_id,
            &delegation_id,
            &parent_session_id,
            1,
            None,
        )
        .expect("a stale probe should be dropped without error");

    let inner = state.inner.lock().expect("state mutex poisoned");
    let record = inner
        .delegations
        .iter()
        .find(|record| record.id == delegation_id)
        .expect("delegation should remain available");
    assert_eq!(record.review_result_recovery_probe_attempt, None);
}

#[test]
fn idle_history_unchanged_review_recovery_probe_does_not_commit_again() {
    let (mut state, _root, parent) = mailbox_test_state();
    let (delegation, child) = install_required_review_delegation(&state, &parent);
    let (tx, rx) = mpsc::channel();
    state.persist_tx = tx;
    state.state_broadcast_mailbox = Some(Arc::new(StateBroadcastMailbox::default()));
    state
        .record_delegation_review_recovery_probe(&child, &delegation, &parent, 1, None)
        .unwrap();
    let revision = state.inner.lock().unwrap().revision;
    assert!(
        rx.try_recv().is_ok(),
        "changed probe must enqueue persistence"
    );
    for _ in 0..3 {
        state
            .record_delegation_review_recovery_probe(&child, &delegation, &parent, 1, None)
            .unwrap();
    }
    assert_eq!(state.inner.lock().unwrap().revision, revision);
    assert!(
        rx.try_recv().is_err(),
        "unchanged probes must return before persistence"
    );
    state
        .record_delegation_review_recovery_probe(
            &child,
            &delegation,
            &parent,
            1,
            Some("quarantined envelope".to_owned()),
        )
        .unwrap();
    assert_eq!(state.inner.lock().unwrap().revision, revision + 1);
    assert!(rx.try_recv().is_ok(), "a changed diagnostic still persists");
}

#[test]
fn structured_review_result_enforces_aggregate_mailbox_envelope_limit() {
    let (state, _root_sender_id, parent_session_id) = mailbox_test_state();
    let (_delegation_id, child_session_id) =
        install_required_review_delegation(&state, &parent_session_id);

    let mut accepted = structured_review_request();
    accepted.notes = vec!["a".repeat(MAX_DELEGATION_REVIEW_RESULT_TEXT_CHARS); 15];
    state
        .validate_delegation_review_submission(&child_session_id, accepted)
        .expect("a review envelope below the aggregate mailbox cap should validate");

    let mut rejected = structured_review_request();
    rejected.notes = vec!["b".repeat(MAX_DELEGATION_REVIEW_RESULT_TEXT_CHARS); 16];
    let error = state
        .validate_delegation_review_submission(&child_session_id, rejected)
        .expect_err("a review envelope above the aggregate mailbox cap must fail early");
    assert_eq!(error.status, StatusCode::BAD_REQUEST);
    assert!(error.message.contains("aggregate envelope limit"));
    assert!(error.message.contains(&MAX_MAILBOX_BODY_BYTES.to_string()));
}

#[test]
fn required_review_result_fails_closed_when_submission_is_missing() {
    let (state, _root_sender_id, parent_session_id) = mailbox_test_state();
    let (delegation_id, child_session_id) =
        install_required_review_delegation(&state, &parent_session_id);
    finish_delegation_child_with_assistant_text(
        &state,
        &child_session_id,
        "## Result\nStatus: completed\nSummary: Two high issues found.\nFindings:\n- None",
    );

    let result = state
        .get_delegation_result(&parent_session_id, &delegation_id)
        .expect("missing structured result should become terminal and explicit")
        .result;
    assert_eq!(result.status, DelegationStatus::Failed);
    assert_eq!(result.findings.len(), 1);
    assert_eq!(result.findings[0].severity, "Unavailable");
    assert!(
        result.findings[0]
            .message
            .contains("unavailable, not empty")
    );
}

#[test]
fn removed_review_child_does_not_hide_the_persisted_failed_result() {
    let (state, _root_sender_id, parent_session_id) = mailbox_test_state();
    state.select_test_scripted_engram_budget_clock();
    let (delegation_id, child_session_id) =
        install_required_review_delegation(&state, &parent_session_id);
    finish_delegation_child_with_assistant_text(
        &state,
        &child_session_id,
        "Reviewer prose is not an authoritative structured result.",
    );

    let initial = state
        .get_delegation_result(&parent_session_id, &delegation_id)
        .expect("missing structured result should fail closed")
        .result;
    assert_eq!(initial.status, DelegationStatus::Failed);
    {
        let inner = state.inner.lock().expect("state mutex poisoned");
        let record = inner
            .delegations
            .iter()
            .find(|record| record.id == delegation_id)
            .expect("delegation should remain available");
        assert_eq!(
            record.review_result_recovery_probe_attempt,
            Some(record.review_result_submission_attempt),
            "a terminal review without an envelope should cache one probe on its record"
        );
    }
    state
        .kill_session(&child_session_id)
        .expect("review child removal should succeed");

    let status = state
        .get_delegation(&parent_session_id, &delegation_id)
        .expect("missing child must not turn persisted delegation status into a 404");
    assert_eq!(status.delegation.status, DelegationStatus::Failed);
    let recovered = state
        .get_delegation_result(&parent_session_id, &delegation_id)
        .expect("missing child must not hide the persisted failed result")
        .result;
    let mut expected = initial;
    expected.original_output_unavailable = Some(true);
    assert_eq!(recovered, expected);
}

#[test]
fn completed_structured_review_survives_later_child_runtime_failure() {
    let (state, _root_sender_id, parent_session_id) = mailbox_test_state();
    let (delegation_id, child_session_id) =
        install_required_review_delegation(&state, &parent_session_id);
    let submission = state
        .validate_delegation_review_submission(&child_session_id, structured_review_request())
        .expect("completed structured result should validate");
    let expected = delegation_result_from_review_envelope(&submission.envelope);
    state
        .persist_validated_delegation_review_submission(&submission)
        .expect("completed structured result should be stored provisionally");
    let wait = state
        .create_delegation_wait(
            &parent_session_id,
            CreateDelegationWaitRequest {
                delegation_ids: vec![delegation_id.clone()],
                mode: DelegationWaitMode::All,
                title: Some("Structured transport failure fan-in".to_owned()),
            },
        )
        .expect("running delegation wait should be accepted");
    assert!(!wait.resume_prompt_queued);
    {
        let mut inner = state.inner.lock().expect("state mutex poisoned");
        let child_index = inner
            .find_session_index(&child_session_id)
            .expect("review child should exist");
        let child = inner
            .session_mut_by_index(child_index)
            .expect("review child index should be valid");
        child.session.status = SessionStatus::Error;
        child.session.preview = "runtime exited after the review result was accepted".to_owned();
        state.commit_locked(&mut inner).unwrap();
    }

    let result = state
        .get_delegation_result(&parent_session_id, &delegation_id)
        .expect("accepted structured result should survive the later runtime failure")
        .result;
    assert_eq!(result, expected, "the submitted envelope must stay exact");
    let inner = state.inner.lock().expect("state mutex poisoned");
    let record = inner
        .delegations
        .iter()
        .find(|record| record.id == delegation_id)
        .expect("delegation should remain available");
    assert_eq!(record.status, DelegationStatus::Completed);
    assert!(
        record
            .post_submission_transport_error
            .as_deref()
            .is_some_and(|detail| detail.contains("runtime exited after"))
    );
    assert!(inner.delegation_waits.is_empty());
    let parent = inner
        .sessions
        .iter()
        .find(|record| record.session.id == parent_session_id)
        .expect("parent should remain available");
    assert_eq!(parent.queued_prompts.len(), 1);
    let resume_prompt = &parent.queued_prompts[0].pending_prompt.text;
    assert!(resume_prompt.contains("Structured transport failure fan-in"));
    assert!(resume_prompt.contains("One medium issue found."));
}

#[test]
fn completed_structured_review_survives_idle_child_without_final_prose() {
    let (state, _root_sender_id, parent_session_id) = mailbox_test_state();
    let (delegation_id, child_session_id) =
        install_required_review_delegation(&state, &parent_session_id);
    let submission = state
        .validate_delegation_review_submission(&child_session_id, structured_review_request())
        .expect("completed structured result should validate");
    let expected = delegation_result_from_review_envelope(&submission.envelope);
    state
        .persist_validated_delegation_review_submission(&submission)
        .expect("completed structured result should be stored provisionally");

    let result = state
        .get_delegation_result(&parent_session_id, &delegation_id)
        .expect("accepted structured result should not depend on final prose")
        .result;
    assert_eq!(result, expected);
    let inner = state.inner.lock().expect("state mutex poisoned");
    let record = inner
        .delegations
        .iter()
        .find(|record| record.id == delegation_id)
        .expect("delegation should remain available");
    assert!(
        record
            .post_submission_transport_error
            .as_deref()
            .is_some_and(|detail| detail.contains("idle without a final assistant packet"))
    );
}

#[test]
fn completed_structured_review_survives_child_session_removal() {
    let (state, _root_sender_id, parent_session_id) = mailbox_test_state();
    state.select_test_scripted_engram_budget_clock();
    let (delegation_id, child_session_id) =
        install_required_review_delegation(&state, &parent_session_id);
    let submission = state
        .validate_delegation_review_submission(&child_session_id, structured_review_request())
        .expect("completed structured result should validate");
    let expected = delegation_result_from_review_envelope(&submission.envelope);
    state
        .persist_validated_delegation_review_submission(&submission)
        .expect("completed structured result should be stored provisionally");

    state
        .kill_session(&child_session_id)
        .expect("review child removal should succeed");
    let result = state
        .get_delegation_result(&parent_session_id, &delegation_id)
        .expect("accepted structured result should survive child removal")
        .result;
    assert_eq!(result, expected);
    let inner = state.inner.lock().expect("state mutex poisoned");
    let record = inner
        .delegations
        .iter()
        .find(|record| record.id == delegation_id)
        .expect("delegation should remain available");
    assert_eq!(record.status, DelegationStatus::Completed);
    assert!(
        record
            .post_submission_transport_error
            .as_deref()
            .is_some_and(|detail| detail.contains("session was removed"))
    );
}

#[test]
fn structured_no_input_review_stays_failed_in_result_and_parent_fan_in() {
    for reason in [
        "No change set was available to review.",
        "No input was supplied for review.",
    ] {
        let (state, _sender, parent) = mailbox_test_state();
        let (id, child) = install_required_review_delegation(&state, &parent);
        let mut request = structured_review_request();
        request.status = DelegationStatus::Failed;
        request.summary = reason.to_owned();
        request.findings.clear();
        request.files_inspected.clear();
        request.notes.clear();
        request.suggested_tracker_updates.clear();
        state
            .submit_delegation_review_result(&child, request)
            .unwrap();
        finish_delegation_child_with_assistant_text(
            &state,
            &child,
            "## Result\nStatus: completed\nSummary: Clean review.\nFindings:\n- None",
        );

        let result = state.get_delegation_result(&parent, &id).unwrap().result;
        assert_eq!(result.status, DelegationStatus::Failed);
        assert_eq!(result.summary, reason);
        assert!(result.findings.is_empty());
        assert!(result.files_inspected.is_empty());
        let status = state.get_delegation(&parent, &id).unwrap();
        assert_eq!(status.delegation.status, DelegationStatus::Failed);

        {
            let mut inner = state.inner.lock().unwrap();
            let index = inner.find_session_index(&parent).unwrap();
            inner.sessions[index].session.status = SessionStatus::Active;
        }
        let wait = state
            .create_delegation_wait(
                &parent,
                CreateDelegationWaitRequest {
                    delegation_ids: vec![id.clone()],
                    mode: DelegationWaitMode::All,
                    title: None,
                },
            )
            .unwrap();
        assert!(wait.resume_prompt_queued);
        let inner = state.inner.lock().unwrap();
        let index = inner.find_session_index(&parent).unwrap();
        let resume = inner.sessions[index]
            .queued_prompts
            .iter()
            .find(|queued| queued.pending_prompt.text.contains(&id))
            .expect("parent receives its terminal review result");
        assert!(resume.pending_prompt.text.contains("Status: failed"));
        assert!(resume.pending_prompt.text.contains(reason));
        assert!(!resume.pending_prompt.text.contains("Status: completed"));
        assert!(!resume.pending_prompt.text.contains("Clean review."));
        drop(inner);

        let stored = load_state(state.persistence_path.as_path())
            .unwrap()
            .unwrap();
        let saved = stored
            .delegations
            .iter()
            .find(|record| record.id == id)
            .unwrap();
        assert_eq!(saved.status, DelegationStatus::Failed);
        assert_eq!(
            saved.result.as_ref().unwrap().status,
            DelegationStatus::Failed
        );
        assert_eq!(saved.result.as_ref().unwrap().summary, reason);
    }
}

#[test]
fn structured_failed_review_preserves_typed_blocker() {
    let (state, _root_sender_id, parent_session_id) = mailbox_test_state();
    let (delegation_id, child_session_id) =
        install_required_review_delegation(&state, &parent_session_id);
    let mut request = structured_review_request();
    request.status = DelegationStatus::Failed;
    request.summary = "Required repository inspection was unavailable.".to_owned();
    request.findings.clear();
    request.notes = vec!["The local file tool could not be started.".to_owned()];
    state
        .submit_delegation_review_result(&child_session_id, request)
        .expect("typed failed review should be accepted");
    finish_delegation_child_with_assistant_text(
        &state,
        &child_session_id,
        "## Result\nStatus: failed\nSummary: Unparseable human wording.",
    );

    let result = state
        .get_delegation_result(&parent_session_id, &delegation_id)
        .expect("typed failed review should be terminal")
        .result;
    assert_eq!(result.status, DelegationStatus::Failed);
    assert_eq!(
        result.summary,
        "Required repository inspection was unavailable."
    );
    assert_eq!(result.files_inspected, vec!["src/example.rs".to_owned()]);
    assert_eq!(
        result.notes,
        vec![
            "The local file tool could not be started.".to_owned(),
            "Suggested tracker update: Proposal only: bug, priority 2 — preserve the exact finding."
                .to_owned(),
        ]
    );
}

#[test]
fn failed_structured_review_survives_later_child_runtime_failure() {
    let (state, _root_sender_id, parent_session_id) = mailbox_test_state();
    let (delegation_id, child_session_id) =
        install_required_review_delegation(&state, &parent_session_id);
    let mut request = structured_review_request();
    request.status = DelegationStatus::Failed;
    request.summary = "Review could not inspect the required source.".to_owned();
    request.findings.clear();
    let submission = state
        .validate_delegation_review_submission(&child_session_id, request)
        .expect("failed structured result should validate");
    let expected = delegation_result_from_review_envelope(&submission.envelope);
    state
        .persist_validated_delegation_review_submission(&submission)
        .expect("failed structured result should be stored provisionally");
    {
        let mut inner = state.inner.lock().expect("state mutex poisoned");
        let child_index = inner
            .find_session_index(&child_session_id)
            .expect("review child should exist");
        let child = inner
            .session_mut_by_index(child_index)
            .expect("review child index should be valid");
        child.session.status = SessionStatus::Error;
        child.session.preview = "runtime also failed after submission".to_owned();
        state.commit_locked(&mut inner).unwrap();
    }

    let result = state
        .get_delegation_result(&parent_session_id, &delegation_id)
        .expect("accepted failed result should remain authoritative")
        .result;
    assert_eq!(result, expected);
    let inner = state.inner.lock().expect("state mutex poisoned");
    let record = inner
        .delegations
        .iter()
        .find(|record| record.id == delegation_id)
        .expect("delegation should remain available");
    assert_eq!(record.status, DelegationStatus::Failed);
    assert!(
        record
            .post_submission_transport_error
            .as_deref()
            .is_some_and(|detail| detail.contains("runtime also failed"))
    );
}

#[test]
fn cancellation_retains_an_accepted_structured_result_without_promoting_it() {
    let (state, _root_sender_id, parent_session_id) = mailbox_test_state();
    let (delegation_id, child_session_id) =
        install_required_review_delegation(&state, &parent_session_id);
    let submission = state
        .validate_delegation_review_submission(&child_session_id, structured_review_request())
        .expect("completed structured result should validate");
    let expected = delegation_result_from_review_envelope(&submission.envelope);
    state
        .persist_validated_delegation_review_submission(&submission)
        .expect("completed structured result should be stored provisionally");

    let mut inner = state.inner.lock().expect("state mutex poisoned");
    let delegation_index = inner
        .find_delegation_index(&delegation_id)
        .expect("delegation should exist");
    let delta = mark_delegation_canceled_locked(
        &mut inner,
        delegation_index,
        Some("Canceled by the coordinator.".to_owned()),
    )
    .expect("running delegation should become canceled");
    assert!(matches!(delta, DelegationLifecycleDelta::Canceled { .. }));
    let record = inner
        .delegations
        .get(delegation_index)
        .expect("delegation should remain available");
    assert_eq!(record.status, DelegationStatus::Canceled);
    assert_eq!(record.submitted_review_result.as_deref(), Some(&expected));
    assert_eq!(
        record.result.as_ref().map(|result| result.status),
        Some(DelegationStatus::Canceled)
    );
}

#[test]
fn structured_review_request_rejects_unknown_nested_fields() {
    let error = serde_json::from_value::<SubmitDelegationReviewResultRequest>(json!({
        "schemaVersion": 1,
        "status": "completed",
        "summary": "Clean review.",
        "findings": [{
            "severity": "Low",
            "message": "Example",
            "unexpected": true
        }],
        "commandsRun": [],
        "filesInspected": [],
        "notes": [],
        "suggestedTrackerUpdates": []
    }))
    .expect_err("nested result objects must reject unknown fields");
    assert!(error.to_string().contains("unknown field `unexpected`"));
}

#[test]
fn structured_review_request_rejects_unknown_command_status() {
    let error = serde_json::from_value::<SubmitDelegationReviewResultRequest>(json!({
        "schemaVersion": 1,
        "status": "completed",
        "summary": "Review completed.",
        "findings": [],
        "commandsRun": [{
            "command": "git status --short",
            "status": "maybe"
        }],
        "filesInspected": [],
        "notes": [],
        "suggestedTrackerUpdates": []
    }))
    .expect_err("command result status must use the protocol vocabulary");
    assert!(error.to_string().contains("unknown variant `maybe`"));
}

#[test]
fn structured_review_result_rejects_root_and_nonreviewer_callers() {
    let (state, root_session_id, parent_session_id) = mailbox_test_state();
    let root_error = state
        .submit_delegation_review_result(&root_session_id, structured_review_request())
        .expect_err("root sessions must not submit child review results");
    assert_eq!(root_error.status, StatusCode::BAD_REQUEST);

    let (_delegation_id, child_session_id) =
        install_required_review_delegation(&state, &parent_session_id);
    {
        let mut inner = state.inner.lock().expect("state mutex poisoned");
        let index = inner
            .find_delegation_index_by_child_session_id(&child_session_id)
            .expect("delegation should exist");
        inner.delegations[index].mode = DelegationMode::Explorer;
        state.commit_locked(&mut inner).unwrap();
    }
    let explorer_error = state
        .submit_delegation_review_result(&child_session_id, structured_review_request())
        .expect_err("explorer children must not submit review results");
    assert_eq!(explorer_error.status, StatusCode::BAD_REQUEST);
}

/// The review-result receipt goes only to the delegated child, which cannot use
/// the root-only exact read, so the route returns it without a receipt line.
#[tokio::test]
async fn review_result_route_receipt_names_no_root_only_read() {
    let (state, _root_sender_id, parent) = mailbox_test_state();
    let (_delegation_id, child_id) = install_required_review_delegation(&state, &parent);
    let (status, Json(receipt)) = submit_delegation_review_result(
        AxumPath(child_id),
        State(state.clone()),
        Ok(Json(structured_review_request())),
    )
    .await
    .expect("the child submits its review result");
    assert_eq!(status, StatusCode::ACCEPTED);
    assert!(receipt.receipt_note.is_none());
    let encoded = serde_json::to_value(&receipt).unwrap();
    assert!(encoded["messageId"].is_string());
    assert!(encoded.get("receiptNote").is_none(), "{encoded}");
}
