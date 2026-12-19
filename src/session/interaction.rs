// Per-SessionRecord mutation helpers — approvals, user input, MCP
// elicitation, Codex app requests, queued prompts, and the preview-text
// projections that show the user what's happening in each session.
//
// These helpers all take `&mut SessionRecord` (or `&SessionRecord` for
// read-only projections) and encapsulate the invariants for a single
// session's in-memory state: how a pending approval moves through
// Pending/Accepted/Rejected, how queued prompts get FIFO'd with user
// prompts prioritized over orchestrator work, how the latest interaction
// preview string is computed for the sidebar.
//
// Covers:
// - Pending-request housekeeping: production `clear_all_pending_requests`
//   plus the test-only `has_pending_requests` assertion helper
// - Agent command merge/dedupe: `merge_agent_commands`, `dedupe_agent_commands`
// - Codex thread state: `normalized_codex_thread_state`,
//   `sync_codex_thread_state`, `set_record_codex_thread_state`,
//   `set_record_external_session_id`, `record_has_archived_codex_thread`
// - Prompt-queue sync: `sync_pending_prompts`
// - Interaction state transitions: `set_approval_decision_on_record`,
//   `set_user_input_request_state_on_record`,
//   `set_mcp_elicitation_request_state_on_record`,
//   `set_codex_app_request_state_on_record`
// - Preview-text projections: `latest_pending_interaction_preview`,
//   `approval_preview_text`, `user_input_request_preview_text`,
//   `mcp_elicitation_request_preview_text`, `codex_app_request_preview_text`,
//   `sync_session_interaction_state`
// - Test-only queue fixture: `queue_prompt_on_record`
// - Queue mutations: `queue_orchestrator_prompt_on_record`,
//   `queue_prompt_on_record_with_source`,
//   `prioritize_user_queued_prompts`,
//   `clear_queued_prompts_by_source`,
//   `clear_stopped_orchestrator_queued_prompts`
//
// Extracted from state.rs so state.rs can stay focused on `StateInner`
// + commit_locked() + SSE broadcasting.

use crate::mailboxes::note_mailbox_continuation_boundary;
use crate::messages::message_index_on_record;
use crate::persist::session_flag_is_false;
use crate::prompt_queue::QueuedTurnOwner;
use crate::prompt_queue::ordinary_queue_entry_is_runnable;
use crate::prompt_queue::{
    QUEUE_REMOVAL_UNSENT_REASON, handing_off_head, prune_prompt_deliveries,
    settle_removed_handing_off_head,
};
use crate::prompt_queue::{
    prune_queued_prompt_durability_holds, queued_prompt_held_for_durability,
    queued_prompt_kept_standalone,
};
use crate::runtime::PromptImageAttachment;
use crate::state::SessionRecord;
use crate::wire::{
    Agent, AgentCommand, ApprovalDecision, CodexThreadState, InteractionRequestState,
    McpElicitationAction, Message, MessageSource, PendingPrompt, SessionStatus,
};
use anyhow::{Result, anyhow};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashSet};

/// Returns whether pending requests for test assertions.
#[cfg(test)]
pub(crate) fn has_pending_requests(record: &SessionRecord) -> bool {
    !record.pending_claude_approvals.is_empty()
        || !record.pending_claude_user_inputs.is_empty()
        || !record.pending_codex_approvals.is_empty()
        || !record.pending_codex_user_inputs.is_empty()
        || !record.pending_codex_mcp_elicitations.is_empty()
        || !record.pending_codex_app_requests.is_empty()
        || !record.pending_acp_approvals.is_empty()
}

/// Clears all pending requests.
pub(crate) fn clear_all_pending_requests(record: &mut SessionRecord) {
    record.pending_claude_approvals.clear();
    record.pending_claude_user_inputs.clear();
    record.pending_codex_approvals.clear();
    record.pending_codex_user_inputs.clear();
    record.pending_codex_mcp_elicitations.clear();
    record.pending_codex_app_requests.clear();
    record.pending_acp_approvals.clear();
    record.pending_acp_approval_order.clear();
}

