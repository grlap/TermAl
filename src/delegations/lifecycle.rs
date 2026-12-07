// The end of a delegation: marking it failed or canceled, settling and
// detaching the child's runtime, removing a child session, and reconciling
// delegations when a session is removed. Does not own the cancel request
// (followup.rs), starting the child's turn (start.rs) or the refresh that
// observes a finished child (refresh.rs). New file, split from
// delegations.rs.

use crate::codex_delegation_release::{
    CodexDelegationRelease, CodexDelegationReleaseTicket, CodexTerminalArchive,
};
use crate::delegation_attempt_state::clear_delegation_attempt_presentation;
use crate::delegation_followup_admission::delegation_followup_awaits_first_turn;
use crate::delegation_review_results::terminalize_submitted_review_result_locked;
use crate::delegations::child_outcome::{
    child_current_turn_window_complete, latest_non_stop_current_turn_assistant_message_id,
};
use crate::delegations::read::delegation_uses_transcript_completeness_provenance;
use crate::delegations::refresh::update_parent_delegation_card_locked;
use crate::delegations::result_view::{
    compact_delegation_public_summary, record_delegation_workspace_observations,
};
use crate::delegations::{
    DelegationChildTranscriptDelta, DelegationLifecycleDelta, DetachedDelegationChildRuntime,
    RemovedSessionDelegationReconciliation,
};
use crate::messages::{
    cancel_pending_interaction_messages, global_message_index, push_message_on_record,
    session_message_count,
};
use crate::prompt_delivery::{
    QUEUE_REMOVAL_UNSENT_REASON, discard_deferred_stop_callbacks, handing_off_head,
    settle_removed_handing_off_head, settle_retired_runtime_attempt,
};
use crate::session_interaction::{clear_all_pending_requests, sync_pending_prompts};
use crate::session_runtime::{KillableRuntime, SessionRuntime};
use crate::state::StateInner;
use crate::turns::stamp_now;
use crate::wire::{
    Author, DelegationFinding, DelegationMode, DelegationResult, DelegationStatus, SessionStatus,
};
use crate::wire_messages::{Message, ParallelAgentStatus};
use std::sync::Arc;

pub(super) fn delegation_lifecycle_trace_reason(
    lifecycle_delta: Option<&DelegationLifecycleDelta>,
) -> &'static str {
    match lifecycle_delta {
        Some(DelegationLifecycleDelta::Updated { .. }) => "updated",
        Some(DelegationLifecycleDelta::Completed { .. }) => "completed",
        Some(DelegationLifecycleDelta::Failed { .. }) => "failed",
        Some(DelegationLifecycleDelta::Canceled { .. }) => "canceled",
        None => "none",
    }
}

pub(super) fn killable_runtime_shared_codex_session_id(runtime: &KillableRuntime) -> Option<&str> {
    match runtime {
        KillableRuntime::Codex(handle) => handle
            .shared_session
            .as_ref()
            .map(|shared_session| shared_session.session_id.as_str()),
        KillableRuntime::Claude(_) | KillableRuntime::Acp(_) => None,
    }
}

#[derive(Default)]
struct RemovedDelegationChildSession {
    runtime: Option<KillableRuntime>,
    codex_thread_id_to_ignore: Option<String>,
}

pub(crate) fn detach_terminal_delegation_child_runtime_locked(
    inner: &mut StateInner,
    delegation_index: usize,
) -> DetachedDelegationChildRuntime {
    let Some(delegation) = inner.delegations.get(delegation_index) else {
        return DetachedDelegationChildRuntime::default();
    };
    if !delegation_is_terminal(delegation.status) {
        return DetachedDelegationChildRuntime::default();
    }
    let child_session_id = delegation.child_session_id.clone();
    let release_eligible = matches!(
        delegation.status,
        DelegationStatus::Completed | DelegationStatus::Failed
    ) && delegation.result.is_some();
    let terminal = delegation.clone();
    let mut detached = detach_delegation_child_runtime_locked(inner, &child_session_id, None);
    if release_eligible {
        if let Some(KillableRuntime::Codex(handle)) = &detached.runtime {
            if let Some(shared) = &handle.shared_session {
                if let Some(index) = inner.find_session_index(&child_session_id) {
                    let child = &mut inner.sessions[index];
                    if let Some(thread_id) = child.external_session_id.clone() {
                        let release = Arc::new(CodexDelegationRelease::for_child(
                            shared.clone(),
                            terminal.clone(),
                            CodexTerminalArchive::of_record(child),
                        ));
                        child.codex_delegation_release = Some(release.clone());
                        detached.codex_release = Some(CodexDelegationReleaseTicket {
                            release,
                            session_id: child_session_id,
                            thread_id,
                            runtime: shared.runtime.clone(),
                            armed: true,
                            terminal: terminal.clone(),
                        });
                    }
                }
            }
        }
    }
    if detached.codex_release.is_some() {
        // Transfer cleanup ownership at reservation, before any caller can
        // launch a second detach_async that outlives the release barrier.
        detached.runtime = None;
    }
    detached
}

