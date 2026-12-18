// Refreshing a delegation from its child session: the status it takes from
// the child's turn, the parent's delegation card and its running detail.
// Owns: `refresh_delegation_from_child_locked`, the card helpers and the
// refresh's side effects. Does not own reading the child's result
// (child_outcome.rs) or publishing the deltas (publish.rs). New file, split
// from delegations.rs.

use crate::acceptance::{
    acceptance_card_detail, acceptance_evaluator_terminal_outcome,
    acceptance_evaluator_unavailable_result, delegation_result_card_detail,
    refresh_recorded_acceptance_result_locked,
};
use crate::codex::trace_shared_codex_event;
use crate::delegations::attempt_state::{
    DelegationAttemptChange, clear_delegation_attempt_presentation,
    delegation_attempt_delta_locked, delegation_current_hold, sync_delegation_attempt_state_locked,
};
use crate::delegations::child_outcome::{DelegationChildOutcome, delegation_child_outcome};
use crate::delegations::followup_admission::delegation_followup_awaits_first_turn;
use crate::delegations::lifecycle::{
    delegation_is_terminal, delegation_lifecycle_trace_reason,
    detach_terminal_delegation_child_runtime_locked, killable_runtime_shared_codex_session_id,
    mark_delegation_failed_locked, mark_delegation_failed_with_details_locked,
    settle_terminal_delegation_child_locked,
};
use crate::delegations::result_view::{
    compact_delegation_public_summary, delegation_write_policy_label,
    record_delegation_workspace_observations,
};
use crate::delegations::review_results::{
    post_submission_transport_error, terminalize_submitted_review_result_locked,
};
use crate::delegations::waits::refresh_delegation_waits_for_delegation_locked;
use crate::delegations::{
    DelegationLifecycleDelta, DelegationWaitRefresh, DetachedDelegationChildRuntime,
    ParentDelegationCardDelta,
};
use crate::messages::{global_message_index, push_message_on_record, session_message_count};
use crate::session::{shutdown_removed_runtime, shutdown_terminal_delegation_child_runtime};
use crate::state::{AppState, SessionRecord, StateInner};
use crate::turns::stamp_now;
use crate::wire::{
    AcceptanceEvaluationSubmission, Author, DelegationFinding, DelegationMode, DelegationRecord,
    DelegationResult, DelegationStatus, Message, ParallelAgentProgress, ParallelAgentSource,
    ParallelAgentStatus, SessionStatus, parallel_agents_preview_text, public_delegation_status,
};
use anyhow::{Result, anyhow};
use std::collections::BTreeSet;

impl AppState {
    pub(crate) fn refresh_delegation_for_child_session(
        &self,
        child_session_id: &str,
    ) -> Result<()> {
        self.recover_durable_delegation_review_submission(child_session_id)
            .map_err(|err| anyhow!(err.message))?;
        let (revision, lifecycle_delta, detached_child, wait_refresh) = {
            let mut inner = self.inner.lock().expect("state mutex poisoned");
            let Some(index) = inner.indexed_delegation_for_child(child_session_id) else {
                return Ok(());
            };
            let Some(lifecycle_delta) = refresh_delegation_from_child_locked(&mut inner, index)
            else {
                return Ok(());
            };
            let detached_child = detach_terminal_delegation_child_runtime_locked(&mut inner, index);
            let delegation_id = inner.delegations[index].id.clone();
            let mut affected_sessions = BTreeSet::from([
                child_session_id.to_owned(),
                inner.delegations[index].parent_session_id.clone(),
            ]);
            let wait_refresh =
                refresh_delegation_waits_for_delegation_locked(&mut inner, &delegation_id);
            affected_sessions.extend(
                wait_refresh
                    .consumed_waits
                    .iter()
                    .map(|consumed| consumed.wait.parent_session_id.clone()),
            );
            let revision = self.commit_delegation_refresh_locked(&mut inner, &affected_sessions)?;
            self.enqueue_delegation_refresh_locked(
                &inner,
                revision,
                Some(&lifecycle_delta),
                &detached_child,
                &wait_refresh,
            );
            (revision, lifecycle_delta, detached_child, wait_refresh)
        };
        self.publish_delegation_refresh_side_effects(
            revision,
            Some(lifecycle_delta),
            detached_child,
            wait_refresh,
        );
        Ok(())
    }