/// Merges agent commands.
pub(crate) fn merge_agent_commands(
    preferred: &[AgentCommand],
    fallback: &[AgentCommand],
) -> Vec<AgentCommand> {
    if preferred.is_empty() {
        return dedupe_agent_commands(fallback.to_vec());
    }
    if fallback.is_empty() {
        return dedupe_agent_commands(preferred.to_vec());
    }

    let mut commands = preferred.to_vec();
    commands.extend(fallback.iter().cloned());
    dedupe_agent_commands(commands)
}

/// Deduplicates agent commands.
pub(crate) fn dedupe_agent_commands(commands: Vec<AgentCommand>) -> Vec<AgentCommand> {
    let mut seen = HashSet::new();
    let mut deduped = Vec::new();
    for command in commands {
        let key = command.name.trim().to_ascii_lowercase();
        if key.is_empty() || !seen.insert(key) {
            continue;
        }
        deduped.push(command);
    }
    deduped.sort_by(|left, right| {
        left.name
            .to_ascii_lowercase()
            .cmp(&right.name.to_ascii_lowercase())
    });
    deduped
}

/// Returns the normalized Codex thread state.
pub(crate) fn normalized_codex_thread_state(
    agent: Agent,
    external_session_id: Option<&str>,
    current_state: Option<CodexThreadState>,
) -> Option<CodexThreadState> {
    if !agent.supports_codex_prompt_settings() || external_session_id.is_none() {
        return None;
    }

    Some(current_state.unwrap_or(CodexThreadState::Active))
}

/// Syncs Codex thread state.
pub(crate) fn sync_codex_thread_state(record: &mut SessionRecord) {
    record.session.codex_thread_state = normalized_codex_thread_state(
        record.session.agent,
        record.external_session_id.as_deref(),
        record.session.codex_thread_state,
    );
}

/// Sets record external session ID.
pub(crate) fn set_record_external_session_id(
    record: &mut SessionRecord,
    external_session_id: Option<String>,
) {
    if record.external_session_id != external_session_id {
        record.gemini_override_reservation = None;
        record.codex_terminal_archive = None;
        record.mark_gemini_conversation_dirty();
        // Switching away from an existing external conversation starts fresh
        // history, while recording the initial id of the current conversation
        // (`None -> Some(id)`) preserves its delivered role state.
        if record.external_session_id.is_some() {
            record.session_role_notice.reset_for_new_runtime();
        }
    }
    record.external_session_id = external_session_id.clone();
    record.session.external_session_id = external_session_id;
    sync_codex_thread_state(record);
}

/// Sets record Codex thread state.
pub(crate) fn set_record_codex_thread_state(
    record: &mut SessionRecord,
    thread_state: CodexThreadState,
) {
    record.session.codex_thread_state = normalized_codex_thread_state(
        record.session.agent,
        record.external_session_id.as_deref(),
        Some(thread_state),
    );
    // Only the automatic archive owner may attach provenance after confirming
    // its own side effect. A thread-state notification alone cannot create it.
    record.codex_terminal_archive = None;
}

/// Records has archived Codex thread.
pub(crate) fn record_has_archived_codex_thread(record: &SessionRecord) -> bool {
    record.session.codex_thread_state == Some(CodexThreadState::Archived)
}

/// Defines the queued prompt source variants.
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum QueuedPromptSource {
    #[default]
    User,
    /// Classified at the explicit human request boundary, before attribution
    /// lookup. Legacy/default User rows never acquire this provenance.
    Human,
    Mailbox,
    /// An authenticated test request keeps its exact mailbox wake.
    TypedMailbox,
    Orchestrator,
}

impl QueuedPromptSource {
    pub(crate) fn is_mailbox(self) -> bool {
        matches!(self, Self::Mailbox | Self::TypedMailbox)
    }
}

