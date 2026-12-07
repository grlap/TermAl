// Reading a delegation's outcome from its child session: the result packet
// of the child's current turn (its last assistant message, or an earlier one
// of that turn when the runtime appended text after the packet) and the
// child's authoritative output. Does not own parsing the packet
// (delegation_result_parser.rs) or shaping the result for a client
// (result_view.rs). New file, split from delegations.rs.

use crate::delegation_result_parser::{
    is_delegation_stop_marker, parse_delegation_result_packet,
    synthesize_delegation_result_from_assistant_output,
};
use crate::delegations::result_view::{
    child_commands_run, child_workspace_observed_changes, non_empty_trimmed,
};
use crate::session_interaction::QueuedPromptRecord;
use crate::session_runtime::SessionRuntime;
use crate::state::{SessionRecord, StateInner};
use crate::wire::{
    Author, DelegationCommandResult, DelegationFinding, DelegationRecord, DelegationStatus,
    Session, SessionStatus,
};
use crate::wire_messages::Message;

pub(crate) enum DelegationChildOutcome {
    Running,
    Completed {
        summary: String,
        findings: Vec<DelegationFinding>,
        findings_incomplete: bool,
        changed_files: Vec<String>,
        files_inspected: Vec<String>,
        commands_run: Vec<DelegationCommandResult>,
        notes: Vec<String>,
        source_message_id: Option<String>,
    },
    Failed {
        summary: String,
        findings: Vec<DelegationFinding>,
        notes: Vec<String>,
        findings_incomplete: bool,
        source_message_id: Option<String>,
    },
    IdleWithoutResult {
        findings_incomplete: bool,
        source_message_id: Option<String>,
    },
    Missing,
}

pub(crate) struct ParsedDelegationResult {
    pub(crate) status: DelegationStatus,
    pub(crate) summary: String,
    pub(crate) findings: Vec<DelegationFinding>,
    pub(crate) findings_incomplete: bool,
    pub(crate) files_inspected: Vec<String>,
    pub(crate) notes: Vec<String>,
}

pub(crate) fn delegation_child_outcome(
    inner: &StateInner,
    child_session_id: &str,
) -> DelegationChildOutcome {
    let Some(child_index) = inner.find_session_index(child_session_id) else {
        return DelegationChildOutcome::Missing;
    };
    let child = &inner.sessions[child_index];
    // A held authorization has not produced a provider outcome. Polling must
    // not mistake Idle (or a previous follow-up result) for completion/failure.
    if child.orchestrator_auto_dispatch_blocked
        && child
            .queued_prompts
            .front()
            .is_some_and(QueuedPromptRecord::has_stored_history)
    {
        return DelegationChildOutcome::Running;
    }
    match child.session.status {
        SessionStatus::Active | SessionStatus::Approval | SessionStatus::Stopping => {
            if !matches!(child.runtime, SessionRuntime::None) || !child.is_local_session() {
                return DelegationChildOutcome::Running;
            }
            delegation_child_result_for_status(child).unwrap_or_else(|| {
                let source_message_id =
                    latest_non_stop_current_turn_assistant_message_id(&child.session);
                let findings_incomplete =
                    source_message_id.is_some() || !child_current_turn_window_complete(child);
                DelegationChildOutcome::Failed {
                    summary: delegation_child_missing_runtime_summary(child),
                    findings: Vec::new(),
                    notes: Vec::new(),
                    findings_incomplete,
                    source_message_id,
                }
            })
        }
        SessionStatus::Error => {
            // Runtime wrappers can surface a generic child-session error after
            // the reviewer already wrote a well-formed result packet. For this
            // error state, trust only the latest assistant candidate so an older
            // packet followed by newer error text cannot mask the real failure.
            // When an earlier current-turn packet is superseded by trailing
            // error text, preserve Failed and the terminal error summary while
            // pinning the newest parseable current-turn packet only if it
            // carries recognized findings so full-output paging does not hide
            // them behind the trailing error text.
            delegation_child_result_for_status(child).unwrap_or_else(|| {
                let findings_incomplete =
                    latest_non_stop_current_turn_assistant_message_id(&child.session).is_some()
                        || !child_current_turn_window_complete(child);
                let source_message_id =
                    latest_assistant_delegation_result_with_message_id(&child.session, false)
                        .and_then(|(result, message_id)| {
                            (!result.findings.is_empty())
                                .then_some(message_id)
                                .flatten()
                        });
                DelegationChildOutcome::Failed {
                    summary: child.session.preview.clone(),
                    findings: Vec::new(),
                    notes: Vec::new(),
                    findings_incomplete,
                    source_message_id,
                }
            })
        }
        SessionStatus::Idle => delegation_child_result_for_status(child).unwrap_or_else(|| {
            let source_message_id =
                latest_non_stop_current_turn_assistant_message_id(&child.session);
            let findings_incomplete =
                source_message_id.is_some() || !child_current_turn_window_complete(child);
            DelegationChildOutcome::IdleWithoutResult {
                findings_incomplete,
                source_message_id,
            }
        }),
    }
}

