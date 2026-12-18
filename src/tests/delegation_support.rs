//! Shared delegation test helpers split out of `src/tests/delegations.rs`.
//!
//! This module owns small utilities used by focused delegation test modules.
//! It deliberately does not own assertions or scenario-specific setup; those
//! stay with the tests that describe the behavior being pinned.

use super::*;

pub(super) fn confirm_parent_wake(
    writer: &super::prompt_delivery::DeliveryWriter,
    input: &mpsc::Receiver<CodexRuntimeCommand>,
    parent: &str,
) {
    use super::prompt_delivery::HeldFence;
    // Earlier commands on this shared wire belong to the children.
    assert!(!input.try_iter().any(
        |c| matches!(c, CodexRuntimeCommand::Prompt { session_id, .. } if session_id == parent)
    ));
    writer.take(HeldFence::Durability).finish(Ok(()));
    let attempt = writer.take(HeldFence::WriteAhead);
    assert!(matches!(input.try_recv(), Err(mpsc::TryRecvError::Empty)));
    attempt.finish(Ok(()));
    assert!(
        matches!(phase_sync::receive(input, "parent wait resume"), CodexRuntimeCommand::Prompt {session_id, ..} if session_id == parent)
    );
}

pub(super) fn install_required_review_delegation(
    state: &AppState,
    parent_session_id: &str,
) -> (String, String) {
    let mut inner = state.inner.lock().expect("state mutex poisoned");
    let delegation_id = inner.next_delegation_id();
    let child = inner.create_session(
        Agent::Codex,
        Some("Structured reviewer".to_owned()),
        "/tmp".to_owned(),
        None,
        None,
    );
    let child_session_id = child.session.id.clone();
    let child_index = inner
        .find_session_index(&child_session_id)
        .expect("review child should exist");
    inner.sessions[child_index].session.parent_delegation_id = Some(delegation_id.clone());
    inner.delegations.push(DelegationRecord {
        original_project_id: None,
        project_basis_recorded: false,
        id: delegation_id.clone(),
        parent_session_id: parent_session_id.to_owned(),
        child_session_id: child_session_id.clone(),
        mode: DelegationMode::Reviewer,
        status: DelegationStatus::Running,
        title: "Structured review".to_owned(),
        prompt: "Use the repository's review workflow.".to_owned(),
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
        review_result_submission_attempt: 1,
        acceptance_evaluation: None,
        attempt: DelegationAttemptState::default(),
    });
    state.commit_locked(&mut inner).unwrap();
    (delegation_id, child_session_id)
}

pub(super) fn structured_review_request() -> SubmitDelegationReviewResultRequest {
    SubmitDelegationReviewResultRequest {
        schema_version: DELEGATION_REVIEW_RESULT_SCHEMA_VERSION,
        status: DelegationStatus::Completed,
        summary: "One medium issue found.".to_owned(),
        findings: vec![SubmitDelegationReviewFinding {
            severity: "Medium".to_owned(),
            file: Some("src/example.rs".to_owned()),
            line: Some(42),
            message: "The exact structured finding survives regardless of reviewer prose."
                .to_owned(),
        }],
        commands_run: vec![SubmitDelegationReviewCommand {
            command: "git status --short".to_owned(),
            status: DelegationReviewCommandStatus::Success,
        }],
        files_inspected: vec!["src/example.rs".to_owned()],
        notes: vec!["Review lenses ran inline.".to_owned()],
        suggested_tracker_updates: vec![
            "Proposal only: bug, priority 2 — preserve the exact finding.".to_owned(),
        ],
    }
}

pub(super) fn finish_delegation_child_with_assistant_text(
    state: &AppState,
    child_session_id: &str,
    text: &str,
) {
    let mut inner = state.inner.lock().expect("state mutex poisoned");
    let child_index = inner
        .find_session_index(child_session_id)
        .expect("child session should exist");
    let message_id = inner.next_message_id();
    let child = inner
        .session_mut_by_index(child_index)
        .expect("child session index should be valid");
    push_message_on_record(
        child,
        Message::Text {
            attachments: Vec::new(),
            id: message_id,
            timestamp: stamp_now(),
            author: Author::Assistant,
            text: text.to_owned(),
            expanded_text: None,
            source: None,
        },
    );
    child.session.status = SessionStatus::Idle;
    child.session.preview = text.lines().last().unwrap_or_default().to_owned();
    state.commit_locked(&mut inner).unwrap();
}

pub(super) fn mark_delegation_as_unstructured_explorer(state: &AppState, delegation_id: &str) {
    let mut inner = state.inner.lock().expect("state mutex poisoned");
    let delegation_index = inner
        .find_delegation_index(delegation_id)
        .expect("delegation should exist");
    let delegation = &mut inner.delegations[delegation_index];
    delegation.mode = DelegationMode::Explorer;
    delegation.review_result_submission_attempt = 0;
    state.commit_locked(&mut inner).unwrap();
}

pub(super) fn test_app_state_with_delegation_codex_runtime(
    runtime_id: &str,
) -> (AppState, mpsc::Receiver<CodexRuntimeCommand>) {
    let state = super::test_app_state();
    let (runtime, input_rx, _process) = test_shared_codex_runtime(runtime_id);
    install_single_wire_codex_fixture(&state, Some(runtime));
    (state, input_rx)
}

pub(super) fn test_app_state_with_drained_delegation_codex_runtime(runtime_id: &str) -> AppState {
    let (state, input_rx) = test_app_state_with_delegation_codex_runtime(runtime_id);
    std::thread::spawn(move || while input_rx.recv().is_ok() {});
    state
}

/// A guarded root holding a project and a state store, for tests that boot
/// real states on it. Boot each one through [`boot_on_delegation_root`].
pub(super) fn temp_delegation_state_paths() -> (Arc<TestTempRoot>, PathBuf, PathBuf, PathBuf) {
    let temp_root = Arc::new(TestTempRoot::create("termal-delegation"));
    let project_root = temp_root.path().join("project");
    let state_root = temp_root.path().join("state");
    fs::create_dir_all(&project_root).expect("project root should exist");
    fs::create_dir_all(&state_root).expect("state root should exist");
    (
        temp_root,
        project_root,
        state_root.join("termal.sqlite"),
        state_root.join("orchestrators.json"),
    )
}

/// Boots a state on a [`temp_delegation_state_paths`] root that holds that
/// root from construction, so every clone of it, including the ones its own
/// boot hands to workers, shares the root. The root is then removed only
/// after the last of them drops, and no late commit can recreate the store
/// under a removed root. A root kept alive that way outlives its test, and
/// the wrapper's leftover report names the test that created it.
pub(super) fn boot_on_delegation_root(
    root: &Arc<TestTempRoot>,
    boot: impl FnOnce() -> AppState,
) -> AppState {
    let state = boot_on_test_temp_root(root, boot);
    assert!(
        state
            .test_temp_root
            .as_ref()
            .is_some_and(|held| Arc::ptr_eq(held, root)),
        "a state booted on a delegation root must hold that root"
    );
    state
}
pub(super) fn install_delegation_codex_runtime(state: &AppState, runtime_id: &str) {
    let (runtime, input_rx, _process) = test_shared_codex_runtime(runtime_id);
    install_single_wire_codex_fixture(&state, Some(runtime));
    std::thread::spawn(move || while input_rx.recv().is_ok() {});
}