    pub(crate) fn enqueue_delegation_refresh_locked(
        &self,
        inner: &StateInner,
        revision: u64,
        lifecycle_delta: Option<&DelegationLifecycleDelta>,
        detached_child: &DetachedDelegationChildRuntime,
        wait_refresh: &DelegationWaitRefresh,
    ) {
        for delta in &detached_child.transcript_deltas {
            self.publish_delegation_child_transcript_delta(inner, revision, delta.clone());
        }
        if let Some(delta) = lifecycle_delta {
            self.publish_delegation_lifecycle_delta(inner, revision, delta.clone());
        }
        if wait_refresh.did_mutate() {
            self.publish_delegation_wait_consumed_deltas(
                inner,
                revision,
                &wait_refresh.consumed_waits,
            );
        }
    }

    // Runtime cleanup and provider delivery deliberately happen after the
    // locked caller has enqueued every event for its committed revision.
    pub(crate) fn publish_delegation_refresh_side_effects(
        &self,
        revision: u64,
        lifecycle_delta: Option<DelegationLifecycleDelta>,
        mut detached_child: DetachedDelegationChildRuntime,
        wait_refresh: DelegationWaitRefresh,
    ) {
        if let Some(release) = detached_child.codex_release.take() {
            release.start(self);
        }
        if let Some(session_id) = detached_child.codex_compensation_session.take() {
            if let Err(error) = self.rearchive_undispatched_codex_child(&session_id) {
                eprintln!(
                    "delegation archive compensation retained for retry: {}",
                    error.message
                );
            }
        }
        let lifecycle_reason = delegation_lifecycle_trace_reason(lifecycle_delta.as_ref());
        let canceled_child_cleanup = matches!(
            &lifecycle_delta,
            Some(DelegationLifecycleDelta::Canceled { .. })
        );
        let transcript_delta_count = detached_child.transcript_deltas.len().to_string();
        let wait_refresh_reason = if wait_refresh.did_mutate() {
            "wait_refresh"
        } else {
            "no_wait_refresh"
        };
        trace_shared_codex_event(
            "delegation_side_effects_start",
            "delegation/side_effects",
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            Some(lifecycle_reason),
        );
        if let Some(runtime) = detached_child.runtime {
            let cleanup_session_id =
                killable_runtime_shared_codex_session_id(&runtime).map(str::to_owned);
            let cleanup_reason = if canceled_child_cleanup {
                "canceled_interrupt"
            } else {
                "terminal_detach"
            };
            trace_shared_codex_event(
                "delegation_runtime_cleanup_start",
                "delegation/runtime_cleanup",
                cleanup_session_id.as_deref(),
                None,
                None,
                None,
                None,
                None,
                None,
                Some(cleanup_reason),
            );
            let shutdown_result = if canceled_child_cleanup {
                shutdown_removed_runtime(runtime, "canceled read-only delegation child")
            } else {
                shutdown_terminal_delegation_child_runtime(
                    runtime,
                    "terminal read-only delegation child",
                )
            };
            if let Err(err) = shutdown_result {
                trace_shared_codex_event(
                    "delegation_runtime_cleanup_error",
                    "delegation/runtime_cleanup",
                    cleanup_session_id.as_deref(),
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    Some(cleanup_reason),
                );
                eprintln!("delegation cleanup warning> {err:#}");
            } else {
                trace_shared_codex_event(
                    "delegation_runtime_cleanup_done",
                    "delegation/runtime_cleanup",
                    cleanup_session_id.as_deref(),
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    Some(cleanup_reason),
                );
            }
        }
        self.dispatch_delegation_wait_resumes(revision, wait_refresh.dispatch_parents);
        trace_shared_codex_event(
            "delegation_side_effects_done",
            "delegation/side_effects",
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            Some(wait_refresh_reason),
        );
        trace_shared_codex_event(
            "delegation_transcript_deltas",
            "delegation/side_effects",
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            Some(transcript_delta_count.as_str()),
        );
    }
}