pub(crate) fn reconcile_delegations_for_removed_session_locked(
    inner: &mut StateInner,
    removed_session_id: &str,
) -> RemovedSessionDelegationReconciliation {
    if inner.defer_source_observation_removal(removed_session_id) {
        return RemovedSessionDelegationReconciliation {
            lifecycle_deltas: Vec::new(),
            runtimes_to_kill: Vec::new(),
            codex_thread_ids_to_ignore: Vec::new(),
        };
    }
    let mut child_session_ids_to_remove = Vec::<String>::new();
    let mut pending_parent_session_ids = vec![removed_session_id.to_owned()];
    while let Some(parent_session_id) = pending_parent_session_ids.pop() {
        for delegation in inner.delegations.iter() {
            if delegation.parent_session_id == parent_session_id
                && delegation.child_session_id != removed_session_id
                && !child_session_ids_to_remove
                    .iter()
                    .any(|child_session_id| child_session_id == &delegation.child_session_id)
            {
                let child_session_id = delegation.child_session_id.clone();
                pending_parent_session_ids.push(child_session_id.clone());
                child_session_ids_to_remove.push(child_session_id);
            }
        }
    }

    let mut impacted = Vec::new();
    let mut terminal_unavailable_indices = Vec::new();
    for (index, delegation) in inner.delegations.iter_mut().enumerate() {
        if delegation_is_terminal(delegation.status) {
            if delegation_uses_transcript_completeness_provenance(delegation)
                && !delegation.attempt.original_output_unavailable
                && (delegation.child_session_id == removed_session_id
                    || child_session_ids_to_remove
                        .iter()
                        .any(|child_session_id| child_session_id == &delegation.child_session_id))
            {
                delegation.attempt.original_output_unavailable = true;
                terminal_unavailable_indices.push(index);
            }
            continue;
        }
        if delegation.child_session_id == removed_session_id {
            impacted.push((index, "delegation child session was removed", false));
        } else if delegation.parent_session_id == removed_session_id
            || child_session_ids_to_remove
                .iter()
                .any(|child_session_id| child_session_id == &delegation.parent_session_id)
        {
            impacted.push((index, "delegation parent session was removed", true));
        }
    }
    for index in terminal_unavailable_indices {
        inner.mark_delegation_mutated(index);
    }

    let mut deltas = Vec::new();
    let mut runtimes_to_kill = Vec::new();
    let mut codex_thread_ids_to_ignore = Vec::new();
    for (index, detail, removed_parent_session) in impacted {
        if let Some(delta) =
            mark_delegation_failed_for_lifecycle_locked(inner, index, detail, true, false, false)
        {
            deltas.push(if removed_parent_session {
                strip_parent_card_delta(delta)
            } else {
                delta
            });
        }
    }
    for child_session_id in child_session_ids_to_remove {
        let removed_child = remove_delegation_child_session_locked(inner, &child_session_id);
        if let Some(runtime) = removed_child.runtime {
            runtimes_to_kill.push(runtime);
        }
        if let Some(thread_id) = removed_child.codex_thread_id_to_ignore {
            codex_thread_ids_to_ignore.push(thread_id);
        }
    }
    RemovedSessionDelegationReconciliation {
        lifecycle_deltas: deltas,
        runtimes_to_kill,
        codex_thread_ids_to_ignore,
    }
}