// Keep result provenance consistent for lifecycle settlement and evaluator
// presentation. Error trusts only the latest candidate; Idle and lost-runtime
// settlement can find an explicit packet before trailing runtime text within
// the current turn and pin that selected message so full-output paging returns
// the exact packet whose findings were dropped.
pub(crate) fn delegation_child_result_for_status(
    child: &SessionRecord,
) -> Option<DelegationChildOutcome> {
    match child.session.status {
        SessionStatus::Error => delegation_child_latest_result_outcome(child),
        SessionStatus::Idle => delegation_child_result_outcome(child, true),
        SessionStatus::Active | SessionStatus::Approval | SessionStatus::Stopping => {
            delegation_child_result_outcome(child, false)
        }
    }
}

fn delegation_child_result_outcome(
    child: &SessionRecord,
    synthesize_plain_output: bool,
) -> Option<DelegationChildOutcome> {
    let (result, source_message_id) = latest_assistant_delegation_result_with_message_id(
        &child.session,
        synthesize_plain_output,
    )?;
    Some(delegation_child_outcome_from_result(
        child,
        result,
        source_message_id,
    ))
}

fn delegation_child_latest_result_outcome(child: &SessionRecord) -> Option<DelegationChildOutcome> {
    let (result, source_message_id) =
        latest_assistant_message_delegation_result_with_message_id(&child.session)?;
    Some(delegation_child_outcome_from_result(
        child,
        result,
        source_message_id,
    ))
}

fn delegation_child_outcome_from_result(
    child: &SessionRecord,
    result: ParsedDelegationResult,
    source_message_id: Option<String>,
) -> DelegationChildOutcome {
    if result.status == DelegationStatus::Failed {
        let findings_incomplete = result.findings_incomplete || !result.findings.is_empty();
        return DelegationChildOutcome::Failed {
            summary: result.summary,
            findings: result.findings,
            notes: result.notes,
            findings_incomplete,
            source_message_id,
        };
    }

    DelegationChildOutcome::Completed {
        summary: result.summary,
        findings: result.findings,
        findings_incomplete: result.findings_incomplete,
        changed_files: child_workspace_observed_changes(&child.session),
        files_inspected: result.files_inspected,
        commands_run: child_commands_run(&child.session),
        notes: result.notes,
        source_message_id,
    }
}

fn delegation_child_missing_runtime_summary(child: &SessionRecord) -> String {
    format!(
        "{} session exited before the active turn completed",
        child.session.agent.name()
    )
}

#[cfg(test)]
pub(crate) fn latest_assistant_delegation_result(
    session: &Session,
    synthesize_plain_output: bool,
) -> Option<ParsedDelegationResult> {
    latest_assistant_delegation_result_with_message_id(session, synthesize_plain_output)
        .map(|(result, _)| result)
}