// New cards use the same raw-detail, decorate-once boundary as updates.
pub(crate) fn add_parent_delegation_card_locked(
    inner: &mut StateInner,
    delegation: &DelegationRecord,
) -> Option<ParentDelegationCardDelta> {
    let Some(parent_index) = inner.find_session_index(&delegation.parent_session_id) else {
        return None;
    };
    let message_id = inner.next_message_id();
    let agent = ParallelAgentProgress {
        detail: Some(acceptance_card_detail(
            inner,
            delegation,
            &delegation_default_running_detail(delegation),
            false,
        )),
        id: delegation.id.clone(),
        source: ParallelAgentSource::Delegation,
        status: ParallelAgentStatus::Running,
        title: delegation.title.clone(),
    };
    let record = inner
        .session_mut_by_index(parent_index)
        .expect("parent session index should be valid");
    let message = Message::ParallelAgents {
        id: message_id.clone(),
        timestamp: stamp_now(),
        author: Author::Assistant,
        agents: vec![agent],
    };
    if let Some(preview) = message.preview_text() {
        record.session.preview = preview;
    }
    let message_index = push_message_on_record(record, message.clone());
    let session_seq = record.next_body_delta_seq(&message_id);
    Some(ParentDelegationCardDelta::Created {
        session_id: record.session.id.clone(),
        message_id,
        message_index: global_message_index(record, message_index),
        message_count: session_message_count(record),
        message,
        preview: record.session.preview.clone(),
        status: record.session.status,
        session_mutation_stamp: record.mutation_stamp,
        session_seq,
    })
}

/// Updates the parent parallel-agent card for a delegation lifecycle change.
///
/// The parent-card lookup key is `(parent_session, agent_id, source)`.
/// Tool-sourced rows can share the same visible id shape, but delegation
/// lifecycle updates only own rows whose source is `ParallelAgentSource::Delegation`.
/// See docs/features/agent-delegation-sessions.md and docs/architecture.md.
// `detail` is the raw run description; acceptance decoration is applied here exactly once.
pub(crate) fn update_parent_delegation_card_locked(
    inner: &mut StateInner,
    delegation: &DelegationRecord,
    status: ParallelAgentStatus,
    detail: String,
) -> Option<ParentDelegationCardDelta> {
    let detail = acceptance_card_detail(
        inner,
        delegation,
        &detail,
        matches!(
            status,
            ParallelAgentStatus::Completed | ParallelAgentStatus::Error
        ),
    );
    let Some(parent_index) = inner.find_session_index(&delegation.parent_session_id) else {
        return None;
    };
    let record = inner
        .session_mut_by_index(parent_index)
        .expect("parent session index should be valid");
    for message_index in (0..record.session.messages.len()).rev() {
        if !matches!(&record.session.messages[message_index], Message::ParallelAgents { agents, .. }
            if agents.iter().any(|agent| agent.id == delegation.id && agent.source == ParallelAgentSource::Delegation))
        {
            continue;
        }
        let Message::ParallelAgents { id, agents, .. } =
            &mut record.session.messages[message_index]
        else {
            continue;
        };
        let Some(agent) = agents.iter_mut().find(|agent| {
            agent.id == delegation.id && agent.source == ParallelAgentSource::Delegation
        }) else {
            continue;
        };
        agent.status = status;
        agent.detail = Some(detail);
        let agents = agents.clone();
        let preview = parallel_agents_preview_text(&agents);
        record.session.preview = preview.clone();
        let message_id = id.clone();
        let session_seq = record.next_body_delta_seq(&message_id);
        return Some(ParentDelegationCardDelta::Updated {
            session_id: record.session.id.clone(),
            message_id,
            message_index: global_message_index(record, message_index),
            message_count: session_message_count(record),
            agents,
            preview,
            session_mutation_stamp: record.mutation_stamp,
            session_seq,
        });
    }
    None
}

// Structured submission is authoritative; an open tracker write remains
// uncertain and must never be presented as a recorded evaluation.
pub(crate) fn delegation_submission_recorded(delegation: &DelegationRecord) -> bool {
    match delegation.mode {
        DelegationMode::Reviewer => delegation.submitted_review_result.is_some(),
        DelegationMode::Evaluator => {
            delegation
                .acceptance_evaluation
                .as_ref()
                .is_some_and(|target| {
                    matches!(
                        target.submission,
                        AcceptanceEvaluationSubmission::Recorded { .. }
                    )
                })
        }
        DelegationMode::Explorer | DelegationMode::Worker => false,
    }
}

