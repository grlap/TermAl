// A delegation's result and record as clients see them: output pages,
// compacted summaries, the result under its write policy, observed
// workspace changes and the state summaries. Does not own reading the
// result from the child (child_outcome.rs). New file, split from
// delegations.rs.

use crate::delegations::attempt_state::delegation_current_hold;
use crate::delegations::read::{
    OriginalOutputAvailability, delegation_is_legacy_canceled_with_unconfirmed_attribution,
    delegation_is_legacy_failed_reviewer_with_unconfirmed_attribution,
    delegation_is_legacy_unstarted_followup_cancel,
    delegation_original_output_availability_in_state_before_prompt,
    delegation_uses_transcript_completeness_provenance,
};
use crate::delegations::worker_handoff::record_worker_handoff;
use crate::delegations::{
    DEFAULT_DELEGATION_RESULT_OUTPUT_PAGE_BYTES, MAX_DELEGATION_PUBLIC_SUMMARY_CHARS,
    MAX_DELEGATION_RESULT_OUTPUT_PAGE_BYTES, MAX_DELEGATION_RESULT_SUMMARY_CHARS,
    MIN_DELEGATION_RESULT_OUTPUT_PAGE_BYTES,
};
use crate::state::StateInner;
use crate::wire::{
    ApiError, DelegationAcceptanceEvaluation, DelegationCommandResult, DelegationMode,
    DelegationRecord, DelegationResult, DelegationResultSummary, DelegationStateSummary,
    DelegationStatus, DelegationSummary, DelegationWritePolicy, Message, Session,
    public_delegation_status,
};
use anyhow::Result;
use std::collections::BTreeSet;

pub(crate) fn default_delegation_result_output_page_bytes() -> usize {
    DEFAULT_DELEGATION_RESULT_OUTPUT_PAGE_BYTES
}

pub(crate) struct DelegationResultOutputPage {
    pub(crate) output: String,
    pub(crate) next_offset_bytes: Option<usize>,
}

pub(crate) fn validate_delegation_result_output_page(limit_bytes: usize) -> Result<(), ApiError> {
    if limit_bytes < MIN_DELEGATION_RESULT_OUTPUT_PAGE_BYTES {
        return Err(ApiError::bad_request(format!(
            "delegation result output limitBytes must be at least {MIN_DELEGATION_RESULT_OUTPUT_PAGE_BYTES}"
        )));
    }
    if limit_bytes > MAX_DELEGATION_RESULT_OUTPUT_PAGE_BYTES {
        return Err(ApiError::bad_request(format!(
            "delegation result output limitBytes must be at most {MAX_DELEGATION_RESULT_OUTPUT_PAGE_BYTES}"
        )));
    }
    Ok(())
}

pub(crate) fn delegation_result_output_page(
    output: &str,
    offset_bytes: usize,
    limit_bytes: usize,
) -> Result<DelegationResultOutputPage, ApiError> {
    if offset_bytes > output.len() {
        return Err(ApiError::bad_request(format!(
            "delegation result output offsetBytes must be at most {}",
            output.len()
        )));
    }
    if !output.is_char_boundary(offset_bytes) {
        return Err(ApiError::bad_request(
            "delegation result output offsetBytes must be a UTF-8 boundary",
        ));
    }
    let mut end = offset_bytes.saturating_add(limit_bytes).min(output.len());
    while end > offset_bytes && !output.is_char_boundary(end) {
        end -= 1;
    }
    let next_offset_bytes = (end < output.len()).then_some(end);
    Ok(DelegationResultOutputPage {
        output: output[offset_bytes..end].to_owned(),
        next_offset_bytes,
    })
}

pub(crate) fn compact_delegation_public_summary(summary: &str) -> String {
    let compact = summary
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    let compact = if compact.is_empty() {
        "Delegation updated.".to_owned()
    } else {
        compact
    };
    truncate_chars(&compact, MAX_DELEGATION_PUBLIC_SUMMARY_CHARS)
}

pub(crate) fn compact_delegation_result_summary(summary: &str) -> String {
    truncate_chars(summary, MAX_DELEGATION_RESULT_SUMMARY_CHARS)
}

pub(crate) fn truncate_chars(value: &str, max_chars: usize) -> String {
    let mut end = 0;
    for (count, (index, ch)) in value.char_indices().enumerate() {
        if count == max_chars {
            return format!("{}...", &value[..end]);
        }
        end = index + ch.len_utf8();
    }
    value.to_owned()
}