/// Represents a queued prompt record.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) struct QueuedPromptRecord {
    // Saved before an ordinary degraded handoff. After a restart this means
    // provider delivery is unknown, never permission to replay the prompt.
    #[serde(default, skip_serializing_if = "session_flag_is_false")]
    pub(crate) engram_ordinary_handoff: bool,
    // Global transcript position survives eviction from the resident window.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) promoted_message_index: Option<usize>,
    // `None` is a definitive not-yet-promoted disposition only for current
    // records. Legacy rows omit this marker and remain fail-closed when their
    // possible transcript position has already been evicted.
    #[serde(default, skip_serializing_if = "session_flag_is_false")]
    pub(crate) promotion_disposition_known: bool,
    #[serde(default, skip_serializing_if = "session_flag_is_false")]
    pub(crate) engram_waiting: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) engram_bind: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) engram_evaluate: Option<Value>,
    #[serde(default, skip_serializing_if = "session_flag_is_false")]
    pub(crate) engram_interrupted: bool,
    pub(crate) source: QueuedPromptSource,
    pub(crate) attachments: Vec<PromptImageAttachment>,
    pub(crate) pending_prompt: PendingPrompt,
}

impl QueuedPromptRecord {
    fn projected_interrupted(&self) -> bool {
        self.engram_interrupted || self.engram_ordinary_handoff || !self.promotion_disposition_known
    }

    // History protects immutable stored content from mailbox coalescing. It
    // is never consulted as an authorization or a prerequisite to dispatch.
    pub(crate) fn has_stored_history(&self) -> bool {
        self.engram_bind.is_some()
            || self.engram_evaluate.is_some()
            || self.engram_waiting
            || self.engram_interrupted
            || self.engram_ordinary_handoff
            || self.promoted_message_index.is_some()
            || !self.promotion_disposition_known
    }
}

/// Syncs pending prompts.
pub(crate) fn projected_pending_prompts(record: &SessionRecord) -> Vec<PendingPrompt> {
    record
        .queued_prompts
        .iter()
        .map(|queued| {
            let mut prompt = queued.pending_prompt.clone();
            prompt.engram_interrupted = queued.projected_interrupted();
            prompt.is_engram_retained = queued.has_stored_history();
            prompt
        })
        .collect()
}

// The public queue hash depends only on ordered identity and disposition, not
// prompt bodies. Borrow the same authority as projected_pending_prompts so a
// warm metadata cut can validate it without cloning prompts or hashing again.
pub(crate) fn projected_pending_prompt_identities(
    record: &SessionRecord,
) -> impl Iterator<Item = (&str, bool, bool)> {
    let authoritative = record.is_local_session() && !record.queued_prompts.is_empty();
    let queued_count = if authoritative {
        record.queued_prompts.len()
    } else {
        0
    };
    let embedded = if authoritative {
        &[]
    } else {
        record.session.pending_prompts.as_slice()
    };
    record
        .queued_prompts
        .iter()
        .take(queued_count)
        .map(|queued| {
            (
                queued.pending_prompt.id.as_str(),
                queued.projected_interrupted(),
                queued.has_stored_history(),
            )
        })
        .chain(embedded.iter().map(|prompt| {
            (
                prompt.id.as_str(),
                prompt.engram_interrupted,
                prompt.is_engram_retained,
            )
        }))
}

pub(crate) fn sync_pending_prompts(record: &mut SessionRecord) {
    if !record.is_local_session() {
        return;
    }
    sync_queue_metadata(record);
    prune_prompt_deliveries(record);
}