pub(crate) fn refresh_delegation_from_child_locked(
    inner: &mut StateInner,
    delegation_index: usize,
) -> Option<DelegationLifecycleDelta> {
    let delegation = inner.delegations.get(delegation_index)?;
    if delegation_is_terminal(delegation.status) {
        return refresh_recorded_acceptance_result_locked(inner, delegation_index);
    }

    // A held attempt, one still admitting its prompt, or a follow-up whose turn
    // has not started has no provider outcome yet: report the attempt state and
    // read nothing else. An admitting child can read idle with no result (a
    // queued head admits before its promotion), which is not a finished turn.
    let followup_awaits_first_turn = delegation_followup_awaits_first_turn(inner, delegation);
    let attempt_change =
        sync_delegation_attempt_state_locked(inner, delegation_index, followup_awaits_first_turn);
    let attempt = &inner.delegations[delegation_index].attempt;
    if followup_awaits_first_turn || attempt.pending_start || attempt.hold.is_some() {
        return match attempt_change {
            DelegationAttemptChange::Changed => {
                delegation_attempt_delta_locked(inner, delegation_index)
            }
            DelegationAttemptChange::Unchanged | DelegationAttemptChange::DetailOnly => None,
        };
    }
    let delegation = inner.delegations[delegation_index].clone();

    let child_outcome = delegation_child_outcome(inner, &delegation.child_session_id);
    let child_outcome = acceptance_evaluator_terminal_outcome(inner, &delegation, child_outcome);
    if !matches!(&child_outcome, DelegationChildOutcome::Running) {
        if let Some(result) = delegation
            .submitted_review_result
            .as_deref()
            .filter(|result| {
                matches!(
                    result.status,
                    DelegationStatus::Completed | DelegationStatus::Failed
                )
            })
            .cloned()
        {
            // A validated submission is terminal truth; later child lifecycle
            // failure is transport metadata and must not overwrite its payload.
            let transport_error = post_submission_transport_error(&child_outcome);
            return terminalize_submitted_review_result_locked(
                inner,
                delegation_index,
                &delegation,
                result,
                transport_error,
            );
        }
        if delegation.mode == DelegationMode::Reviewer
            && let Some((count, deferred_refresh)) =
                inner.in_flight_delegation_review_submissions.get_mut(&(
                    delegation.id.clone(),
                    delegation.review_result_submission_attempt,
                ))
            && *count > 0
        {
            // A validated structured review submission is in flight between
            // validation and `record_delegation_review_submission`; defer
            // unstructured terminal settlement so waits cannot be consumed with
            // zero findings before the submission commits or drops, and mark a
            // coalesced refresh so `record_delegation_review_submission`
            // replays terminal promotion immediately on commit.
            *deferred_refresh = true;
            return match attempt_change {
                DelegationAttemptChange::Changed => {
                    delegation_attempt_delta_locked(inner, delegation_index)
                }
                DelegationAttemptChange::Unchanged | DelegationAttemptChange::DetailOnly => None,
            };
        }
    }
    match child_outcome {
        DelegationChildOutcome::Running => {
            if delegation.status == DelegationStatus::Running
                && attempt_change == DelegationAttemptChange::Changed
            {
                // Admitting, or released from a hold: announce the public
                // status even when the parent card already matches.
                return delegation_attempt_delta_locked(inner, delegation_index);
            }
            let running_detail = delegation_running_detail_locked(inner, &delegation);
            if delegation.status == DelegationStatus::Running {
                if parent_delegation_card_matches_locked(
                    inner,
                    &delegation,
                    ParallelAgentStatus::Running,
                    &running_detail,
                ) {
                    None
                } else {
                    let updated_at = stamp_now();
                    let status = public_delegation_status(&inner.delegations[delegation_index]);
                    let parent_card_delta = update_parent_delegation_card_locked(
                        inner,
                        &delegation,
                        ParallelAgentStatus::Running,
                        running_detail,
                    );
                    parent_card_delta.map(|parent_card_delta| DelegationLifecycleDelta::Updated {
                        delegation_id: delegation.id,
                        status,
                        updated_at,
                        hold: None,
                        parent_card_delta: Some(parent_card_delta),
                    })
                }
            } else {
                let updated_at = stamp_now();
                let record = inner.delegations.get_mut(delegation_index)?;
                record.status = DelegationStatus::Running;
                record.started_at.get_or_insert_with(|| updated_at.clone());
                inner.sync_running_read_only_delegation_index(delegation_index);
                inner.mark_delegation_mutated(delegation_index);
                let parent_card_delta = update_parent_delegation_card_locked(
                    inner,
                    &delegation,
                    ParallelAgentStatus::Running,
                    running_detail,
                );
                Some(DelegationLifecycleDelta::Updated {
                    delegation_id: delegation.id,
                    status: DelegationStatus::Running,
                    updated_at,
                    hold: None,
                    parent_card_delta,
                })
            }
        }
        DelegationChildOutcome::Completed {
            summary,
            findings,
            findings_incomplete,
            changed_files,
            files_inspected,
            commands_run,
            notes,
            source_message_id,
        } => {
            let completed_at = stamp_now();
            let unavailable = if delegation.mode == DelegationMode::Reviewer {
                Some((
                    "Reviewer completed without the required structured result. Inspect the full child output; TermAl did not classify this review as clean.",
                    "Structured review result was not submitted; findings are unavailable, not empty.",
                ))
            } else {
                acceptance_evaluator_unavailable_result(&delegation)
            };
            if let Some((unavailable_summary, unavailable_finding)) = unavailable {
                let mut unavailable_notes = vec![
                    "Human-readable child output remains available through paged full-output reads."
                        .to_owned(),
                ];
                if let Some(reason) = delegation.review_result_recovery_error.as_deref() {
                    unavailable_notes.push(format!(
                        "Durable structured review result was quarantined during recovery: {reason}"
                    ));
                }
                let mut result = DelegationResult {
                    base_revision: None,
                    worktree_path: None,
                    worker_output_unavailable: None,
                    original_output_unavailable: None,
                    reviewer_mcp_observations: Vec::new(),
                    delegation_id: delegation.id.clone(),
                    child_session_id: delegation.child_session_id.clone(),
                    status: DelegationStatus::Failed,
                    summary: unavailable_summary.to_owned(),
                    findings: vec![DelegationFinding {
                        severity: "Unavailable".to_owned(),
                        file: None,
                        line: None,
                        message: unavailable_finding.to_owned(),
                    }],
                    findings_incomplete: (delegation.mode == DelegationMode::Reviewer)
                        .then_some(true),
                    changed_files: Vec::new(),
                    observed_workspace_changes: Vec::new(),
                    observed_workspace_changes_omitted: 0,
                    files_inspected: Vec::new(),
                    commands_run: Vec::new(),
                    notes: unavailable_notes,
                };
                record_delegation_workspace_observations(inner, &delegation, &mut result);
                {
                    let record = inner.delegations.get_mut(delegation_index)?;
                    record.status = DelegationStatus::Failed;
                    record.queued_followup_prompt_id = None;
                    record.completed_at = Some(completed_at.clone());
                    clear_delegation_attempt_presentation(record);
                    record.attempt.failed_output_message_id =
                        if delegation.mode == DelegationMode::Reviewer {
                            source_message_id
                        } else {
                            None
                        };
                    record.attempt.failed_without_output = false;
                    record.attempt.original_output_unavailable = false;
                    record.result = Some(Box::new(result.clone()));
                    record.submitted_review_result = None;
                    record.review_result_schema_version = None;
                }
                inner.sync_running_read_only_delegation_index(delegation_index);
                inner.mark_delegation_mutated(delegation_index);
                settle_terminal_delegation_child_locked(
                    inner,
                    &delegation.child_session_id,
                    SessionStatus::Idle,
                    unavailable_summary,
                );
                let parent_card_delta = update_parent_delegation_card_locked(
                    inner,
                    &delegation,
                    ParallelAgentStatus::Error,
                    unavailable_summary.to_owned(),
                );
                return Some(DelegationLifecycleDelta::Failed {
                    delegation_id: delegation.id,
                    result,
                    failed_at: completed_at,
                    parent_card_delta,
                });
            }
            let mut result = DelegationResult {
                base_revision: None,
                worktree_path: None,
                worker_output_unavailable: None,
                original_output_unavailable: None,
                reviewer_mcp_observations: Vec::new(),
                delegation_id: delegation.id.clone(),
                child_session_id: delegation.child_session_id.clone(),
                status: DelegationStatus::Completed,
                summary,
                findings,
                findings_incomplete: Some(findings_incomplete),
                changed_files,
                observed_workspace_changes: Vec::new(),
                observed_workspace_changes_omitted: 0,
                files_inspected,
                commands_run,
                notes,
            };
            record_delegation_workspace_observations(inner, &delegation, &mut result);
            let public_summary = compact_delegation_public_summary(&result.summary);
            let parent_detail = delegation_result_card_detail(&delegation, &result);
            {
                let record = inner.delegations.get_mut(delegation_index)?;
                record.status = DelegationStatus::Completed;
                record.queued_followup_prompt_id = None;
                record.completed_at = Some(completed_at.clone());
                clear_delegation_attempt_presentation(record);
                record.attempt.failed_output_message_id = None;
                record.attempt.failed_without_output = false;
                record.attempt.original_output_unavailable = false;
                record.result = Some(Box::new(result.clone()));
                record.submitted_review_result = None;
                record.post_submission_transport_error = None;
                record.review_result_recovery_probe_attempt = None;
                record.review_result_recovery_error = None;
                record.review_result_schema_version = None;
            }
            inner
                .delegation_review_recovery_probe_generations
                .remove(&delegation.id);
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
                ParallelAgentStatus::Completed,
                parent_detail,
            );
            Some(DelegationLifecycleDelta::Completed {
                delegation_id: delegation.id,
                result,
                completed_at,
                parent_card_delta,
            })
        }
        DelegationChildOutcome::Failed {
            summary,
            findings,
            notes,
            findings_incomplete,
            source_message_id,
        } => {
            let confirmed_no_output =
                !findings_incomplete && source_message_id.is_none() && findings.is_empty();
            mark_delegation_failed_with_details_locked(
                inner,
                delegation_index,
                &summary,
                findings,
                notes,
                findings_incomplete,
                confirmed_no_output,
                false,
                source_message_id,
            )
        }
        DelegationChildOutcome::IdleWithoutResult {
            findings_incomplete,
            source_message_id,
        } => {
            let confirmed_no_output = !findings_incomplete && source_message_id.is_none();
            mark_delegation_failed_with_details_locked(
                inner,
                delegation_index,
                "child finished without a result packet",
                Vec::new(),
                Vec::new(),
                findings_incomplete,
                confirmed_no_output,
                false,
                source_message_id,
            )
        }
        DelegationChildOutcome::Missing => mark_delegation_failed_locked(
            inner,
            delegation_index,
            "delegation child session no longer exists",
        ),
    }
}