pub(crate) fn truncate_to_byte_limit_with_marker(
    mut value: String,
    max_bytes: usize,
    marker: &str,
) -> String {
    if value.len() <= max_bytes {
        return value;
    }
    if marker.len() >= max_bytes {
        let mut end = max_bytes;
        while end > 0 && !marker.is_char_boundary(end) {
            end -= 1;
        }
        return marker[..end].to_owned();
    }

    let mut end = max_bytes - marker.len();
    while end > 0 && !value.is_char_boundary(end) {
        end -= 1;
    }
    value.truncate(end);
    value.push_str(marker);
    value
}

// FileChanges comes from the workspace watcher, not a record of who wrote.
// Writing delegations retain the legacy changedFiles contract for now.
pub(crate) fn child_workspace_observed_changes(session: &Session) -> Vec<String> {
    let mut files = BTreeSet::new();
    for message in &session.messages {
        if let Message::FileChanges { files: entries, .. } = message {
            for entry in entries {
                files.insert(entry.path.clone());
            }
        }
    }
    files.into_iter().collect()
}

pub(crate) fn delegation_result_for_record(
    record: &DelegationRecord,
) -> Option<std::borrow::Cow<'_, DelegationResult>> {
    let result = record.result.as_ref()?;
    let mut result = delegation_result_for_policy(result, &record.write_policy);
    if record.mode == DelegationMode::Worker
        && result.worker_output_unavailable == Some(true)
        && !result.findings.is_empty()
    {
        // Legacy Worker records persisted with an unavailable transcript must
        // not expose unattributed findings at compact delivery.
        result.to_mut().findings.clear();
    }
    let transcript_provenance = delegation_uses_transcript_completeness_provenance(record);
    let has_provisional_submission =
        record.mode == DelegationMode::Reviewer && record.submitted_review_result.is_some();
    let legacy_unstarted_followup_cancel = delegation_is_legacy_unstarted_followup_cancel(record);
    let prose_incomplete = transcript_provenance
        && (result.status == DelegationStatus::Completed
            || (result.status == DelegationStatus::Failed
                && (!record.attempt.failed_without_output || has_provisional_submission))
            || (result.status == DelegationStatus::Canceled
                && ((!record.attempt.failed_without_output && !legacy_unstarted_followup_cancel)
                    || has_provisional_submission)));
    if prose_incomplete && result.findings_incomplete != Some(true) {
        // Ordinary prose-derived Explorer/Worker results and unstructured
        // Reviewer failures or cancellations without recorded no-output
        // provenance cannot certify finding exhaustiveness at compact delivery.
        // Keep the stored record intact.
        result.to_mut().findings_incomplete = Some(true);
    } else if legacy_unstarted_followup_cancel
        && !has_provisional_submission
        && result.findings_incomplete.is_none()
    {
        result.to_mut().findings_incomplete = Some(false);
    }
    let desired_original_unavailable = (record.attempt.original_output_unavailable
        || (transcript_provenance
            && (legacy_unstarted_followup_cancel
                || delegation_is_legacy_canceled_with_unconfirmed_attribution(record)
                || delegation_is_legacy_failed_reviewer_with_unconfirmed_attribution(record)
                || (record.mode == DelegationMode::Worker
                    && result.worker_output_unavailable == Some(true))
                || result.original_output_unavailable == Some(true))))
    .then_some(true);
    if result.original_output_unavailable != desired_original_unavailable {
        result.to_mut().original_output_unavailable = desired_original_unavailable;
    }
    Some(result)
}

pub(crate) fn delegation_result_for_record_in_state<'a>(
    inner: &StateInner,
    record: &'a DelegationRecord,
) -> Option<std::borrow::Cow<'a, DelegationResult>> {
    delegation_result_for_record_in_state_before_prompt(inner, record, None)
}

