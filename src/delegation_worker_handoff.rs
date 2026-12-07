// Owns worker result metadata, evidence labels and current-turn observations.
// Does not collect Git output, grant commit authority or mint verification.
// Split from delegation prompt and terminal-result construction in delegations.rs.

use crate::delegations::bound_delegation_workspace_observations;
use crate::state::StateInner;
use crate::wire::{
    Author, DelegationCommandResult, DelegationMode, DelegationRecord, DelegationResult,
    DelegationStatus, DelegationWritePolicy, SendMessageRequest, Session,
};
use crate::wire_messages::{Message, PendingPrompt};
use std::collections::BTreeSet;

pub(crate) fn worker_handoff_prompt(delegation: &DelegationRecord) -> String {
    let base = delegation.base_revision.as_deref().unwrap_or("unavailable");
    let worktree = worker_result_worktree_path(delegation).unwrap_or("unavailable");
    format!(
        "Worker handoff:\n\
- Host-recorded baseRevision: `{base}`; dedicated worktreePath: `{worktree}`.\n\
- In `Notes:` include `Git handoff:` with an ordinary Git diff or commit locator relative to that base, or explicitly say unavailable. Use the dedicated worktree, not the parent workspace.\n\
- An ordinary `git diff --binary <baseRevision>` omits untracked additions. Include new files explicitly through a task-authorized child-side intent-to-add/diff artifact, or an authorized local commit. Local staging and commits still require applicable task/repository authority; this guidance grants none.\n\
- An uncommitted workspace locator is mutable, not an immutable snapshot. Describe changes relative to the recorded base; neither workspace separation nor watcher paths prove who authored them.\n\
- In `Notes:` include `Child-reported native test outcome:` with the command, actual exit/counts and/or a result artifact locator, or explicitly say unavailable. Do not infer a test pass from completed status or Commands Run success.\n\
- This child-reported outcome is not host-recorded verification. Only the separate host/tracker record can establish that verification.\n\
- The parent chooses whether and how to integrate with ordinary Git. Completion and result retrieval do not stage, commit, import, merge, push, delete or synchronize either workspace.\n\
- The dedicated worktree stays at `{worktree}` (by default under the source repository's `.worktrees/`) after this delegation ends; the host does not remove it. The parent removes it with `git worktree remove` once it has harvested the work; a follow-up on this delegation is refused after that."
    )
}

fn worker_result_worktree_path(delegation: &DelegationRecord) -> Option<&str> {
    match &delegation.write_policy {
        DelegationWritePolicy::IsolatedWorktree { worktree_path, .. } => worktree_path.as_deref(),
        _ => None,
    }
}

pub(crate) fn apply_worker_handoff_expanded_text(
    text: &str,
    expanded_text: &mut Option<String>,
    delegation: &DelegationRecord,
) {
    if delegation.mode != DelegationMode::Worker {
        return;
    }
    let guidance = worker_handoff_prompt(delegation);
    if expanded_text
        .as_deref()
        .is_some_and(|existing| existing.contains(&guidance))
    {
        return;
    }
    // Keep the parent's visible task and transport metadata unchanged. The
    // expanded provider prompt repeats only the existing reporting contract;
    // admission, attachment validation and repository authority still apply.
    let task = expanded_text
        .as_deref()
        .filter(|existing| !existing.trim().is_empty())
        .unwrap_or(text);
    *expanded_text = Some(if task.trim().is_empty() {
        guidance
    } else {
        format!("{task}\n\n{guidance}")
    });
}

pub(crate) fn worker_followup_request(
    mut request: SendMessageRequest,
    delegation: &DelegationRecord,
) -> SendMessageRequest {
    apply_worker_handoff_expanded_text(&request.text, &mut request.expanded_text, delegation);
    request
}

pub(crate) fn worker_queued_followup_expanded_text(
    inner: &StateInner,
    child_session_id: &str,
    pending_prompt: &PendingPrompt,
) -> Option<String> {
    let mut expanded = pending_prompt.expanded_text.clone();
    if let Some(delegation) = inner
        .find_delegation_index_by_child_session_id(child_session_id)
        .map(|delegation_index| &inner.delegations[delegation_index])
        .filter(|delegation| {
            delegation.status == DelegationStatus::Running
                && delegation.queued_followup_prompt_id.as_deref()
                    == Some(pending_prompt.id.as_str())
        })
    {
        apply_worker_handoff_expanded_text(&pending_prompt.text, &mut expanded, delegation);
    }
    expanded
}