#[cfg(test)]
pub(crate) fn rearm_terminal_delegation_for_followup_locked(
    inner: &mut StateInner,
    delegation_index: usize,
) -> Option<DelegationLifecycleDelta> {
    rearm_terminal_delegation_for_followup_with_attempt_locked(inner, delegation_index, None)
}

/// Re-arms a terminal delegation back to Running for a follow-up turn.
///
/// `refresh_delegation_from_child_locked` deliberately skips terminal delegations, so a
/// resumed follow-up needs this explicit transition: clear the prior terminal result and
/// completion timestamp, flip the record + parent card back to running, and re-track it as
/// a running read-only delegation. Mirrors the Running branch of the refresh with the
/// completion fields inverted.
///
/// For `DelegationMode::Reviewer`, `next_review_submission_attempt` supplies the reserved
/// free attempt number computed off-lock against durable mailbox and custody state,
/// combined with `max(current + 1, 1)` so the attempt number always advances monotonically.
pub(crate) fn rearm_terminal_delegation_for_followup_with_attempt_locked(
    inner: &mut StateInner,
    delegation_index: usize,
    next_review_submission_attempt: Option<u32>,
) -> Option<DelegationLifecycleDelta> {
    let delegation = inner.delegations.get(delegation_index)?.clone();
    let updated_at = stamp_now();
    let running_detail = delegation_running_detail_locked(inner, &delegation);
    {
        let record = inner.delegations.get_mut(delegation_index)?;
        record.status = DelegationStatus::Running;
        record.completed_at = None;
        record.result = None;
        record.submitted_review_result = None;
        record.post_submission_transport_error = None;
        record.review_result_recovery_probe_attempt = None;
        record.review_result_recovery_error = None;
        record.review_result_schema_version = None;
        record.attempt.failed_output_message_id = None;
        record.attempt.failed_without_output = false;
        record.attempt.original_output_unavailable = false;
        record.attempt.reviewer_mcp_observations.clear();
        if record.mode == DelegationMode::Reviewer {
            let default_next = record
                .review_result_submission_attempt
                .saturating_add(1)
                .max(1);
            record.review_result_submission_attempt =
                next_review_submission_attempt.map_or(default_next, |next| next.max(default_next));
        }
        record.started_at = Some(updated_at.clone());
    }
    inner
        .delegation_review_recovery_probe_generations
        .remove(&delegation.id);
    inner.sync_running_read_only_delegation_index(delegation_index);
    inner.mark_delegation_mutated(delegation_index);
    // The re-armed attempt is reported as it stands: queued while its prompt
    // waits or admits, held if its child holds it, running once it runs.
    let followup_awaits_first_turn =
        delegation_followup_awaits_first_turn(inner, &inner.delegations[delegation_index]);
    sync_delegation_attempt_state_locked(inner, delegation_index, followup_awaits_first_turn);
    let status = public_delegation_status(&inner.delegations[delegation_index]);
    let hold = delegation_current_hold(&inner.delegations[delegation_index]).cloned();
    let parent_card_delta = update_parent_delegation_card_locked(
        inner,
        &delegation,
        ParallelAgentStatus::Running,
        running_detail,
    );
    Some(DelegationLifecycleDelta::Updated {
        delegation_id: delegation.id,
        status,
        updated_at,
        hold,
        parent_card_delta,
    })
}