fn latest_assistant_delegation_result_with_message_id(
    session: &Session,
    synthesize_plain_output: bool,
) -> Option<(ParsedDelegationResult, Option<String>)> {
    // Walk back through assistant messages and parse each candidate. The agent
    // is asked to put `## Result` last, but realistic runtimes can append a
    // trailing chunk after the result packet (status text, diff summary, etc.).
    // Stopping at the latest assistant message would misclassify those runs as
    // `IdleWithoutResult`; instead, keep scanning until we find a parseable
    // packet.
    let mut latest_assistant_output = None;
    for message in session.messages.iter().rev() {
        // A resumed delegation keeps its transcript. Never let a new follow-up
        // turn fall back to an older turn's valid packet: if the current turn
        // produced plain output, synthesize that output after reaching its
        // user-prompt boundary instead.
        if message.user_prompt_text().is_some() {
            break;
        }
        let Some(text) = assistant_delegation_result_candidate_text(message) else {
            continue;
        };
        if let Some(result) = parse_delegation_result_packet(&text) {
            return Some((result, Some(message.id().to_owned())));
        }
        latest_assistant_output.get_or_insert(text);
    }
    if !synthesize_plain_output {
        return None;
    }
    // Plain-output synthesis is only for idle children whose turn reached a
    // normal stop without emitting a result packet. Active/approval children
    // with no runtime still need the missing-runtime failure path.
    latest_assistant_output
        .as_deref()
        .and_then(synthesize_delegation_result_from_assistant_output)
        .map(|result| (result, None))
}

pub(crate) fn child_current_turn_window_complete(child: &SessionRecord) -> bool {
    child_current_turn_window_complete_before_prompt(child, None)
}

pub(super) fn child_current_turn_window_complete_before_prompt(
    child: &SessionRecord,
    admitted_prompt: Option<&str>,
) -> bool {
    child.message_start_index == 0
        || child.session.messages.iter().any(|message| {
            message.user_prompt_text().is_some()
                && !admitted_prompt.is_some_and(|id| message.id() == id)
        })
}

pub(crate) fn latest_non_stop_current_turn_assistant_message_id(
    session: &Session,
) -> Option<String> {
    latest_non_stop_current_turn_assistant_message_id_before_prompt(session, None)
}

pub(super) fn latest_non_stop_current_turn_assistant_message_id_before_prompt(
    session: &Session,
    admitted_prompt: Option<&str>,
) -> Option<String> {
    for message in session.messages.iter().rev() {
        if admitted_prompt.is_some_and(|id| message.id() == id)
            && message.user_prompt_text().is_some()
        {
            continue;
        }
        if message.user_prompt_text().is_some() {
            break;
        }
        if let Some(text) = assistant_delegation_result_candidate_text(message)
            && !is_delegation_stop_marker(&text)
        {
            return Some(message.id().to_owned());
        }
    }
    None
}

fn latest_assistant_message_delegation_result_with_message_id(
    session: &Session,
) -> Option<(ParsedDelegationResult, Option<String>)> {
    // Unlike the idle/completed path, errored children must not scan past the
    // latest assistant candidate: if that latest candidate is non-result text,
    // any earlier result packet is stale relative to the terminal error.
    for message in session.messages.iter().rev() {
        if message.user_prompt_text().is_some() {
            break;
        }
        let Some(text) = assistant_delegation_result_candidate_text(message) else {
            continue;
        };
        return parse_delegation_result_packet(&text)
            .map(|result| (result, Some(message.id().to_owned())));
    }
    None
}

fn assistant_delegation_result_candidate_text(message: &Message) -> Option<String> {
    assistant_delegation_result_candidate_raw_text(message).and_then(non_empty_trimmed)
}