pub(crate) fn delegation_result_for_record_in_state_before_prompt<'a>(
    inner: &StateInner,
    record: &'a DelegationRecord,
    admitted_prompt: Option<&str>,
) -> Option<std::borrow::Cow<'a, DelegationResult>> {
    let mut result = delegation_result_for_record(record)?;
    let availability = delegation_original_output_availability_in_state_before_prompt(
        inner,
        record,
        admitted_prompt,
    );
    let desired_original_unavailable = matches!(
        availability,
        OriginalOutputAvailability::Unavailable
            | OriginalOutputAvailability::LegacyUnconfirmedAttribution
    )
    .then_some(true);
    if result.original_output_unavailable != desired_original_unavailable {
        result.to_mut().original_output_unavailable = desired_original_unavailable;
    }
    if result.findings_incomplete == Some(true)
        && matches!(
            record.status,
            DelegationStatus::Canceled | DelegationStatus::Failed
        )
    {
        let note = match availability {
            OriginalOutputAvailability::StopMarkerMasked
                if record.status == DelegationStatus::Canceled =>
            {
                Some(format!(
                    "Pre-stop assistant output may exist before the host stop marker; paged termal_get_session_result output returns only the cancellation boundary, so inspect child session `{}` directly for any pre-stop findings.",
                    record.child_session_id
                ))
            }
            OriginalOutputAvailability::ColdUnchecked
                if record.status == DelegationStatus::Canceled =>
            {
                Some(format!(
                    "Child session `{}` has a cold transcript (not checked during compact read); for a canceled child, if paged termal_get_session_result output stops at the host cancellation marker instead of pre-stop output, inspect child session `{}` directly for any pre-stop findings (`summaryFallback: true` means only the summary fallback remains in the retained cold tail).",
                    record.child_session_id, record.child_session_id
                ))
            }
            OriginalOutputAvailability::LegacyUnconfirmedAttribution => {
                let record_kind = if record.status == DelegationStatus::Canceled {
                    "legacy canceled record"
                } else {
                    "legacy failed record"
                };
                Some(format!(
                    "Current-attempt attribution is unconfirmed for this {record_kind}, so termal_get_session_result returns only the summary fallback (`summaryFallback: true`); child session `{}` remains available on the host as transcript history with unconfirmed attempt attribution and can be inspected separately.",
                    record.child_session_id
                ))
            }
            OriginalOutputAvailability::Available
            | OriginalOutputAvailability::Unavailable
            | OriginalOutputAvailability::StopMarkerMasked
            | OriginalOutputAvailability::ColdUnchecked => None,
        };
        if let Some(note) = note
            && !result.notes.iter().any(|existing| existing == &note)
        {
            result.to_mut().notes.push(note);
        }
    }
    Some(result)
}

pub(crate) fn delegation_record_for_client_in_state(
    inner: &StateInner,
    record: &DelegationRecord,
) -> DelegationRecord {
    let mut client = record.clone();
    if let Some(std::borrow::Cow::Owned(result)) =
        delegation_result_for_record_in_state(inner, record)
    {
        client.result = Some(Box::new(result));
    }
    client
}