pub(crate) fn delegation_running_detail_locked(
    inner: &StateInner,
    delegation: &DelegationRecord,
) -> String {
    inner
        .find_session_index(&delegation.child_session_id)
        .and_then(|index| inner.sessions.get(index))
        .and_then(delegation_child_pending_interaction_detail)
        .unwrap_or_else(|| delegation_default_running_detail(delegation))
}

fn delegation_default_running_detail(delegation: &DelegationRecord) -> String {
    format!(
        "{} delegation in `{}` using {}{}",
        delegation_write_policy_label(&delegation.write_policy),
        delegation.cwd,
        delegation.agent.name(),
        delegation
            .model
            .as_deref()
            .map(|model| format!(" / {model}"))
            .unwrap_or_default()
    )
}

fn delegation_child_pending_interaction_detail(record: &SessionRecord) -> Option<String> {
    for message in record.session.messages.iter().rev() {
        if let Some(request) = message.pending_interaction_request() {
            return Some(format!(
                "{}: {}",
                request.child_waiting_prefix,
                compact_interaction_request_detail(request.title, request.detail)
            ));
        }
    }
    None
}

fn compact_interaction_request_detail(title: &str, detail: &str) -> String {
    let title = title.trim();
    let detail = detail.trim();
    let combined = match (title.is_empty(), detail.is_empty()) {
        (true, true) => "interaction request".to_owned(),
        (false, true) => title.to_owned(),
        (true, false) => detail.to_owned(),
        (false, false) => format!("{title}: {detail}"),
    };
    compact_delegation_public_summary(&combined)
}