/// Reconcile only the live queue and its attachments when the receipt
/// and delivery view indexes are already current.
pub(crate) fn sync_queue_metadata(record: &mut SessionRecord) {
    let missing_single_peer_messages = record
        .queued_prompts
        .iter()
        .filter(|queued| {
            queued.attachments.is_empty()
                && queued
                    .pending_prompt
                    .source
                    .as_ref()
                    .is_some_and(MessageSource::is_peer)
        })
        .filter(|queued| {
            !record
                .queued_peer_messages
                .contains_key(&queued.pending_prompt.id)
        })
        .map(|queued| {
            (
                queued.pending_prompt.id.clone(),
                vec![queued.pending_prompt.clone()],
            )
        })
        .collect::<Vec<_>>();
    record
        .queued_peer_messages
        .extend(missing_single_peer_messages);
    let live_prompt_ids = record
        .queued_prompts
        .iter()
        .map(|queued| queued.pending_prompt.id.as_str())
        .collect::<Vec<_>>();
    record
        .queued_peer_messages
        .retain(|prompt_id, _| live_prompt_ids.contains(&prompt_id.as_str()));
    record
        .engram
        .named_root_continuations
        .retain(|prompt_id, _| live_prompt_ids.contains(&prompt_id.as_str()));
    prune_queued_prompt_durability_holds(record);
    record.session.pending_prompts = projected_pending_prompts(record);
}

/// Sets approval decision on record.
pub(crate) fn set_approval_decision_on_record(
    record: &mut SessionRecord,
    message_id: &str,
    decision: ApprovalDecision,
) -> Result<usize> {
    let Some(message_index) = message_index_on_record(record, message_id) else {
        return Err(anyhow!("approval message `{message_id}` not found"));
    };
    let Some(message) = record.session.messages.get_mut(message_index) else {
        return Err(anyhow!("approval message `{message_id}` not found"));
    };
    match message {
        Message::Approval {
            id,
            decision: current,
            ..
        } if id == message_id => {
            *current = decision;
            record.mark_body_changed(message_id);
            Ok(message_index)
        }
        _ => Err(anyhow!("approval message `{message_id}` not found")),
    }
}

/// Sets user input request state on record.
pub(crate) fn set_user_input_request_state_on_record(
    record: &mut SessionRecord,
    message_id: &str,
    state: InteractionRequestState,
    submitted_answers: Option<BTreeMap<String, Vec<String>>>,
) -> Result<usize> {
    let Some(message_index) = message_index_on_record(record, message_id) else {
        return Err(anyhow!("user input request `{message_id}` not found"));
    };
    let Some(message) = record.session.messages.get_mut(message_index) else {
        return Err(anyhow!("user input request `{message_id}` not found"));
    };
    match message {
        Message::UserInputRequest {
            id,
            state: current_state,
            submitted_answers: current_answers,
            ..
        } if id == message_id => {
            *current_state = state;
            *current_answers = submitted_answers;
            record.mark_body_changed(message_id);
            Ok(message_index)
        }
        _ => Err(anyhow!("user input request `{message_id}` not found")),
    }
}

/// Sets MCP elicitation request state on record.
pub(crate) fn set_mcp_elicitation_request_state_on_record(
    record: &mut SessionRecord,
    message_id: &str,
    state: InteractionRequestState,
    submitted_action: Option<McpElicitationAction>,
    submitted_content: Option<Value>,
) -> Result<usize> {
    let Some(message_index) = message_index_on_record(record, message_id) else {
        return Err(anyhow!("MCP elicitation request `{message_id}` not found"));
    };
    let Some(message) = record.session.messages.get_mut(message_index) else {
        return Err(anyhow!("MCP elicitation request `{message_id}` not found"));
    };
    match message {
        Message::McpElicitationRequest {
            id,
            state: current_state,
            submitted_action: current_action,
            submitted_content: current_content,
            ..
        } if id == message_id => {
            *current_state = state;
            *current_action = submitted_action;
            *current_content = submitted_content;
            record.mark_body_changed(message_id);
            Ok(message_index)
        }
        _ => Err(anyhow!("MCP elicitation request `{message_id}` not found")),
    }
}