pub(crate) fn mark_delegation_failed_locked(
    inner: &mut StateInner,
    delegation_index: usize,
    detail: &str,
) -> Option<DelegationLifecycleDelta> {
    mark_delegation_failed_for_lifecycle_locked(
        inner,
        delegation_index,
        detail,
        false,
        false,
        false,
    )
}

pub(crate) fn mark_delegation_failed_before_start_locked(
    inner: &mut StateInner,
    delegation_index: usize,
    detail: &str,
    durable_submission_present: bool,
) -> Option<DelegationLifecycleDelta> {
    mark_delegation_failed_for_lifecycle_locked(
        inner,
        delegation_index,
        detail,
        false,
        true,
        durable_submission_present,
    )
}

fn mark_delegation_failed_for_lifecycle_locked(
    inner: &mut StateInner,
    delegation_index: usize,
    detail: &str,
    child_removed: bool,
    failed_before_start: bool,
    durable_submission_present: bool,
) -> Option<DelegationLifecycleDelta> {
    let delegation = inner.delegations.get(delegation_index)?;
    let failed_before_start =
        failed_before_start || delegation_followup_awaits_first_turn(inner, delegation);
    let child = inner
        .find_session_index(&delegation.child_session_id)
        .and_then(|child_index| inner.sessions.get(child_index));
    let tracks_transcript_completeness = matches!(
        delegation.mode,
        DelegationMode::Explorer | DelegationMode::Worker | DelegationMode::Reviewer
    );
    let submission_in_flight = delegation.mode == DelegationMode::Reviewer
        && inner
            .in_flight_delegation_review_submissions
            .get(&(
                delegation.id.clone(),
                delegation.review_result_submission_attempt,
            ))
            .is_some_and(|(count, _)| *count > 0);
    let has_provisional_submission = delegation.mode == DelegationMode::Reviewer
        && (delegation.submitted_review_result.is_some()
            || durable_submission_present
            || submission_in_flight);
    let original_output_unavailable =
        tracks_transcript_completeness && (failed_before_start || child_removed || child.is_none());
    let preserve_before_start_fence_on_promotion = failed_before_start
        && tracks_transcript_completeness
        && !delegation_is_terminal(delegation.status)
        && delegation
            .submitted_review_result
            .as_ref()
            .is_some_and(|result| {
                matches!(
                    result.status,
                    DelegationStatus::Completed | DelegationStatus::Failed
                )
            });
    let (findings_incomplete, confirmed_no_output) = if !tracks_transcript_completeness {
        (false, false)
    } else if failed_before_start {
        if has_provisional_submission {
            (true, false)
        } else {
            (false, true)
        }
    } else if let Some(child) = child {
        let has_output =
            latest_non_stop_current_turn_assistant_message_id(&child.session).is_some();
        let confirmed_no_output =
            !has_output && !has_provisional_submission && child_current_turn_window_complete(child);
        (!confirmed_no_output, confirmed_no_output)
    } else {
        // Child session is absent, so output presence is unknown; fail closed.
        (true, false)
    };
    if preserve_before_start_fence_on_promotion {
        inner.delegations[delegation_index]
            .attempt
            .original_output_unavailable = true;
    }
    mark_delegation_failed_with_details_locked(
        inner,
        delegation_index,
        detail,
        Vec::new(),
        Vec::new(),
        findings_incomplete,
        confirmed_no_output,
        original_output_unavailable,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
pub(super) fn mark_delegation_failed_with_details_locked(
    inner: &mut StateInner,
    delegation_index: usize,
    detail: &str,
    prose_findings: Vec<DelegationFinding>,
    worker_notes: Vec<String>,
    findings_incomplete: bool,
    confirmed_no_output: bool,
    original_output_unavailable: bool,
    failed_output_message_id: Option<String>,
) -> Option<DelegationLifecycleDelta> {
    let delegation = inner.delegations.get(delegation_index)?.clone();
    if delegation_is_terminal(delegation.status) {
        return None;
    }
    if let Some(result) = delegation
        .submitted_review_result
        .as_ref()
        .filter(|result| {
            matches!(
                result.status,
                DelegationStatus::Completed | DelegationStatus::Failed
            )
        })
        .cloned()
    {
        return terminalize_submitted_review_result_locked(
            inner,
            delegation_index,
            &delegation,
            result,
            Some(format!(
                "Child lifecycle failed after structured result submission: {}",
                detail.trim()
            )),
        );
    }
    let completed_at = stamp_now();
    let summary = detail.trim();
    let summary = if summary.is_empty() {
        "Delegation failed."
    } else {
        summary
    };
    let public_summary = compact_delegation_public_summary(summary);
    let mut recovery_notes = delegation
        .review_result_recovery_error
        .as_deref()
        .map(|reason| {
            vec![format!(
                "Durable structured review result was quarantined during recovery: {reason}"
            )]
        })
        .unwrap_or_default();
    if delegation.mode == DelegationMode::Worker {
        // These Notes came from the exact packet that selected the ordinary
        // failure. No independent scan may mix status and Notes from packets.
        // Missing-boundary handoff construction still clears them below.
        recovery_notes.extend(worker_notes);
    }
    let findings = if delegation.mode == DelegationMode::Reviewer {
        Vec::new()
    } else {
        prose_findings
    };
    let mut result = DelegationResult {
        base_revision: None,
        worktree_path: None,
        worker_output_unavailable: None,
        original_output_unavailable: None,
        reviewer_mcp_observations: Vec::new(),
        delegation_id: delegation.id.clone(),
        child_session_id: delegation.child_session_id.clone(),
        status: DelegationStatus::Failed,
        summary: summary.to_owned(),
        findings,
        findings_incomplete: Some(findings_incomplete),
        changed_files: Vec::new(),
        observed_workspace_changes: Vec::new(),
        observed_workspace_changes_omitted: 0,
        files_inspected: Vec::new(),
        commands_run: Vec::new(),
        notes: recovery_notes,
    };
    record_delegation_workspace_observations(inner, &delegation, &mut result);
    let tracks_transcript_completeness = matches!(
        delegation.mode,
        DelegationMode::Explorer | DelegationMode::Worker | DelegationMode::Reviewer
    );
    let submission_in_flight = delegation.mode == DelegationMode::Reviewer
        && inner
            .in_flight_delegation_review_submissions
            .get(&(
                delegation.id.clone(),
                delegation.review_result_submission_attempt,
            ))
            .is_some_and(|(count, _)| *count > 0);
    let confirmed_no_output = confirmed_no_output
        && tracks_transcript_completeness
        && !findings_incomplete
        && !submission_in_flight
        && failed_output_message_id.is_none()
        && result.findings.is_empty()
        && result.worker_output_unavailable != Some(true);
    if !confirmed_no_output && tracks_transcript_completeness {
        result.findings_incomplete = Some(true);
    }
    let record = inner.delegations.get_mut(delegation_index)?;
    record.status = DelegationStatus::Failed;
    record.queued_followup_prompt_id = None;
    record.completed_at = Some(completed_at.clone());
    clear_delegation_attempt_presentation(record);
    record.attempt.failed_output_message_id = if tracks_transcript_completeness {
        failed_output_message_id
    } else {
        None
    };
    record.attempt.failed_without_output = confirmed_no_output;
    record.attempt.original_output_unavailable =
        tracks_transcript_completeness && original_output_unavailable;
    record.result = Some(result.clone());
    record.submitted_review_result = None;
    record.post_submission_transport_error = None;
    record.review_result_schema_version = None;
    inner.sync_running_read_only_delegation_index(delegation_index);
    inner.mark_delegation_mutated(delegation_index);
    settle_terminal_delegation_child_locked(
        inner,
        &delegation.child_session_id,
        SessionStatus::Error,
        &public_summary,
    );
    let parent_card_delta = update_parent_delegation_card_locked(
        inner,
        &delegation,
        ParallelAgentStatus::Error,
        public_summary,
    );
    Some(DelegationLifecycleDelta::Failed {
        delegation_id: delegation.id,
        result,
        failed_at: completed_at,
        parent_card_delta,
    })
}

pub(crate) fn mark_delegation_canceled_locked(
    inner: &mut StateInner,
    delegation_index: usize,
    reason: Option<String>,
) -> Option<DelegationLifecycleDelta> {
    mark_delegation_canceled_with_options_locked(inner, delegation_index, reason, false)
}

pub(crate) fn mark_delegation_canceled_with_options_locked(
    inner: &mut StateInner,
    delegation_index: usize,
    reason: Option<String>,
    canceled_before_start: bool,
) -> Option<DelegationLifecycleDelta> {
    mark_delegation_canceled_with_options_and_submission_locked(
        inner,
        delegation_index,
        reason,
        canceled_before_start,
        false,
    )
}

pub(crate) fn mark_delegation_canceled_with_options_and_submission_locked(
    inner: &mut StateInner,
    delegation_index: usize,
    reason: Option<String>,
    canceled_before_start: bool,
    durable_submission_present: bool,
) -> Option<DelegationLifecycleDelta> {
    let delegation = inner.delegations.get(delegation_index)?.clone();
    if delegation_is_terminal(delegation.status) {
        return None;
    }
    let canceled_at = stamp_now();
    let raw_summary = reason.as_deref().unwrap_or("Delegation canceled.");
    let public_summary = compact_delegation_public_summary(raw_summary);
    let tracks_transcript_completeness = matches!(
        delegation.mode,
        DelegationMode::Explorer | DelegationMode::Worker | DelegationMode::Reviewer
    );
    let child = inner
        .find_session_index(&delegation.child_session_id)
        .and_then(|child_index| inner.sessions.get(child_index));
    let submission_in_flight = delegation.mode == DelegationMode::Reviewer
        && inner
            .in_flight_delegation_review_submissions
            .get(&(
                delegation.id.clone(),
                delegation.review_result_submission_attempt,
            ))
            .is_some_and(|(count, _)| *count > 0);
    let has_provisional_submission = delegation.mode == DelegationMode::Reviewer
        && (delegation.submitted_review_result.is_some()
            || durable_submission_present
            || submission_in_flight);
    let (findings_incomplete, confirmed_no_output, provisional_only_no_prose) =
        if !tracks_transcript_completeness {
            (None, false, false)
        } else if canceled_before_start {
            if has_provisional_submission {
                (Some(true), false, true)
            } else {
                (Some(false), true, false)
            }
        } else if let Some(child) = child {
            let has_prose_output =
                latest_non_stop_current_turn_assistant_message_id(&child.session).is_some();
            let window_complete = child_current_turn_window_complete(child);
            let confirmed_no_output =
                !has_prose_output && !has_provisional_submission && window_complete;
            let provisional_only_no_prose =
                has_provisional_submission && !has_prose_output && window_complete;
            (
                Some(!confirmed_no_output),
                confirmed_no_output,
                provisional_only_no_prose,
            )
        } else {
            // Child session is absent, so output presence is unknown; fail closed.
            (Some(true), false, false)
        };
    let child_absent = child.is_none();
    let mut result = DelegationResult {
        base_revision: None,
        worktree_path: None,
        worker_output_unavailable: None,
        original_output_unavailable: None,
        reviewer_mcp_observations: Vec::new(),
        delegation_id: delegation.id.clone(),
        child_session_id: delegation.child_session_id.clone(),
        status: DelegationStatus::Canceled,
        summary: raw_summary.to_owned(),
        findings: Vec::new(),
        findings_incomplete,
        changed_files: Vec::new(),
        observed_workspace_changes: Vec::new(),
        observed_workspace_changes_omitted: 0,
        files_inspected: Vec::new(),
        commands_run: Vec::new(),
        notes: Vec::new(),
    };
    record_delegation_workspace_observations(inner, &delegation, &mut result);
    let confirmed_no_output = tracks_transcript_completeness
        && ((canceled_before_start && !has_provisional_submission)
            || (confirmed_no_output && result.worker_output_unavailable != Some(true)));
    if !confirmed_no_output && tracks_transcript_completeness {
        result.findings_incomplete = Some(true);
    }
    let record = inner.delegations.get_mut(delegation_index)?;
    record.status = DelegationStatus::Canceled;
    record.queued_followup_prompt_id = None;
    record.completed_at = Some(canceled_at.clone());
    clear_delegation_attempt_presentation(record);
    record.attempt.failed_output_message_id = None;
    record.attempt.failed_without_output = confirmed_no_output;
    record.attempt.original_output_unavailable = tracks_transcript_completeness
        && (canceled_before_start
            || ((child_absent || provisional_only_no_prose) && !confirmed_no_output));
    record.result = Some(result);
    // Explicit user cancellation wins the lifecycle status, but an accepted
    // structured submission remains persisted for diagnostics and future
    // recovery; cancellation does not promote it into the terminal result.
    record.review_result_schema_version = None;
    inner.sync_running_read_only_delegation_index(delegation_index);
    inner.mark_delegation_mutated(delegation_index);
    settle_terminal_delegation_child_locked(
        inner,
        &delegation.child_session_id,
        SessionStatus::Idle,
        &public_summary,
    );
    let parent_card_delta = update_parent_delegation_card_locked(
        inner,
        &delegation,
        ParallelAgentStatus::Error,
        public_summary,
    );
    Some(DelegationLifecycleDelta::Canceled {
        delegation_id: delegation.id,
        canceled_at,
        reason,
        parent_card_delta,
    })
}

pub(crate) fn settle_terminal_delegation_child_locked(
    inner: &mut StateInner,
    child_session_id: &str,
    status: SessionStatus,
    preview: &str,
) {
    clear_delegation_child_queue_locked(inner, child_session_id);
    let Some(child_index) = inner.find_session_index(child_session_id) else {
        return;
    };
    let child = inner
        .session_mut_by_index(child_index)
        .expect("child session index should be valid");
    child.session.status = status;
    child.session.preview = preview.to_owned();
}

fn clear_delegation_child_queue_locked(inner: &mut StateInner, child_session_id: &str) {
    let Some(child_index) = inner.find_session_index(child_session_id) else {
        return;
    };
    let child = inner
        .session_mut_by_index(child_index)
        .expect("child session index should be valid");
    child.queued_prompts.clear();
    sync_pending_prompts(child);
}

fn remove_delegation_child_session_locked(
    inner: &mut StateInner,
    child_session_id: &str,
) -> RemovedDelegationChildSession {
    if inner.defer_source_observation_removal(child_session_id) {
        return RemovedDelegationChildSession::default();
    }
    let Some(child_index) = inner.find_session_index(child_session_id) else {
        return RemovedDelegationChildSession::default();
    };
    let child = inner
        .sessions
        .get(child_index)
        .expect("child session index should be valid");
    let runtime = match &child.runtime {
        SessionRuntime::Claude(handle) => Some(KillableRuntime::Claude(handle.clone())),
        SessionRuntime::Codex(handle) => Some(KillableRuntime::Codex(handle.clone())),
        SessionRuntime::Acp(handle) => Some(KillableRuntime::Acp(handle.clone())),
        SessionRuntime::None => None,
    };
    let codex_thread_id_to_ignore = child
        .session
        .agent
        .supports_codex_prompt_settings()
        .then(|| child.external_session_id.clone())
        .flatten();
    inner.remove_session_at(child_index);
    RemovedDelegationChildSession {
        runtime,
        codex_thread_id_to_ignore,
    }
}

pub(crate) fn detach_delegation_child_runtime_locked(
    inner: &mut StateInner,
    child_session_id: &str,
    halted_marker_text: Option<&str>,
) -> DetachedDelegationChildRuntime {
    let halted_marker = halted_marker_text.map(|text| (inner.next_message_id(), text.to_owned()));
    let Some(child_index) = inner.find_session_index(child_session_id) else {
        return DetachedDelegationChildRuntime::default();
    };
    let child = inner
        .session_mut_by_index(child_index)
        .expect("child session index should be valid");
    let runtime = match &child.runtime {
        SessionRuntime::Claude(handle) => Some(KillableRuntime::Claude(handle.clone())),
        SessionRuntime::Codex(handle) => Some(KillableRuntime::Codex(handle.clone())),
        SessionRuntime::Acp(handle) => Some(KillableRuntime::Acp(handle.clone())),
        SessionRuntime::None => None,
    };
    // The detached runtime's turn, captured before it is retired.
    let ending_turn = child.active_turn_generation;
    child.clear_runtime();
    child.clear_runtime_reset();
    child.clear_runtime_stop();
    child.active_turn_mailbox_notification = None;
    child.active_turn_start_message_count = None;
    child.active_turn_file_changes.clear();
    child.active_turn_file_change_grace_deadline = None;
    let removed_head = handing_off_head(child);
    child.queued_prompts.clear();
    // The queue is gone, so a head promoted for its hand-off and any deferred
    // hand-off are retired unsent, and whatever the detached runtime never
    // acknowledged is ambiguous, all in this same write (prompt_delivery.rs).
    discard_deferred_stop_callbacks(child);
    settle_removed_handing_off_head(child, removed_head, QUEUE_REMOVAL_UNSENT_REASON);
    settle_retired_runtime_attempt(child, ending_turn);
    sync_pending_prompts(child);
    clear_all_pending_requests(child);
    let changed_message_indices = cancel_pending_interaction_messages(&mut child.session.messages);
    let created_marker = halted_marker.map(|(message_id, text)| {
        let message = Message::Text {
            attachments: Vec::new(),
            id: message_id,
            timestamp: stamp_now(),
            author: Author::Assistant,
            text,
            expanded_text: None,
            source: None,
        };
        if let Some(preview) = message.preview_text() {
            child.session.preview = preview;
        }
        let message_index = push_message_on_record(child, message.clone());
        (message_index, message)
    });
    let session_id = child.session.id.clone();
    let message_count = session_message_count(child);
    let preview = child.session.preview.clone();
    let status = child.session.status;
    let session_mutation_stamp = child.mutation_stamp;
    let mut transcript_deltas = changed_message_indices
        .into_iter()
        .filter_map(|message_index| {
            let message = child.session.messages.get(message_index)?.clone();
            let session_seq = child.next_body_delta_seq(message.id());
            Some(DelegationChildTranscriptDelta::MessageUpdated {
                session_id: session_id.clone(),
                message_id: message.id().to_owned(),
                message_index: global_message_index(child, message_index),
                message_count,
                message,
                preview: preview.clone(),
                status,
                session_mutation_stamp,
                session_seq,
            })
        })
        .collect::<Vec<_>>();
    if let Some((message_index, message)) = created_marker {
        let session_seq = child.next_body_delta_seq(message.id());
        transcript_deltas.push(DelegationChildTranscriptDelta::MessageCreated {
            session_id,
            message_id: message.id().to_owned(),
            message_index: global_message_index(child, message_index),
            message_count,
            message,
            preview,
            status,
            session_mutation_stamp,
            session_seq,
        });
    }
    DetachedDelegationChildRuntime {
        codex_release: None,
        codex_compensation_session: None,
        runtime,
        transcript_deltas,
    }
}

pub(crate) fn strip_parent_card_delta(delta: DelegationLifecycleDelta) -> DelegationLifecycleDelta {
    match delta {
        DelegationLifecycleDelta::Updated {
            delegation_id,
            status,
            updated_at,
            hold,
            parent_card_delta: _,
        } => DelegationLifecycleDelta::Updated {
            delegation_id,
            status,
            updated_at,
            hold,
            parent_card_delta: None,
        },
        DelegationLifecycleDelta::Completed {
            delegation_id,
            result,
            completed_at,
            parent_card_delta: _,
        } => DelegationLifecycleDelta::Completed {
            delegation_id,
            result,
            completed_at,
            parent_card_delta: None,
        },
        DelegationLifecycleDelta::Failed {
            delegation_id,
            result,
            failed_at,
            parent_card_delta: _,
        } => DelegationLifecycleDelta::Failed {
            delegation_id,
            result,
            failed_at,
            parent_card_delta: None,
        },
        DelegationLifecycleDelta::Canceled {
            delegation_id,
            canceled_at,
            reason,
            parent_card_delta: _,
        } => DelegationLifecycleDelta::Canceled {
            delegation_id,
            canceled_at,
            reason,
            parent_card_delta: None,
        },
    }
}

pub(crate) fn delegation_is_terminal(status: DelegationStatus) -> bool {
    matches!(
        status,
        DelegationStatus::Completed | DelegationStatus::Failed | DelegationStatus::Canceled
    )
}