pub(crate) fn worker_current_attempt_start(session: &Session) -> Option<usize> {
    session
        .messages
        .iter()
        .rposition(|message| message.user_prompt_text().is_some())
        .map(|index| index + 1)
}

/// Called once when terminal result construction snapshots workspace observations.
/// All input is resident state: no Git, filesystem lookup or verification lookup.
pub(crate) fn record_worker_handoff(
    inner: &StateInner,
    delegation: &DelegationRecord,
    result: &mut DelegationResult,
) {
    result.base_revision = delegation.base_revision.clone();
    result.worktree_path = worker_result_worktree_path(delegation).map(str::to_owned);
    result.worker_output_unavailable = Some(true);
    result.commands_run.clear();
    // Writable legacy changedFiles is watcher data too, not an attributable diff.
    result.changed_files.clear();
    result.observed_workspace_changes.clear();
    result.observed_workspace_changes_omitted = 0;
    if let Some(child) = inner
        .find_session_index(&delegation.child_session_id)
        .and_then(|index| inner.sessions.get(index))
    {
        // A queued follow-up is admitted before its prompt enters the transcript.
        // The recorded id remains authoritative even if its queue entry was
        // removed before failure/cancel settlement. Never fall back to an old
        // user message when that exact prompt has not been promoted.
        let attempt_start = match delegation.queued_followup_prompt_id.as_deref() {
            Some(prompt_id) => child
                .session
                .messages
                .iter()
                .position(|message| {
                    matches!(message, Message::Text { id, author: Author::You, .. } if id == prompt_id)
                })
                .map(|index| index + 1),
            None => worker_current_attempt_start(&child.session),
        };
        let unstarted_followup =
            delegation.queued_followup_prompt_id.is_some() && attempt_start.is_none();
        result.worker_output_unavailable = Some(attempt_start.is_none());
        // Borrow the resident window: handoff needs command/path metadata,
        // never owned copies of unrelated transcript bodies under StateInner.
        let messages = child
            .session
            .messages
            .iter()
            .skip(attempt_start.unwrap_or(child.session.messages.len()));
        if attempt_start.is_none() {
            // A trimmed/missing prompt cannot establish current-attempt attribution.
            // The child transcript remains separate; result/output must not
            // promote unattributed retained prose as this attempt's output.
            result.notes.clear();
            result.notes.push(if unstarted_followup {
                "Worker attempt did not start, or its admitted prompt boundary is unavailable; current-attempt transcript evidence is unavailable."
                    .to_owned()
            } else {
                "Current-attempt boundary unavailable; child notes are not attributed to this attempt. Inspect the child transcript separately; result/output is summary-only.".to_owned()
            });
        }
        if result.status != DelegationStatus::Canceled {
            result.commands_run = messages
                .clone()
                .filter_map(|message| match message {
                    Message::Command {
                        command, status, ..
                    } => Some(DelegationCommandResult {
                        command: command.clone(),
                        status: status.label().to_owned(),
                    }),
                    _ => None,
                })
                .collect();
        }
        // Failed Notes were carried from the ordinary outcome's selected
        // packet by its constructor. Never independently re-scan for them.
        let mut observed = BTreeSet::new();
        for message in messages {
            if let Message::FileChanges { files, .. } = message {
                observed.extend(files.iter().map(|file| file.path.clone()));
            }
        }
        if attempt_start.is_some() {
            observed.extend(child.active_turn_file_changes.keys().cloned());
        }
        result.observed_workspace_changes = observed.into_iter().collect();
    }
    if result.worker_output_unavailable == Some(true) {
        result.findings.clear();
    }
    if !result
        .notes
        .iter()
        .any(|note| note.trim().to_ascii_lowercase().starts_with("git handoff:"))
    {
        result.notes.push(
            "Git handoff: unavailable (no attributable locator was recovered for this attempt)."
                .to_owned(),
        );
    }
    if !result.notes.iter().any(|note| {
        note.trim()
            .to_ascii_lowercase()
            .starts_with("child-reported native test outcome:")
    }) {
        result.notes.push("Child-reported native test outcome: unavailable (no attributable native outcome was recovered for this attempt).".to_owned());
    }
    result.notes.push("Worker handoff and native test outcome are child-reported, not host-recorded verification. commandsRun contains transcript statuses, not native test exit evidence; workspace watcher paths are observations, not an attributable Git diff.".to_owned());
    bound_delegation_workspace_observations(result);
}