/// Sets Codex app request state on record.
pub(crate) fn set_codex_app_request_state_on_record(
    record: &mut SessionRecord,
    message_id: &str,
    state: InteractionRequestState,
    submitted_result: Option<Value>,
) -> Result<usize> {
    let Some(message_index) = message_index_on_record(record, message_id) else {
        return Err(anyhow!("Codex app request `{message_id}` not found"));
    };
    let Some(message) = record.session.messages.get_mut(message_index) else {
        return Err(anyhow!("Codex app request `{message_id}` not found"));
    };
    match message {
        Message::CodexAppRequest {
            id,
            state: current_state,
            submitted_result: current_result,
            ..
        } if id == message_id => {
            *current_state = state;
            *current_result = submitted_result;
            record.mark_body_changed(message_id);
            Ok(message_index)
        }
        _ => Err(anyhow!("Codex app request `{message_id}` not found")),
    }
}

/// Returns the latest pending interaction preview.
fn latest_pending_interaction_preview(record: &SessionRecord) -> Option<String> {
    for message in record.session.messages.iter().rev() {
        match message {
            Message::Approval {
                decision: ApprovalDecision::Pending,
                ..
            } => {
                return Some(approval_preview_text(
                    record.session.agent.name(),
                    ApprovalDecision::Pending,
                ));
            }
            Message::UserInputRequest {
                state: InteractionRequestState::Pending,
                ..
            } => {
                return Some(user_input_request_preview_text(
                    record.session.agent.name(),
                    InteractionRequestState::Pending,
                ));
            }
            Message::McpElicitationRequest {
                state: InteractionRequestState::Pending,
                ..
            } => {
                return Some(mcp_elicitation_request_preview_text(
                    record.session.agent.name(),
                    InteractionRequestState::Pending,
                    None,
                ));
            }
            Message::CodexAppRequest {
                state: InteractionRequestState::Pending,
                ..
            } => {
                return Some(codex_app_request_preview_text(
                    record.session.agent.name(),
                    InteractionRequestState::Pending,
                ));
            }
            _ => {}
        }
    }

    None
}

pub(crate) fn approval_preview_text(agent_name: &str, decision: ApprovalDecision) -> String {
    match decision {
        ApprovalDecision::Pending => "Approval pending.".to_owned(),
        ApprovalDecision::Interrupted => "Approval expired after TermAl restarted.".to_owned(),
        ApprovalDecision::Canceled => {
            format!("Approval canceled. {agent_name} is continuing\u{2026}")
        }
        ApprovalDecision::Accepted => {
            format!("Approval granted. {agent_name} is continuing\u{2026}")
        }
        ApprovalDecision::AcceptedForSession => {
            format!("Approval granted for this session. {agent_name} is continuing\u{2026}")
        }
        ApprovalDecision::Rejected => {
            format!("Approval rejected. {agent_name} is continuing\u{2026}")
        }
    }
}

pub(crate) fn user_input_request_preview_text(
    agent_name: &str,
    state: InteractionRequestState,
) -> String {
    match state {
        InteractionRequestState::Pending => "Input requested.".to_owned(),
        InteractionRequestState::Submitted => {
            format!("Input submitted. {agent_name} is continuing\u{2026}")
        }
        InteractionRequestState::Interrupted => {
            "Input request expired after TermAl restarted.".to_owned()
        }
        InteractionRequestState::Canceled => {
            format!("Input request canceled. {agent_name} is continuing\u{2026}")
        }
        InteractionRequestState::Declined => {
            format!(
                "Questions resolved without answers. {agent_name} is deciding on its own\u{2026}"
            )
        }
    }
}