pub(super) fn quote_markdown_block(text: &str) -> String {
    text.replace("\r\n", "\n")
        .replace('\r', "\n")
        .split('\n')
        .map(|line| {
            if line.is_empty() {
                ">".to_owned()
            } else {
                format!("> {line}")
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Older read-only packets persisted watcher paths as changedFiles. Reclassify
/// those at the read boundary, accounting for omitted paths without rewriting history.
pub(crate) fn delegation_result_for_policy<'a>(
    result: &'a DelegationResult,
    policy: &DelegationWritePolicy,
) -> std::borrow::Cow<'a, DelegationResult> {
    if *policy != DelegationWritePolicy::ReadOnly
        || (result.changed_files.is_empty() && result.observed_workspace_changes.is_empty())
    {
        return std::borrow::Cow::Borrowed(result);
    }
    let mut normalized = result.clone();
    let mut observed: BTreeSet<_> = normalized.observed_workspace_changes.into_iter().collect();
    observed.extend(std::mem::take(&mut normalized.changed_files));
    normalized.observed_workspace_changes = observed.into_iter().collect();
    bound_delegation_workspace_observations(&mut normalized);
    std::borrow::Cow::Owned(normalized)
}

/// Snapshot observations when the result settles, including structured reviews
/// and unsuccessful children. Later API reads never pull in post-run writes.
pub(crate) fn record_delegation_workspace_observations(
    inner: &StateInner,
    delegation: &DelegationRecord,
    result: &mut DelegationResult,
) {
    result.reviewer_mcp_observations = delegation.attempt.reviewer_mcp_observations.clone();
    if delegation.mode == DelegationMode::Worker {
        record_worker_handoff(inner, delegation, result);
        return;
    }
    if delegation.write_policy != DelegationWritePolicy::ReadOnly {
        return;
    }
    let mut observed: BTreeSet<_> = std::mem::take(&mut result.observed_workspace_changes)
        .into_iter()
        .collect();
    observed.extend(std::mem::take(&mut result.changed_files));
    if let Some(index) = inner.find_session_index(&delegation.child_session_id) {
        let child = &inner.sessions[index];
        observed.extend(child_workspace_observed_changes(&child.session));
        // Removal can settle a child before its normal turn-end transcript flush.
        observed.extend(child.active_turn_file_changes.keys().cloned());
    }
    result.observed_workspace_changes = observed.into_iter().collect();
    bound_delegation_workspace_observations(result);
}

pub(crate) const MAX_DELEGATION_OBSERVED_PATHS: usize = 200;
pub(crate) const MAX_DELEGATION_OBSERVED_PATH_BYTES: usize = 16 * 1024;

pub(crate) fn is_zero_count(count: &usize) -> bool {
    *count == 0
}

pub(crate) fn bound_delegation_workspace_observations(result: &mut DelegationResult) {
    let mut bytes = 0;
    let mut retained = 0;
    // Count encoded bytes so even control characters in a filename stay bounded.
    for path in &result.observed_workspace_changes {
        let encoded_bytes = serde_json::to_string(path)
            .expect("path is JSON serializable")
            .len()
            + 1;
        if retained == MAX_DELEGATION_OBSERVED_PATHS
            || bytes + encoded_bytes > MAX_DELEGATION_OBSERVED_PATH_BYTES
        {
            break;
        }
        bytes += encoded_bytes;
        retained += 1;
    }
    result.observed_workspace_changes_omitted = result
        .observed_workspace_changes_omitted
        .saturating_add(result.observed_workspace_changes.len() - retained);
    result.observed_workspace_changes.truncate(retained);
}

pub(super) fn child_commands_run(session: &Session) -> Vec<DelegationCommandResult> {
    session
        .messages
        .iter()
        .filter_map(|message| {
            if let Message::Command {
                command, status, ..
            } = message
            {
                Some(DelegationCommandResult {
                    command: command.clone(),
                    status: status.label().to_owned(),
                })
            } else {
                None
            }
        })
        .collect()
}

pub(crate) fn non_empty_trimmed(value: &str) -> Option<String> {
    let trimmed = value.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

pub(super) fn delegation_result_summary(result: &DelegationResult) -> DelegationResultSummary {
    DelegationResultSummary {
        delegation_id: result.delegation_id.clone(),
        child_session_id: result.child_session_id.clone(),
        status: result.status,
        summary: compact_delegation_public_summary(&result.summary),
    }
}

pub(crate) fn delegation_summary_from_record(record: &DelegationRecord) -> DelegationSummary {
    DelegationSummary {
        id: record.id.clone(),
        parent_session_id: record.parent_session_id.clone(),
        child_session_id: record.child_session_id.clone(),
        mode: record.mode,
        status: public_delegation_status(record),
        title: record.title.clone(),
        agent: record.agent,
        model: record.model.clone(),
        write_policy: record.write_policy.clone(),
        base_revision: record.base_revision.clone(),
        created_at: record.created_at.clone(),
        started_at: record.started_at.clone(),
        completed_at: record.completed_at.clone(),
        review_result_required: record.mode == DelegationMode::Reviewer,
        post_submission_transport_error: record.post_submission_transport_error.clone(),
        review_result_recovery_error: record.review_result_recovery_error.clone(),
        result: record.result.as_deref().map(delegation_result_summary),
        acceptance_evaluation: record
            .acceptance_evaluation
            .as_deref()
            .map(DelegationAcceptanceEvaluation::client_view),
        hold: delegation_current_hold(record).cloned(),
    }
}

#[cfg(test)]
thread_local! {
    /// Runs each time `delegation_state_summary_from_record` projects a row.
    pub(crate) static TEST_BEFORE_DELEGATION_STATE_SUMMARY_PROJECT: std::cell::RefCell<
        Option<Box<dyn FnMut()>>,
    > = const { std::cell::RefCell::new(None) };
}

pub(crate) fn delegation_state_summary_from_record(
    record: &DelegationRecord,
) -> DelegationStateSummary {
    #[cfg(test)]
    TEST_BEFORE_DELEGATION_STATE_SUMMARY_PROJECT.with(|hook| {
        if let Some(hook) = hook.borrow_mut().as_mut() {
            hook();
        }
    });
    DelegationStateSummary {
        id: record.id.clone(),
        child_session_id: record.child_session_id.clone(),
        mode: record.mode,
        review_result_required: record.mode == DelegationMode::Reviewer,
        acceptance_evaluation_allowed: record.mode == DelegationMode::Evaluator
            && matches!(record.write_policy, DelegationWritePolicy::ReadOnly)
            && record.acceptance_evaluation.is_some(),
    }
}

pub(super) fn delegation_write_policy_label(write_policy: &DelegationWritePolicy) -> &'static str {
    match write_policy {
        DelegationWritePolicy::ReadOnly => "Read-only",
        DelegationWritePolicy::SharedWorktree { .. } => "Shared-worktree",
        DelegationWritePolicy::IsolatedWorktree { .. } => "Isolated-worktree",
    }
}