pub(super) fn delegation_child_cancel_reason_locked(
    inner: &StateInner,
    child_session_id: &str,
) -> Option<String> {
    inner
        .find_session_index(child_session_id)
        .and_then(|index| inner.sessions.get(index))
        .and_then(delegation_child_pending_interaction_detail)
        .map(|detail| format!("Delegation canceled. Last child state: {detail}"))
}

// `detail` is raw, matching the card writer's single acceptance-decoration boundary.
pub(crate) fn parent_delegation_card_matches_locked(
    inner: &StateInner,
    delegation: &DelegationRecord,
    status: ParallelAgentStatus,
    detail: &str,
) -> bool {
    let detail = acceptance_card_detail(
        inner,
        delegation,
        detail,
        matches!(
            status,
            ParallelAgentStatus::Completed | ParallelAgentStatus::Error
        ),
    );
    let Some(parent_index) = inner.find_session_index(&delegation.parent_session_id) else {
        return false;
    };
    let Some(parent) = inner.sessions.get(parent_index) else {
        return false;
    };
    parent.session.messages.iter().rev().any(|message| {
        let Message::ParallelAgents { agents, .. } = message else {
            return false;
        };
        agents.iter().any(|agent| {
            agent.id == delegation.id
                && agent.source == ParallelAgentSource::Delegation
                && agent.status == status
                && agent.detail.as_deref() == Some(detail.as_str())
        })
    })
}