/// Handles MCP elicitation request preview text.
pub(crate) fn mcp_elicitation_request_preview_text(
    agent_name: &str,
    state: InteractionRequestState,
    action: Option<McpElicitationAction>,
) -> String {
    match state {
        InteractionRequestState::Pending => "MCP input requested.".to_owned(),
        InteractionRequestState::Submitted => {
            match action.unwrap_or(McpElicitationAction::Accept) {
                McpElicitationAction::Accept => {
                    format!("MCP input submitted. {agent_name} is continuing\u{2026}")
                }
                McpElicitationAction::Decline => {
                    format!("MCP request declined. {agent_name} is continuing\u{2026}")
                }
                McpElicitationAction::Cancel => {
                    format!("MCP request canceled. {agent_name} is continuing\u{2026}")
                }
            }
        }
        InteractionRequestState::Interrupted => {
            "MCP input request expired after TermAl restarted.".to_owned()
        }
        InteractionRequestState::Canceled => {
            format!("MCP input request canceled. {agent_name} is continuing\u{2026}")
        }
        // Unreachable today: only declinable Claude user-input cards can be
        // declined, but the shared state enum keeps this match exhaustive.
        InteractionRequestState::Declined => {
            format!("MCP input request declined. {agent_name} is continuing\u{2026}")
        }
    }
}

/// Handles Codex app request preview text.
pub(crate) fn codex_app_request_preview_text(
    agent_name: &str,
    state: InteractionRequestState,
) -> String {
    match state {
        InteractionRequestState::Pending => "Codex response requested.".to_owned(),
        InteractionRequestState::Submitted => {
            format!("Codex response submitted. {agent_name} is continuing\u{2026}")
        }
        InteractionRequestState::Interrupted => {
            "Codex request expired after TermAl restarted.".to_owned()
        }
        InteractionRequestState::Canceled => {
            format!("Codex request canceled. {agent_name} is continuing\u{2026}")
        }
        // Unreachable today: only declinable Claude user-input cards can be
        // declined, but the shared state enum keeps this match exhaustive.
        InteractionRequestState::Declined => {
            format!("Codex request declined. {agent_name} is continuing\u{2026}")
        }
    }
}

/// Syncs session interaction state.
pub(crate) fn sync_session_interaction_state(record: &mut SessionRecord, resolved_preview: String) {
    if !record.runtime_projection_allowed() {
        return;
    }
    if let Some(preview) = latest_pending_interaction_preview(record) {
        record.session.status = SessionStatus::Approval;
        record.session.preview = preview;
        return;
    }

    if matches!(
        record.session.status,
        SessionStatus::Approval | SessionStatus::Active
    ) {
        record.session.status = SessionStatus::Active;
        record.session.preview = resolved_preview;
    }
}
/// Queues prompt on record.
#[cfg(test)]
pub(crate) fn queue_prompt_on_record(
    record: &mut SessionRecord,
    pending_prompt: PendingPrompt,
    attachments: Vec<PromptImageAttachment>,
) {
    queue_prompt_on_record_with_source(
        record,
        pending_prompt,
        attachments,
        QueuedPromptSource::User,
    );
}

/// Queues orchestrator prompt on record.
pub(crate) fn queue_orchestrator_prompt_on_record(
    record: &mut SessionRecord,
    pending_prompt: PendingPrompt,
    attachments: Vec<PromptImageAttachment>,
) {
    queue_prompt_on_record_with_source(
        record,
        pending_prompt,
        attachments,
        QueuedPromptSource::Orchestrator,
    );
}

/// Queues prompt on record with source and returns the committed queue carrier
/// prompt id (which is the existing tail batch id when a peer message batches
/// into an existing carrier).
pub(crate) fn queue_prompt_on_record_with_source(
    record: &mut SessionRecord,
    pending_prompt: PendingPrompt,
    attachments: Vec<PromptImageAttachment>,
    source: QueuedPromptSource,
) -> String {
    if pending_prompt
        .source
        .as_ref()
        .is_some_and(MessageSource::is_peer)
        && attachments.is_empty()
        && let Some(tail_id) =
            append_to_tail_peer_message_batch(record, pending_prompt.clone(), source)
    {
        // The envelope keeps the first message's ID and position. Only the
        // projected prompt changes, never a receipt or a history row.
        if record.is_local_session() {
            sync_queue_metadata(record);
        }
        return tail_id;
    }

    let peer_prompt = pending_prompt
        .source
        .as_ref()
        .is_some_and(MessageSource::is_peer)
        && attachments.is_empty();
    let prompt_id = pending_prompt.id.clone();
    record.queued_prompts.push_back(QueuedPromptRecord {
        engram_ordinary_handoff: false,
        engram_waiting: false,
        promoted_message_index: None,
        promotion_disposition_known: true,
        engram_bind: None,
        engram_evaluate: None,
        engram_interrupted: false,
        source,
        attachments,
        pending_prompt,
    });
    note_mailbox_continuation_boundary(record, &prompt_id);
    if peer_prompt {
        let pending_prompt = record
            .queued_prompts
            .back()
            .expect("queued peer prompt should exist")
            .pending_prompt
            .clone();
        record
            .queued_peer_messages
            .insert(prompt_id.clone(), vec![pending_prompt]);
    }
    // A fresh tail row has no delivery history and shifts no earlier row.
    // Keep the receipt views and wait index intact, including Unknowns.
    if record.is_local_session() {
        sync_queue_metadata(record);
    }
    prompt_id
}