pub(super) fn assistant_delegation_result_candidate_raw_text(message: &Message) -> Option<&str> {
    match message {
        Message::Text {
            author: Author::Assistant,
            text,
            ..
        } => Some(text.as_str()),
        Message::Markdown {
            author: Author::Assistant,
            markdown,
            title,
            ..
        } => (!markdown.trim().is_empty())
            .then_some(markdown.as_str())
            .or_else(|| (!title.trim().is_empty()).then_some(title.as_str())),
        Message::SubagentResult {
            author: Author::Assistant,
            summary,
            title,
            ..
        } => (!summary.trim().is_empty())
            .then_some(summary.as_str())
            .or_else(|| (!title.trim().is_empty()).then_some(title.as_str())),
        Message::Diff {
            author: Author::Assistant,
            summary,
            ..
        } => Some(summary.as_str()),
        _ => None,
    }
    .filter(|value| !value.trim().is_empty())
}

/// Returns the authoritative current-turn output for a settled delegation.
/// For `Failed` records whose settlement pinned an exact current-turn message
/// (an explicit `Status: failed` packet followed by trailing text, or partial
/// non-stop prose before a user-stop marker on a stopped-Idle or lost-runtime
/// child), returns that exact message within the current prompt boundary; all
/// other cases delegate to `delegation_child_output_before_prompt`'s
/// latest-only fence.
pub(crate) fn delegation_child_authoritative_output_for_delegation<'a>(
    session: &'a Session,
    delegation: &DelegationRecord,
) -> Option<&'a str> {
    delegation_child_authoritative_output_for_delegation_before_prompt(session, delegation, None)
}

pub(crate) fn delegation_child_authoritative_output_for_delegation_before_prompt<'a>(
    session: &'a Session,
    delegation: &DelegationRecord,
    admitted_prompt: Option<&str>,
) -> Option<&'a str> {
    if delegation.status == DelegationStatus::Failed
        && let Some(message_id) = delegation.attempt.failed_output_message_id.as_deref()
    {
        return delegation_child_current_turn_assistant_message_before_prompt(
            session,
            message_id,
            admitted_prompt,
        );
    }
    delegation_child_output_before_prompt(session, delegation.status, admitted_prompt)
}

fn delegation_child_current_turn_assistant_message_before_prompt<'a>(
    session: &'a Session,
    message_id: &str,
    admitted_prompt: Option<&str>,
) -> Option<&'a str> {
    for message in session.messages.iter().rev() {
        if admitted_prompt.is_some_and(|id| message.id() == id)
            && message.user_prompt_text().is_some()
        {
            continue;
        }
        if message.user_prompt_text().is_some() {
            break;
        }
        if message.id() != message_id {
            continue;
        }
        let raw_text = assistant_delegation_result_candidate_raw_text(message)?;
        if !raw_text.trim().is_empty() && !is_delegation_stop_marker(raw_text) {
            return Some(raw_text);
        }
        return None;
    }
    None
}

/// Returns the same current-turn assistant candidate that owns the compact
/// delegation result, but without the result-summary truncation. Failed and
/// canceled children use only their latest candidate so an older successful
/// packet cannot mask newer terminal output.
pub(crate) fn delegation_child_output_before_prompt<'a>(
    session: &'a Session,
    status: DelegationStatus,
    admitted_prompt: Option<&str>,
) -> Option<&'a str> {
    let mut latest_assistant_output = None;
    for message in session.messages.iter().rev() {
        if admitted_prompt.is_some_and(|id| message.id() == id)
            && message.user_prompt_text().is_some()
        {
            continue;
        }
        if message.user_prompt_text().is_some() {
            break;
        }
        let Some(raw_text) = assistant_delegation_result_candidate_raw_text(message) else {
            continue;
        };
        if latest_assistant_output.is_none() {
            latest_assistant_output = Some(raw_text);
            if matches!(
                status,
                DelegationStatus::Failed | DelegationStatus::Canceled
            ) {
                break;
            }
        }
        if parse_delegation_result_packet(raw_text).is_some() {
            return Some(raw_text);
        }
    }
    latest_assistant_output
}
