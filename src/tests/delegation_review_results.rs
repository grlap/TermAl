//! Structured delegated-review result protocol coverage.
//!
//! These tests keep prompt injection, typed submission, durable recovery,
//! lifecycle promotion, and fail-closed behavior together at the protocol
//! boundary rather than coupling them to generic mailbox or delegation tests.

use super::delegation_support::{
    boot_on_delegation_root, finish_delegation_child_with_assistant_text,
    install_delegation_codex_runtime, install_required_review_delegation,
    structured_review_request, temp_delegation_state_paths,
    test_app_state_with_drained_delegation_codex_runtime,
};
use super::home_fixture::BootState;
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

    let observed_generation = state.mailbox_store.delegation_review_result_generation();
    state
        .record_delegation_review_recovery_probe_at_generation(
            &child_session_id,
            &delegation_id,
            &parent_session_id,
            1,
            observed_generation,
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
    let observed_generation = state.mailbox_store.delegation_review_result_generation();
    state
        .record_delegation_review_recovery_probe_at_generation(
            &child,
            &delegation,
            &parent,
            1,
            observed_generation,
            None,
        )
        .unwrap();
    let revision = state.inner.lock().unwrap().revision;
    assert!(
        rx.try_recv().is_ok(),
        "changed probe must enqueue persistence"
    );
    for _ in 0..3 {
        state
            .record_delegation_review_recovery_probe_at_generation(
                &child,
                &delegation,
                &parent,
                1,
                observed_generation,
                None,
            )
            .unwrap();
    }
    assert_eq!(state.inner.lock().unwrap().revision, revision);
    assert!(
        rx.try_recv().is_err(),
        "unchanged probes must return before persistence"
    );
    state
        .record_delegation_review_recovery_probe_at_generation(
            &child,
            &delegation,
            &parent,
            1,
            observed_generation,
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

#[test]
fn negative_recovery_probe_with_write_behind_worker_recovers_later_durable_append_after_boot() {
    let (temp_root, project_root, persistence_path, templates_path) = temp_delegation_state_paths();
    let parent_session_id;
    let delegation_id;
    let child_session_id;
    let expected;
    {
        let mut raw_state = boot_on_delegation_root(&temp_root, || {
            AppState::new_with_paths(
                project_root.to_string_lossy().into_owned(),
                persistence_path.clone(),
                templates_path.clone(),
            )
            .expect("initial host with write-behind persistence worker should boot")
        });
        raw_state.agent_runtime_spawning_enabled = false;
        let state = BootState::new(raw_state);
        assert!(
            state.persist_worker_alive.load(Ordering::Acquire),
            "regression must run with the write-behind persistence worker connected"
        );
        assert!(
            state.mailbox_store.connection_if_enabled().is_some(),
            "durable coordination mailbox must be enabled"
        );
        state
            .run_post_listen_boot()
            .expect("initial post-listen boot should succeed");

        parent_session_id = test_session_id(&state, Agent::Codex);
        (delegation_id, child_session_id) =
            install_required_review_delegation(&state, &parent_session_id);
        let submission = state
            .validate_delegation_review_submission(&child_session_id, structured_review_request())
            .expect("structured review payload should validate before child ends");
        expected = delegation_result_from_review_envelope(&submission.envelope);
        let append_input = MailboxAppendInput {
            sender_session_id: submission.child_session_id.clone(),
            sender_name: submission.sender_name.clone(),
            target_session_id: submission.parent_session_id.clone(),
            target_name: submission.target_name.clone(),
            body: serde_json::to_string(&submission.envelope)
                .expect("review envelope should serialize"),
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
        drop(submission);

        finish_delegation_child_with_assistant_text(
            &state,
            &child_session_id,
            "Reviewer prose is not authoritative.",
        );

        // Trigger a recovery probe before any envelope exists in the mailbox:
        // records a negative miss for attempt 1 and fails closed as unavailable.
        let initial = state
            .get_delegation_result(&parent_session_id, &delegation_id)
            .expect("missing structured result should fail closed")
            .result;
        assert_eq!(initial.status, DelegationStatus::Failed);
        let failed_delegation = {
            let inner = state.inner.lock().expect("state mutex poisoned");
            let record = inner
                .delegations
                .iter()
                .find(|record| record.id == delegation_id)
                .expect("delegation should remain available");
            assert_eq!(record.review_result_recovery_probe_attempt, Some(1));
            assert_eq!(record.review_result_recovery_error, None);
            record.clone()
        };

        // Observe the Failed delegation row durably committed by the live
        // write-behind persistence worker (without stopping the worker).
        let fence_clock = EngramBudgetClock::scripted();
        let (fence, waiter) = PersistFence::new_with_clock(
            PersistFenceTarget::Delegation(Box::new(failed_delegation)),
            fence_clock.now() + Duration::from_secs(30),
            fence_clock,
        );
        state
            .persist_tx
            .send(PersistRequest::Fence(Box::new(fence)))
            .expect("delegation persist fence should enqueue");
        waiter
            .wait()
            .expect("connected write-behind persistence worker must commit the Failed row");
        assert!(
            state.persist_worker_alive.load(Ordering::Acquire),
            "write-behind persistence worker must remain connected while appending the envelope"
        );

        // Durably append the review result for attempt 1 to coordination.sqlite
        // while the worker stays connected, without recording it in primary
        // termal.sqlite (simulating a crash between the two independent commits).
        state
            .mailbox_store
            .append_delegation_review_result(&append_input)
            .expect("durable review envelope append should succeed");

        // Verify on disk before teardown that primary state still holds the
        // Failed row with no primary review result and no serialized probe.
        let disk = load_state(&persistence_path)
            .expect("primary state should reload from disk")
            .expect("primary state should exist");
        let saved = disk
            .delegations
            .iter()
            .find(|record| record.id == delegation_id)
            .expect("delegation row should be persisted");
        assert_eq!(saved.status, DelegationStatus::Failed);
        assert_eq!(saved.review_result_schema_version, None);
        assert!(saved.submitted_review_result.is_none());
        assert_eq!(
            saved.review_result_recovery_probe_attempt, None,
            "negative probe must not survive reload"
        );
    }

    let mut raw_restarted = boot_on_delegation_root(&temp_root, || {
        AppState::new_with_paths(
            project_root.to_string_lossy().into_owned(),
            persistence_path.clone(),
            templates_path.clone(),
        )
        .expect("restarted host with write-behind persistence worker should boot")
    });
    raw_restarted.agent_runtime_spawning_enabled = false;
    let restarted = BootState::new(raw_restarted);
    assert!(restarted.persist_worker_alive.load(Ordering::Acquire));
    restarted
        .run_post_listen_boot()
        .expect("post-listen boot recovery should reconcile durable review envelopes");

    // Passive state check immediately after boot (before calling any active
    // getter that runs its own recovery): proves boot reconciliation itself
    // recovered and promoted the envelope.
    {
        let inner = restarted.inner.lock().expect("state mutex poisoned");
        let record = inner
            .delegations
            .iter()
            .find(|record| record.id == delegation_id)
            .expect("delegation should be loaded at boot");
        assert_eq!(
            record.status,
            DelegationStatus::Completed,
            "boot reconciliation must promote the durably appended envelope"
        );
        assert_eq!(
            record.review_result_schema_version,
            Some(DELEGATION_REVIEW_RESULT_SCHEMA_VERSION)
        );
        assert_eq!(record.review_result_recovery_probe_attempt, None);
        assert_eq!(record.result.as_deref(), Some(&expected));
    }

    let recovered = restarted
        .get_delegation_result(&parent_session_id, &delegation_id)
        .expect("recovered delegation result should be readable")
        .result;
    assert_eq!(recovered, expected);
}

#[test]
fn in_process_negative_recovery_probe_invalidates_when_review_result_is_appended() {
    let (temp_root, project_root, persistence_path, templates_path) = temp_delegation_state_paths();
    let mut raw_state = boot_on_delegation_root(&temp_root, || {
        AppState::new_with_paths(
            project_root.to_string_lossy().into_owned(),
            persistence_path.clone(),
            templates_path.clone(),
        )
        .expect("host with write-behind persistence worker should boot")
    });
    raw_state.agent_runtime_spawning_enabled = false;
    let state = BootState::new(raw_state);
    assert!(state.persist_worker_alive.load(Ordering::Acquire));
    state
        .run_post_listen_boot()
        .expect("post-listen boot should succeed");

    let parent_session_id = test_session_id(&state, Agent::Codex);
    let (delegation_id, child_session_id) =
        install_required_review_delegation(&state, &parent_session_id);
    let (other_delegation_id, other_child_session_id) =
        install_required_review_delegation(&state, &parent_session_id);

    let submission = state
        .validate_delegation_review_submission(&child_session_id, structured_review_request())
        .expect("structured review payload should validate before child ends");
    let expected = delegation_result_from_review_envelope(&submission.envelope);
    let append_input = MailboxAppendInput {
        sender_session_id: submission.child_session_id.clone(),
        sender_name: submission.sender_name.clone(),
        target_session_id: submission.parent_session_id.clone(),
        target_name: submission.target_name.clone(),
        body: serde_json::to_string(&submission.envelope)
            .expect("review envelope should serialize"),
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
    drop(submission);

    finish_delegation_child_with_assistant_text(&state, &child_session_id, "No envelope yet.");
    finish_delegation_child_with_assistant_text(
        &state,
        &other_child_session_id,
        "Unrelated missing envelope.",
    );

    let initial = state
        .get_delegation_result(&parent_session_id, &delegation_id)
        .expect("initial read should fail closed")
        .result;
    assert_eq!(initial.status, DelegationStatus::Failed);
    let other_initial = state
        .get_delegation_result(&parent_session_id, &other_delegation_id)
        .expect("unrelated initial read should fail closed")
        .result;
    assert_eq!(other_initial.status, DelegationStatus::Failed);

    // Repeated recovery with no new mailbox append stays a no-op.
    let revision_before = state.inner.lock().expect("state mutex poisoned").revision;
    state
        .recover_durable_delegation_review_submission(&child_session_id)
        .expect("unchanged recovery probe should succeed");
    assert_eq!(
        state.inner.lock().expect("state mutex poisoned").revision,
        revision_before
    );

    // Durably append the review envelope for `delegation_id` without recording
    // it in primary state; the cached miss must not hide the envelope.
    state
        .mailbox_store
        .append_delegation_review_result(&append_input)
        .expect("durable review envelope append should succeed");

    let recovered = state
        .get_delegation_result(&parent_session_id, &delegation_id)
        .expect(
            "in-process recovery must invalidate the stale negative probe and recover the envelope",
        )
        .result;
    assert_eq!(recovered, expected);
    {
        let inner = state.inner.lock().expect("state mutex poisoned");
        let record = inner
            .delegations
            .iter()
            .find(|record| record.id == delegation_id)
            .expect("delegation should remain available");
        assert_eq!(record.status, DelegationStatus::Completed);
        assert_eq!(
            record.review_result_schema_version,
            Some(DELEGATION_REVIEW_RESULT_SCHEMA_VERSION)
        );
        assert_eq!(record.review_result_recovery_probe_attempt, None);
    }

    // Re-probing the unrelated delegation refreshes its miss without an
    // unnecessary primary-state commit.
    let revision_after_recovery = state.inner.lock().expect("state mutex poisoned").revision;
    state
        .recover_durable_delegation_review_submission(&other_child_session_id)
        .expect("unrelated re-probe should succeed");
    assert_eq!(
        state.inner.lock().expect("state mutex poisoned").revision,
        revision_after_recovery
    );
}

#[test]
fn concurrent_review_append_between_sqlite_commit_and_generation_bump_does_not_hide_envelope() {
    let (temp_root, project_root, persistence_path, templates_path) = temp_delegation_state_paths();
    let mut raw_state = boot_on_delegation_root(&temp_root, || {
        AppState::new_with_paths(
            project_root.to_string_lossy().into_owned(),
            persistence_path.clone(),
            templates_path.clone(),
        )
        .expect("host with write-behind persistence worker should boot")
    });
    raw_state.agent_runtime_spawning_enabled = false;
    let state = BootState::new(raw_state);
    state
        .run_post_listen_boot()
        .expect("post-listen boot should succeed");

    let parent_session_id = test_session_id(&state, Agent::Codex);
    let (delegation_id, child_session_id) =
        install_required_review_delegation(&state, &parent_session_id);

    // Keep the validated submission in flight while the child finishes so a
    // stale negative-cache hit would defer refresh and return HTTP 409.
    let submission = state
        .validate_delegation_review_submission(&child_session_id, structured_review_request())
        .expect("structured review payload should validate");
    let expected = delegation_result_from_review_envelope(&submission.envelope);
    let append_input = MailboxAppendInput {
        sender_session_id: submission.child_session_id.clone(),
        sender_name: submission.sender_name.clone(),
        target_session_id: submission.parent_session_id.clone(),
        target_name: submission.target_name.clone(),
        body: serde_json::to_string(&submission.envelope)
            .expect("review envelope should serialize"),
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
    finish_delegation_child_with_assistant_text(&state, &child_session_id, "No envelope yet.");

    // Cache a negative miss for attempt 1 while the submission is still in
    // flight (get_delegation runs recovery and defers terminalization).
    let status = state
        .get_delegation(&parent_session_id, &delegation_id)
        .expect("status read while submission is in flight should succeed");
    assert_eq!(status.delegation.status, DelegationStatus::Running);
    assert_eq!(
        status.delegation.review_result_recovery_probe_attempt,
        Some(1)
    );

    // Pause `append_delegation_review_result` right after its SQLite commit and
    // before advancing the generation counter, while a concurrent
    // `get_delegation_result` enters recovery.
    let (committed_tx, committed_rx) = mpsc::channel();
    let (allow_bump_tx, allow_bump_rx) = mpsc::channel();
    let (recovery_entered_tx, recovery_entered_rx) = mpsc::channel();
    *state
        .mailbox_store
        .before_review_result_generation_bump
        .lock()
        .expect("hook mutex poisoned") = Some(Box::new(move || {
        let _ = committed_tx.send(());
        phase_sync::receive(&allow_bump_rx, "allow review-result generation bump");
    }));
    *state
        .mailbox_store
        .before_review_recovery_probe_guard
        .lock()
        .expect("hook mutex poisoned") = Some(Box::new(move || {
        let _ = recovery_entered_tx.send(());
    }));

    let append_store = state.mailbox_store.clone();
    let append_thread = std::thread::spawn(move || {
        append_store
            .append_delegation_review_result(&append_input)
            .expect("durable review append should commit")
    });
    phase_sync::receive(
        &committed_rx,
        "append committed SQLite before advancing generation",
    );

    let reader_state = (*state).clone();
    let reader_parent = parent_session_id.clone();
    let reader_delegation = delegation_id.clone();
    let (result_tx, result_rx) = mpsc::channel();
    let reader_thread = std::thread::spawn(move || {
        let _ =
            result_tx.send(reader_state.get_delegation_result(&reader_parent, &reader_delegation));
    });
    phase_sync::receive(
        &recovery_entered_rx,
        "concurrent result read reached recovery guard",
    );
    assert!(
        result_rx.try_recv().is_err(),
        "result read must wait on the recovery guard rather than bypassing with a stale generation"
    );

    allow_bump_tx
        .send(())
        .expect("should unblock generation bump");
    append_thread.join().expect("append thread should join");
    let reader_result = phase_sync::receive(
        &result_rx,
        "result read should recover the newly committed envelope",
    )
    .expect("concurrent result read must recover the committed envelope rather than returning 409");
    reader_thread.join().expect("reader thread should join");
    drop(submission);

    assert_eq!(reader_result.result, expected);
}

#[test]
fn legacy_persisted_negative_recovery_probe_json_is_ignored_on_reload() {
    let record = DelegationRecord {
        original_project_id: None,
        project_basis_recorded: false,
        id: "delegation-legacy-probe".to_owned(),
        parent_session_id: "session-parent".to_owned(),
        child_session_id: "session-child".to_owned(),
        mode: DelegationMode::Reviewer,
        status: DelegationStatus::Failed,
        title: "Legacy probe".to_owned(),
        prompt: "Review.".to_owned(),
        cwd: "/tmp".to_owned(),
        agent: Agent::Codex,
        model: None,
        write_policy: DelegationWritePolicy::ReadOnly,
        base_revision: None,
        created_at: stamp_now(),
        started_at: Some(stamp_now()),
        completed_at: Some(stamp_now()),
        result: None,
        submitted_review_result: None,
        post_submission_transport_error: None,
        review_result_recovery_probe_attempt: Some(1),
        review_result_recovery_error: None,
        review_result_schema_version: None,
        queued_followup_prompt_id: None,
        review_result_submission_attempt: 1,
        acceptance_evaluation: None,
        attempt: DelegationAttemptState::default(),
    };
    let mut encoded = serde_json::to_value(&record).expect("delegation should serialize");
    assert!(
        encoded.get("reviewResultRecoveryProbeAttempt").is_none(),
        "current serializer must omit reviewResultRecoveryProbeAttempt"
    );
    encoded["reviewResultRecoveryProbeAttempt"] = json!(1);
    let decoded: DelegationRecord = serde_json::from_value(encoded)
        .expect("legacy JSON carrying reviewResultRecoveryProbeAttempt should deserialize");
    assert_eq!(
        decoded.review_result_recovery_probe_attempt, None,
        "deserializing a legacy persisted negative probe must invalidate it at boot"
    );
}

fn snapshot_sqlite_file(source: &std::path::Path, destination: &std::path::Path) {
    let src = rusqlite::Connection::open(source).expect("source sqlite database should open");
    src.execute(
        "VACUUM INTO ?1",
        rusqlite::params![destination.to_string_lossy().as_ref()],
    )
    .expect("sqlite VACUUM INTO snapshot should complete");
}

fn structured_review_request_with_summary(summary: &str) -> SubmitDelegationReviewResultRequest {
    let mut request = structured_review_request();
    request.summary = summary.to_owned();
    request
}

#[test]
fn crash_before_rearm_reaches_disk_does_not_reuse_occupied_attempt_or_answer_with_earlier_result() {
    let (temp_root, project_root, persistence_path, templates_path) = temp_delegation_state_paths();
    let crashed_persistence_path = persistence_path.with_file_name("crashed-state.sqlite");
    let block_rearm_writes = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let block_rearm_writes_hook = Arc::clone(&block_rearm_writes);
    let (rearm_blocked_tx, rearm_blocked_rx) = mpsc::channel();
    let (release_persist_tx, release_persist_rx) = mpsc::channel();
    let release_persist_rx = std::sync::Mutex::new(Some(release_persist_rx));
    let rearm_blocked_tx = std::sync::Mutex::new(Some(rearm_blocked_tx));

    let parent_session_id;
    let delegation_id;
    let child_session_id;
    let attempt_2_request =
        structured_review_request_with_summary("Orphaned attempt 2 review before crash.");
    let attempt_2_receipt_id;
    {
        TEST_BOOT_PERSIST_WRITE_HOOK.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move |_delta, _shutdown_requested| {
                if block_rearm_writes_hook.load(Ordering::Acquire) {
                    if let Some(tx) = rearm_blocked_tx
                        .lock()
                        .expect("hook channel mutex poisoned")
                        .take()
                    {
                        let _ = tx.send(());
                    }
                    if let Some(rx) = release_persist_rx
                        .lock()
                        .expect("hook release mutex poisoned")
                        .take()
                    {
                        phase_sync::receive(&rx, "release blocked persist worker after crash copy");
                    }
                }
                Ok(())
            }));
        });
        let mut raw_state = boot_on_delegation_root(&temp_root, || {
            AppState::new_with_paths(
                project_root.to_string_lossy().into_owned(),
                persistence_path.clone(),
                templates_path.clone(),
            )
            .expect("initial host with write-behind persistence worker should boot")
        });
        raw_state.agent_runtime_spawning_enabled = false;
        let state = BootState::new(raw_state);
        assert!(
            state.persist_worker_alive.load(Ordering::Acquire),
            "regression must run with the write-behind persistence worker connected"
        );
        state
            .run_post_listen_boot()
            .expect("initial post-listen boot should succeed");

        parent_session_id = test_session_id(&state, Agent::Codex);
        (delegation_id, child_session_id) =
            install_required_review_delegation(&state, &parent_session_id);

        // Complete attempt 1 and wait for the connected write-behind worker to
        // commit it durably to primary SQLite.
        state
            .submit_delegation_review_result(
                &child_session_id,
                structured_review_request_with_summary("Attempt 1 persisted review."),
            )
            .expect("attempt 1 structured review submission should succeed");
        finish_delegation_child_with_assistant_text(&state, &child_session_id, "Attempt 1 done.");
        let attempt_1_packet = state
            .get_delegation_result(&parent_session_id, &delegation_id)
            .expect("attempt 1 result should resolve");
        assert_eq!(attempt_1_packet.result.status, DelegationStatus::Completed);
        assert_eq!(attempt_1_packet.submission_attempt, Some(1));
        let completed_attempt_1 = {
            let inner = state.inner.lock().expect("state mutex poisoned");
            inner
                .delegations
                .iter()
                .find(|record| record.id == delegation_id)
                .expect("attempt 1 delegation should exist")
                .clone()
        };
        let fence_clock = EngramBudgetClock::scripted();
        let (fence, waiter) = PersistFence::new_with_clock(
            PersistFenceTarget::Delegation(Box::new(completed_attempt_1)),
            fence_clock.now() + Duration::from_secs(30),
            fence_clock,
        );
        state
            .persist_tx
            .send(PersistRequest::Fence(Box::new(fence)))
            .expect("attempt 1 persist fence should enqueue");
        waiter
            .wait()
            .expect("connected write-behind worker must persist attempt 1");

        // Block the write-behind persistence worker before rearming attempt 2 so
        // the rearm never reaches primary disk while attempt 2's review result
        // commits synchronously to coordination SQLite.
        install_delegation_codex_runtime(&state, "crash-before-rearm-disk-1");
        block_rearm_writes.store(true, Ordering::Release);
        let rearmed = state
            .followup_delegation(
                &parent_session_id,
                &delegation_id,
                "Run attempt 2 before crash.".to_owned(),
            )
            .expect("attempt 2 follow-up should rearm in memory");
        assert_eq!(rearmed.delegation.review_result_submission_attempt, 2);
        phase_sync::receive(
            &rearm_blocked_rx,
            "write-behind worker paused before writing attempt 2 rearm to primary disk",
        );

        let attempt_2_receipt = state
            .submit_delegation_review_result(&child_session_id, attempt_2_request.clone())
            .expect("attempt 2 review result should append durably to coordination mailbox");
        assert!(!attempt_2_receipt.duplicate);
        attempt_2_receipt_id = attempt_2_receipt.message_id;

        // Capture the exact primary SQLite image as of the crash (still at
        // attempt 1 Completed) while coordination SQLite holds attempt 2.
        snapshot_sqlite_file(&persistence_path, &crashed_persistence_path);
        let crashed_disk = load_state(&crashed_persistence_path)
            .expect("crashed primary state should load")
            .expect("crashed primary state should exist");
        let saved = crashed_disk
            .delegations
            .iter()
            .find(|record| record.id == delegation_id)
            .expect("delegation should exist in crashed primary state");
        assert_eq!(saved.status, DelegationStatus::Completed);
        assert_eq!(
            saved.review_result_submission_attempt, 1,
            "attempt 2 rearm must not have reached primary disk before crash"
        );
        assert!(
            state
                .mailbox_store
                .read_delegation_review_result_for_recovery(
                    &child_session_id,
                    &delegation_review_result_idempotency_key(&delegation_id, 2),
                )
                .expect("attempt 2 mailbox lookup should succeed")
                .is_some(),
            "attempt 2 review envelope must be durably present in coordination mailbox"
        );

        // Unblock the old worker so BootState teardown joins cleanly.
        release_persist_tx
            .send(())
            .expect("should unblock old persist worker for teardown");
    }

    // Reboot from the crashed primary SQLite image with the surviving
    // coordination SQLite store and a fresh connected write-behind worker.
    let mut raw_restarted = boot_on_delegation_root(&temp_root, || {
        AppState::new_with_paths(
            project_root.to_string_lossy().into_owned(),
            crashed_persistence_path.clone(),
            templates_path.clone(),
        )
        .expect("restarted host with write-behind persistence worker should boot")
    });
    raw_restarted.agent_runtime_spawning_enabled = false;
    let restarted = BootState::new(raw_restarted);
    assert!(restarted.persist_worker_alive.load(Ordering::Acquire));
    restarted
        .run_post_listen_boot()
        .expect("post-listen boot after crash should succeed");
    assert!(
        restarted
            .mailbox_store
            .read_delegation_review_result_for_recovery(
                &child_session_id,
                &delegation_review_result_idempotency_key(&delegation_id, 2),
            )
            .expect("restarted host mailbox lookup should succeed")
            .is_some(),
        "restarted host must open the surviving coordination.sqlite holding attempt 2"
    );
    install_delegation_codex_runtime(&restarted, "crash-before-rearm-disk-2");

    // Next follow-up after crash must NOT reuse occupied attempt 2.
    let post_crash_followup = restarted
        .followup_delegation(
            &parent_session_id,
            &delegation_id,
            "Run a fresh review after crash.".to_owned(),
        )
        .expect("post-crash follow-up should rearm cleanly");
    assert_ne!(
        post_crash_followup
            .delegation
            .review_result_submission_attempt,
        2,
        "post-crash follow-up must skip occupied attempt 2"
    );
    assert_eq!(
        post_crash_followup
            .delegation
            .review_result_submission_attempt,
        3
    );

    // Criterion 2 (unsubmitted failure path): if this new attempt finishes
    // without submitting its own structured result, recovery must fail closed
    // and never answer with orphaned attempt 2's accepted result.
    finish_delegation_child_with_assistant_text(
        &restarted,
        &child_session_id,
        "Attempt 3 exited without submitting.",
    );
    let unsubmitted_attempt_3 = restarted
        .get_delegation_result(&parent_session_id, &delegation_id)
        .expect("unsubmitted attempt 3 should fail closed");
    assert_eq!(unsubmitted_attempt_3.submission_attempt, Some(3));
    assert_eq!(
        unsubmitted_attempt_3.result.status,
        DelegationStatus::Failed
    );
    assert_ne!(
        unsubmitted_attempt_3.result.summary, attempt_2_request.summary,
        "an unsubmitted new attempt must never be answered with an earlier attempt's result"
    );

    // Next follow-up publishes its own distinct result cleanly.
    let distinct_followup = restarted
        .followup_delegation(
            &parent_session_id,
            &delegation_id,
            "Publish a distinct post-crash review.".to_owned(),
        )
        .expect("follow-up for distinct post-crash review should succeed");
    assert_eq!(
        distinct_followup
            .delegation
            .review_result_submission_attempt,
        4
    );
    let attempt_4_summary = "Attempt 4 fresh review after crash.";
    let attempt_4_receipt = restarted
        .submit_delegation_review_result(
            &child_session_id,
            structured_review_request_with_summary(attempt_4_summary),
        )
        .expect("new attempt must publish its own distinct structured review result");
    assert!(!attempt_4_receipt.duplicate);
    assert_ne!(attempt_4_receipt.message_id, attempt_2_receipt_id);
    finish_delegation_child_with_assistant_text(&restarted, &child_session_id, "Attempt 4 done.");
    let attempt_4_packet = restarted
        .get_delegation_result_selected(
            &parent_session_id,
            &delegation_id,
            &DelegationResultSelection::default(),
        )
        .expect("attempt 4 result packet should resolve");
    assert_eq!(attempt_4_packet.submission_attempt, Some(4));
    assert_eq!(attempt_4_packet.result.status, DelegationStatus::Completed);
    assert_eq!(attempt_4_packet.result.summary, attempt_4_summary);
    assert!(
        attempt_4_packet
            .retained_review_attempts
            .iter()
            .any(|entry| entry.submission_attempt == 1)
            && attempt_4_packet
                .retained_review_attempts
                .iter()
                .any(|entry| entry.submission_attempt == 4),
        "retained review attempt chain must stay valid across skipped occupied attempt 2"
    );

    // Criterion 2 (identical payload path): submitting the same payload as the
    // earlier orphaned attempt on a new attempt gets a fresh non-duplicate
    // receipt under the new attempt rather than attempt 2's accepted receipt.
    let identical_payload_followup = restarted
        .followup_delegation(
            &parent_session_id,
            &delegation_id,
            "Submit an identical review payload on a new attempt.".to_owned(),
        )
        .expect("follow-up for identical payload check should succeed");
    assert_eq!(
        identical_payload_followup
            .delegation
            .review_result_submission_attempt,
        5
    );
    let attempt_5_receipt = restarted
        .submit_delegation_review_result(&child_session_id, attempt_2_request)
        .expect("new attempt with identical payload must publish cleanly under attempt 5");
    assert!(
        !attempt_5_receipt.duplicate,
        "new attempt must not be answered as a duplicate of an earlier attempt's accepted result"
    );
    assert_ne!(attempt_5_receipt.message_id, attempt_2_receipt_id);
}

#[test]
fn occupied_review_attempt_scan_uses_covering_index_handles_numeric_order_and_capacity_limit() {
    let (state, _root_sender_id, parent_session_id) = mailbox_test_state();
    install_delegation_codex_runtime(&state, "occupied-review-attempt-edges");
    let (delegation_id, child_session_id) =
        install_required_review_delegation(&state, &parent_session_id);

    // Complete attempt 1 normally.
    state
        .submit_delegation_review_result(
            &child_session_id,
            structured_review_request_with_summary("Attempt 1 baseline."),
        )
        .expect("attempt 1 submission should succeed");
    finish_delegation_child_with_assistant_text(&state, &child_session_id, "Attempt 1 done.");
    state
        .get_delegation_result(&parent_session_id, &delegation_id)
        .expect("attempt 1 result should resolve");

    // Verify SQLite uses the covering UNIQUE(sender_session_id, idempotency_key)
    // index with no full table scan or temporary B-tree.
    {
        let connection = state
            .mailbox_store
            .connection()
            .expect("mailbox store connection should open");
        let (prefix, upper) = delegation_review_result_key_bounds(&delegation_id);
        let plan_sql = format!("EXPLAIN QUERY PLAN {DELEGATION_REVIEW_RESULT_KEYS_BY_CHILD_SQL}");
        let mut stmt = connection
            .prepare(&plan_sql)
            .expect("EXPLAIN QUERY PLAN should prepare");
        let details = stmt
            .query_map(
                rusqlite::params![&child_session_id, &prefix, &upper],
                |row| row.get::<_, String>(3),
            )
            .expect("EXPLAIN QUERY PLAN should execute")
            .collect::<rusqlite::Result<Vec<_>>>()
            .expect("EXPLAIN QUERY PLAN rows should decode");
        assert!(
            details
                .iter()
                .any(|detail| detail.contains("USING COVERING INDEX")),
            "occupied attempt lookup must use a covering index: {details:?}"
        );
        assert!(
            details
                .iter()
                .all(|detail| !detail.contains("SCAN") && !detail.contains("USE TEMP B-TREE")),
            "occupied attempt lookup must not scan or allocate a temp B-tree: {details:?}"
        );
    }

    // Seed orphaned attempts 2 and 10 (where "10" sorts before "2"
    // lexicographically) plus a sibling delegation whose ID shares this
    // delegation's prefix, and verify numeric max picks 11.
    let seed_orphaned_attempt = |del_id: &str, attempt: u32| {
        let envelope = DelegationReviewMailboxResult {
            schema_version: DELEGATION_REVIEW_RESULT_SCHEMA_VERSION,
            kind: DELEGATION_REVIEW_RESULT_KIND.to_owned(),
            delegation_id: del_id.to_owned(),
            child_session_id: child_session_id.clone(),
            submission_attempt: attempt,
            status: DelegationStatus::Completed,
            summary: format!("Orphaned attempt {attempt}."),
            findings: Vec::new(),
            commands_run: Vec::new(),
            files_inspected: Vec::new(),
            notes: Vec::new(),
            suggested_tracker_updates: Vec::new(),
        };
        state
            .mailbox_store
            .append_delegation_review_result(&MailboxAppendInput {
                sender_session_id: child_session_id.clone(),
                sender_name: "Structured reviewer".to_owned(),
                target_session_id: parent_session_id.clone(),
                target_name: "Parent".to_owned(),
                body: serde_json::to_string(&envelope).expect("envelope should serialize"),
                idempotency_key: delegation_review_result_idempotency_key(del_id, attempt),
                topic: Some(DELEGATION_REVIEW_RESULT_TOPIC.to_owned()),
                state_stamp: Some(format!("{del_id}:{attempt}")),
            })
            .expect("orphaned review envelope seed should commit");
    };
    seed_orphaned_attempt(&delegation_id, 2);
    seed_orphaned_attempt(&delegation_id, 10);
    seed_orphaned_attempt(&format!("{delegation_id}-99"), 50);

    let followup_11 = state
        .followup_delegation(
            &parent_session_id,
            &delegation_id,
            "Skip numeric max 10 to 11.".to_owned(),
        )
        .expect("follow-up should skip lexicographically smaller attempt 10 and pick 11");
    assert_eq!(followup_11.delegation.review_result_submission_attempt, 11);

    let attempt_11_receipt = state
        .submit_delegation_review_result(
            &child_session_id,
            structured_review_request_with_summary("Attempt 11 review."),
        )
        .expect("attempt 11 submission should succeed");
    assert!(!attempt_11_receipt.duplicate);
    finish_delegation_child_with_assistant_text(&state, &child_session_id, "Attempt 11 done.");
    let packet_11 = state
        .get_delegation_result(&parent_session_id, &delegation_id)
        .expect("attempt 11 result should resolve");
    assert_eq!(packet_11.submission_attempt, Some(11));

    // When MAX_RETAINED_REVIEW_ATTEMPTS (64) is already occupied in the
    // mailbox, follow-up must fail closed with capacity exhausted instead of
    // reusing an occupied attempt number.
    seed_orphaned_attempt(&delegation_id, MAX_RETAINED_REVIEW_ATTEMPTS);
    let capacity_err = state
        .followup_delegation(
            &parent_session_id,
            &delegation_id,
            "Must refuse when attempt 64 is already occupied.".to_owned(),
        )
        .err()
        .expect("follow-up past occupied MAX_RETAINED_REVIEW_ATTEMPTS must be refused");
    assert_eq!(capacity_err.status, StatusCode::CONFLICT);
    assert!(
        capacity_err.message.contains("capacity is exhausted"),
        "unexpected error: {}",
        capacity_err.message
    );
}

#[test]
fn crash_with_captured_unsubmitted_custody_slot_skips_occupied_attempt_instead_of_wedging() {
    let (state, _root_sender_id, parent_session_id) = mailbox_test_state();
    install_delegation_codex_runtime(&state, "captured-unsubmitted-custody-skip");
    let (delegation_id, child_session_id) =
        install_required_review_delegation(&state, &parent_session_id);

    // Complete attempt 1 and retain it.
    state
        .submit_delegation_review_result(
            &child_session_id,
            structured_review_request_with_summary("Attempt 1 completed."),
        )
        .expect("attempt 1 submission should succeed");
    finish_delegation_child_with_assistant_text(&state, &child_session_id, "Attempt 1 done.");
    let attempt_1_packet = state
        .get_delegation_result(&parent_session_id, &delegation_id)
        .expect("attempt 1 result should resolve");
    assert_eq!(attempt_1_packet.submission_attempt, Some(1));
    let attempt_1_record = {
        let inner = state.inner.lock().expect("state mutex poisoned");
        inner
            .delegations
            .iter()
            .find(|record| record.id == delegation_id)
            .expect("delegation should exist")
            .clone()
    };

    // Follow-up into attempt 2, fail attempt 2 WITHOUT a structured mailbox
    // submission, and retain attempt 2's terminal failure in custody.
    let followup_2 = state
        .followup_delegation(
            &parent_session_id,
            &delegation_id,
            "Run attempt 2 without structured submission.".to_owned(),
        )
        .expect("attempt 2 follow-up should succeed");
    assert_eq!(followup_2.delegation.review_result_submission_attempt, 2);
    finish_delegation_child_with_assistant_text(
        &state,
        &child_session_id,
        "Attempt 2 failed without submitting.",
    );
    let attempt_2_packet = state
        .get_delegation_result_selected(
            &parent_session_id,
            &delegation_id,
            &DelegationResultSelection::default(),
        )
        .expect("attempt 2 failure packet should retain custody");
    assert_eq!(attempt_2_packet.submission_attempt, Some(2));
    assert_eq!(attempt_2_packet.result.status, DelegationStatus::Failed);

    // Roll primary delegation state back to attempt 1 (simulating a crash
    // before attempt 2 reached primary disk while custody slot 2 is durable).
    {
        let mut inner = state.inner.lock().expect("state mutex poisoned");
        let index = inner
            .find_delegation_index(&delegation_id)
            .expect("delegation should exist");
        inner.delegations[index] = attempt_1_record;
        let child_index = inner
            .find_session_index(&child_session_id)
            .expect("child session should exist");
        inner.sessions[child_index].session.status = SessionStatus::Idle;
        state.commit_locked(&mut inner).unwrap();
    }

    // Next follow-up must skip captured attempt 2 and advance to attempt 3.
    let followup_3 = state
        .followup_delegation(
            &parent_session_id,
            &delegation_id,
            "Recover past captured unsubmitted attempt 2.".to_owned(),
        )
        .expect("follow-up must skip captured custody attempt 2 rather than wedging");
    assert_eq!(followup_3.delegation.review_result_submission_attempt, 3);
}

#[test]
fn crash_after_pending_custody_commit_retires_orphan_and_publishes_new_attempt() {
    let (temp_root, project_root, persistence_path, templates_path) = temp_delegation_state_paths();
    let crashed_persistence_path = persistence_path.with_file_name("crashed-pending-state.sqlite");
    let block_rearm_writes = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let block_rearm_writes_hook = Arc::clone(&block_rearm_writes);
    let (rearm_blocked_tx, rearm_blocked_rx) = mpsc::channel();
    let (release_persist_tx, release_persist_rx) = mpsc::channel();
    let release_persist_rx = std::sync::Mutex::new(Some(release_persist_rx));
    let rearm_blocked_tx = std::sync::Mutex::new(Some(rearm_blocked_tx));

    let parent_session_id;
    let delegation_id;
    let child_session_id;
    let attempt_2_summary = "Attempt 2 durably submitted before pending-custody crash.";
    let attempt_2_receipt_id;
    {
        TEST_BOOT_PERSIST_WRITE_HOOK.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move |_delta, _shutdown_requested| {
                if block_rearm_writes_hook.load(Ordering::Acquire) {
                    if let Some(tx) = rearm_blocked_tx
                        .lock()
                        .expect("hook channel mutex poisoned")
                        .take()
                    {
                        let _ = tx.send(());
                    }
                    if let Some(rx) = release_persist_rx
                        .lock()
                        .expect("hook release mutex poisoned")
                        .take()
                    {
                        phase_sync::receive(
                            &rx,
                            "release blocked persist worker after pending-custody crash copy",
                        );
                    }
                }
                Ok(())
            }));
        });
        let mut raw_state = boot_on_delegation_root(&temp_root, || {
            AppState::new_with_paths(
                project_root.to_string_lossy().into_owned(),
                persistence_path.clone(),
                templates_path.clone(),
            )
            .expect("initial host with write-behind persistence worker should boot")
        });
        raw_state.agent_runtime_spawning_enabled = false;
        let state = BootState::new(raw_state);
        assert!(
            state.persist_worker_alive.load(Ordering::Acquire),
            "regression must run with the write-behind persistence worker connected"
        );
        state
            .run_post_listen_boot()
            .expect("initial post-listen boot should succeed");

        parent_session_id = test_session_id(&state, Agent::Codex);
        (delegation_id, child_session_id) =
            install_required_review_delegation(&state, &parent_session_id);

        // Complete attempt 1 and wait for the connected write-behind worker to
        // commit it durably to primary SQLite.
        state
            .submit_delegation_review_result(
                &child_session_id,
                structured_review_request_with_summary("Attempt 1 persisted review."),
            )
            .expect("attempt 1 structured review submission should succeed");
        finish_delegation_child_with_assistant_text(&state, &child_session_id, "Attempt 1 done.");
        let attempt_1_packet = state
            .get_delegation_result(&parent_session_id, &delegation_id)
            .expect("attempt 1 result should resolve");
        assert_eq!(attempt_1_packet.result.status, DelegationStatus::Completed);
        let completed_attempt_1 = {
            let inner = state.inner.lock().expect("state mutex poisoned");
            inner
                .delegations
                .iter()
                .find(|record| record.id == delegation_id)
                .expect("attempt 1 delegation should exist")
                .clone()
        };
        let fence_clock = EngramBudgetClock::scripted();
        let (fence, waiter) = PersistFence::new_with_clock(
            PersistFenceTarget::Delegation(Box::new(completed_attempt_1)),
            fence_clock.now() + Duration::from_secs(30),
            fence_clock,
        );
        state
            .persist_tx
            .send(PersistRequest::Fence(Box::new(fence)))
            .expect("attempt 1 persist fence should enqueue");
        waiter
            .wait()
            .expect("connected write-behind worker must persist attempt 1");

        // Block primary writes before rearming attempt 2, let attempt 2
        // durably submit and finish in memory, then abort custody retention
        // right after the pending candidate commit and before confirmation.
        install_delegation_codex_runtime(&state, "crash-pending-custody-1");
        block_rearm_writes.store(true, Ordering::Release);
        let rearmed = state
            .followup_delegation(
                &parent_session_id,
                &delegation_id,
                "Run attempt 2 before pending-custody crash.".to_owned(),
            )
            .expect("attempt 2 follow-up should rearm in memory");
        assert_eq!(rearmed.delegation.review_result_submission_attempt, 2);
        phase_sync::receive(
            &rearm_blocked_rx,
            "write-behind worker paused before writing attempt 2 rearm to primary disk",
        );

        let attempt_2_receipt = state
            .submit_delegation_review_result(
                &child_session_id,
                structured_review_request_with_summary(attempt_2_summary),
            )
            .expect("attempt 2 review result should append durably");
        assert!(!attempt_2_receipt.duplicate);
        attempt_2_receipt_id = attempt_2_receipt.message_id;
        finish_delegation_child_with_assistant_text(&state, &child_session_id, "Attempt 2 done.");
        let attempt_2_result = state
            .get_delegation_result(&parent_session_id, &delegation_id)
            .expect("attempt 2 should become terminal in memory");
        assert_eq!(attempt_2_result.submission_attempt, Some(2));

        // Stop `retain_review_attempt(2)` after the pending custody candidate
        // commits to coordination.sqlite and before the publication proof
        // commits, leaving slot 2 with candidate=Some and publication=None.
        let hook_state = (*state).clone();
        let hook_delegation_id = delegation_id.clone();
        TEST_REVIEW_ATTEMPT_AFTER_APPEND.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move || {
                let mut inner = hook_state.inner.lock().expect("state mutex poisoned");
                let index = inner
                    .find_delegation_index(&hook_delegation_id)
                    .expect("delegation should exist");
                inner.delegations[index]
                    .result
                    .as_mut()
                    .expect("terminal result should exist")
                    .summary = "Simulated crash before publication confirmation.".to_owned();
                false
            }));
        });
        let retain_err = state
            .retain_review_attempt(&parent_session_id, &delegation_id, 2)
            .err()
            .expect("cut mutation hook must stop attempt 2 before publication confirmation");
        assert_eq!(retain_err.status, StatusCode::CONFLICT);

        // Confirm coordination.sqlite now holds BOTH attempt 2's durable
        // mailbox submission AND attempt 2's unpublished pending custody slot,
        // while primary SQLite is still at attempt 1 Completed.
        let key = state
            .mailbox_store
            .review_attempt_auth_key(false)
            .expect("auth key read should succeed")
            .expect("auth key should exist");
        let rows = state
            .review_custody_rows_read_only(Some(&child_session_id), &delegation_id)
            .expect("custody rows should read");
        let slots = decode_review_slots(
            &rows,
            &parent_session_id,
            &delegation_id,
            &child_session_id,
            &DelegationWritePolicy::ReadOnly,
            &key,
        )
        .expect("custody slots should decode");
        assert!(
            slots.iter().any(|slot| {
                slot.submission_attempt == 2
                    && slot.candidate.is_some()
                    && slot.publication.is_none()
            }),
            "slot 2 must hold an unpublished pending candidate before reboot"
        );
        snapshot_sqlite_file(&persistence_path, &crashed_persistence_path);
        release_persist_tx
            .send(())
            .expect("should unblock old persist worker for teardown");
    }

    // Reboot from the crashed primary SQLite image (attempt 1) with the
    // surviving coordination.sqlite (occupied attempt 2 mailbox result +
    // unpublished pending custody slot 2).
    let mut raw_restarted = boot_on_delegation_root(&temp_root, || {
        AppState::new_with_paths(
            project_root.to_string_lossy().into_owned(),
            crashed_persistence_path.clone(),
            templates_path.clone(),
        )
        .expect("restarted host with write-behind persistence worker should boot")
    });
    raw_restarted.agent_runtime_spawning_enabled = false;
    let restarted = BootState::new(raw_restarted);
    assert!(restarted.persist_worker_alive.load(Ordering::Acquire));
    restarted
        .run_post_listen_boot()
        .expect("post-listen boot after pending-custody crash should succeed");
    install_delegation_codex_runtime(&restarted, "crash-pending-custody-2");

    // First post-crash follow-up must NOT wedge with 409 on the orphaned
    // pending attempt-2 candidate: it retires the unpublished candidate,
    // skips occupied attempt 2, rearms attempt 3, and publishes attempt 3's
    // own result cleanly.
    let followup = restarted
        .followup_delegation(
            &parent_session_id,
            &delegation_id,
            "Publish attempt 3 after pending-custody crash.".to_owned(),
        )
        .expect("first post-crash follow-up must retire orphaned pending candidate and rearm");
    assert_eq!(followup.delegation.review_result_submission_attempt, 3);

    let attempt_3_summary = "Attempt 3 fresh review after pending-custody crash.";
    let attempt_3_receipt = restarted
        .submit_delegation_review_result(
            &child_session_id,
            structured_review_request_with_summary(attempt_3_summary),
        )
        .expect("first post-crash attempt must publish its own structured review result");
    assert!(!attempt_3_receipt.duplicate);
    assert_ne!(attempt_3_receipt.message_id, attempt_2_receipt_id);
    finish_delegation_child_with_assistant_text(&restarted, &child_session_id, "Attempt 3 done.");

    let packet = restarted
        .get_delegation_result_selected(
            &parent_session_id,
            &delegation_id,
            &DelegationResultSelection::default(),
        )
        .expect("attempt 3 result packet should resolve");
    assert_eq!(packet.submission_attempt, Some(3));
    assert_eq!(packet.result.status, DelegationStatus::Completed);
    assert_eq!(packet.result.summary, attempt_3_summary);
    assert_ne!(packet.result.summary, attempt_2_summary);
    assert!(
        packet
            .retained_review_attempts
            .iter()
            .any(|entry| entry.submission_attempt == 1)
            && packet
                .retained_review_attempts
                .iter()
                .any(|entry| entry.submission_attempt == 3),
        "retained review attempt chain must publish attempt 1 and attempt 3 after retiring orphaned pending attempt 2"
    );
}