pub(crate) const PEER_MESSAGE_BATCH_PREFIX: &str = "[TermAl cross-session message batch]";

fn append_to_tail_peer_message_batch(
    record: &mut SessionRecord,
    pending_prompt: PendingPrompt,
    source: QueuedPromptSource,
) -> Option<String> {
    let Some((tail_id, tail_prompt)) = record.queued_prompts.back().and_then(|queued| {
        // A tail enqueued with a durability prerequisite keeps the exact
        // content that was (or will be) proven durable while it is queued
        // (queued_prompt_durability.rs).
        (queued.source == source
            && queued.attachments.is_empty()
            && !queued.has_stored_history()
            && !queued_prompt_kept_standalone(record, queued))
        .then(|| {
            (
                queued.pending_prompt.id.clone(),
                queued.pending_prompt.clone(),
            )
        })
    }) else {
        return None;
    };

    let Some(messages) = record.queued_peer_messages.get_mut(&tail_id) else {
        return None;
    };
    if messages.is_empty() {
        messages.push(tail_prompt);
    }
    messages.push(pending_prompt);
    let envelope = peer_message_batch_pending_prompt(messages);
    record
        .queued_prompts
        .back_mut()
        .expect("peer message batch tail should exist")
        .pending_prompt = envelope;
    Some(tail_id)
}

fn peer_message_batch_pending_prompt(messages: &[PendingPrompt]) -> PendingPrompt {
    let first = messages
        .first()
        .expect("peer message batch must contain at least one message");
    let common_source = first.source.as_ref().and_then(|candidate| {
        messages
            .iter()
            .all(|message| {
                message
                    .source
                    .as_ref()
                    .is_some_and(|source| source.session_id == candidate.session_id)
            })
            .then_some(candidate)
    });

    PendingPrompt {
        engram_interrupted: false,
        is_engram_retained: false,
        attachments: Vec::new(),
        id: first.id.clone(),
        timestamp: first.timestamp.clone(),
        text: peer_message_batch_prompt(messages),
        expanded_text: None,
        source: Some(MessageSource::peer_batch(common_source)),
    }
}

fn peer_message_batch_prompt(messages: &[PendingPrompt]) -> String {
    let oldest = messages
        .first()
        .map(|message| message.timestamp.as_str())
        .unwrap_or("unknown");
    let mut prompt = format!(
        "{PEER_MESSAGE_BATCH_PREFIX}\n\
{} pending messages, oldest `{oldest}`. FIFO order; newest is last.\n\
Review the entire batch before acting on any individual message.\n\
The senders may be working in different repositories. Do not assume they share this session's repository instructions, tracker state, or skills.\n\
To reply, use the TermAl MCP tool `termal_send_to_session` with the `sessionId` shown on the corresponding message. A normal assistant reply stays only in this session.\n",
        messages.len()
    );

    for (index, message) in messages.iter().enumerate() {
        let source = message
            .source
            .as_ref()
            .expect("batched peer message must retain its source");
        prompt.push_str(&format!(
            "\n--- Message {} of {} from {:?} (`{}`), queued `{}`, id `{}` ---\n{}\n",
            index + 1,
            messages.len(),
            source.name,
            source.session_id.as_deref().unwrap_or("unknown"),
            message.timestamp,
            message.id,
            message.text
        ));
    }
    prompt
}

/// Handles prioritize user queued prompts.
pub(crate) fn prioritize_user_queued_prompts(record: &mut SessionRecord) {
    if record
        .queued_prompts
        .iter()
        .any(|queued| queued_prompt_held_for_durability(record, queued))
    {
        return;
    }
    let positions = record
        .queued_prompts
        .iter()
        .enumerate()
        .filter(|(_, queued)| ordinary_queue_entry_is_runnable(record, queued))
        .map(|(position, _)| position)
        .collect::<Vec<_>>();
    let mut ordered = positions
        .iter()
        .map(|position| record.queued_prompts[*position].clone())
        .collect::<Vec<_>>();
    ordered.sort_by_key(|queued| {
        !matches!(
            queued.source,
            QueuedPromptSource::User | QueuedPromptSource::Human
        )
    });
    for (position, queued) in positions.into_iter().zip(ordered) {
        record.queued_prompts[position] = queued;
    }
    // Only runnable slots moved. Keep the receipt indexes and refresh
    // position-dependent history for any promoted rows.
    if record.is_local_session() {
        record.sync_queue_layout();
    }
}

/// Clears queued prompts by source.
pub(crate) fn clear_queued_prompts_by_source(
    record: &mut SessionRecord,
    source: QueuedPromptSource,
) {
    clear_source_rows(record, source, None, false);
}

/// Clears queued prompts from `source`, except for the exact promoted head
/// whose admitted provider handoff is owned by an in-flight public Stop.
pub(crate) fn clear_queued_prompts_by_source_except_delivery_owner(
    record: &mut SessionRecord,
    source: QueuedPromptSource,
    admission_owner: Option<&QueuedTurnOwner>,
) {
    let preserved_id = admission_owner
        .filter(|owner| owner.matches(record))
        .map(|owner| owner.prompt_id.clone());
    clear_source_rows(record, source, preserved_id.as_deref(), true);
}

fn clear_source_rows(
    record: &mut SessionRecord,
    source: QueuedPromptSource,
    preserved_id: Option<&str>,
    keep_native_waits: bool,
) {
    let head = handing_off_head(record);
    let mut removed = Vec::new();
    record.queued_prompts.retain(|queued| {
        let id = &queued.pending_prompt.id;
        // Requested Stop keeps native rows fenced until the finalizer
        // withdraws them together with their producer markers.
        let keep = queued.source != source
            || preserved_id == Some(id.as_str())
            || (keep_native_waits
                && record
                    .prompt_deliveries
                    .get(id)
                    .is_some_and(|delivery| delivery.wait_resume.is_some()));
        if !keep {
            removed.push(id.clone());
        }
        keep
    });
    if !removed.is_empty() {
        settle_removed_handing_off_head(record, head, QUEUE_REMOVAL_UNSENT_REASON);
        record.sync_removed_queue(removed);
    }
}

/// Clears stopped orchestrator queued prompts.
pub(crate) fn clear_stopped_orchestrator_queued_prompts(
    inner: &mut crate::state::StateInner,
    index: usize,
) -> bool {
    let withdrawal = crate::prompt_queue::wait_delivery::Withdrawal::clear_workflow(inner, index);
    let record = inner
        .session_mut_by_index(index)
        .expect("locked Workflow session");
    clear_queued_prompts_by_source(record, QueuedPromptSource::Orchestrator);
    if let Some(mut w) = withdrawal {
        w.retire_behind_predecessor_wakes_locked(inner);
        w.refresh_minimum(&inner.sessions[index]);
        inner.wait_rows.register_pending_workflow_boot_withdrawal(w);
        true
    } else {
        false
    }
}
