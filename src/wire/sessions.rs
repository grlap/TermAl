// Sessions on the wire: `Session`, its state summary with the mirrored
// delegation child ids, live activity and status, the create and
// update-settings requests, model options, and the session, history and
// create responses. Does not own the agent mode enums a session carries
// (agents.rs) or the prompt requests (prompts.rs). New file, split from
// wire.rs.

use crate::MessageSequence;
use crate::gemini::GeminiReasoning;
use crate::orchestrators::is_false;
use crate::prompt_delivery::{PromptDeliveryView, ProviderHandoffHistoryView, ProviderHandoffView};
use crate::test_run_transport_projection::SessionTestRunActivitySnapshot;
use crate::wire::agents::{
    Agent, ClaudeApprovalMode, ClaudeEffortLevel, CodexApprovalPolicy, CodexReasoningEffort,
    CodexSandboxMode, CodexThreadState, CursorMode, GeminiApprovalMode, KimiApprovalMode, KimiMode,
    OpenCodeApprovalMode,
};
use crate::wire::conversation_markers::ConversationMarker;
use crate::wire::deserialize_nonempty_server_instance_id;
use crate::wire::interactions::CommandStatus;
use crate::wire_messages::{Message, PendingPrompt};
use serde::{Deserialize, Serialize};

/// Represents session.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Session {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) body_seq: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) body_seq_epoch: Option<String>,
    /// Requested Kimi thinking value; None leaves the CLI's current choice alone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) kimi_effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) kimi_current_effort: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) kimi_effort_options: Vec<SessionModelOption>,
    #[serde(default, skip_serializing_if = "GeminiReasoning::is_empty")]
    pub(crate) gemini_reasoning: GeminiReasoning,
    /// TermAl's Kimi permission policy; None reads as `ask`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) kimi_approval_mode: Option<KimiApprovalMode>,
    /// Kimi's own mode for this session; None reads as `default`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) kimi_mode: Option<KimiMode>,
    /// The mode Kimi last reported, for display only; never `kimi_mode`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) kimi_current_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) opencode_approval_mode: Option<OpenCodeApprovalMode>,
    pub(crate) id: String,
    pub(crate) name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) role: Option<String>,
    pub(crate) emoji: String,
    pub(crate) agent: Agent,
    pub(crate) workdir: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) project_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) remote_id: Option<String>,
    pub(crate) model: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) model_options: Vec<SessionModelOption>,
    pub(crate) approval_policy: Option<CodexApprovalPolicy>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) reasoning_effort: Option<CodexReasoningEffort>,
    /// Session-scoped Codex Fast-mode authority. The app-server represents
    /// this as the active model's catalog-advertised Fast service-tier id.
    #[serde(default, skip_serializing_if = "is_false")]
    pub(crate) codex_fast_mode: bool,
    pub(crate) sandbox_mode: Option<CodexSandboxMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) cursor_mode: Option<CursorMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) claude_effort: Option<ClaudeEffortLevel>,
    pub(crate) claude_approval_mode: Option<ClaudeApprovalMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) gemini_approval_mode: Option<GeminiApprovalMode>,
    /// Persisted OpenCode model selection. `auto` means the agent owns the
    /// effective model, while any explicit provider/model id is reapplied
    /// after session new/resume/load before the next prompt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) opencode_model: Option<String>,
    /// Persisted OpenCode model-variant authority (`auto` or an explicit
    /// model-specific ACP `effort` value). None leaves the consumer on Auto;
    /// loading persisted state must not rewrite it into an explicit selection.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) opencode_effort: Option<String>,
    /// Effective live OpenCode reasoning variant reported by ACP.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) opencode_current_effort: Option<String>,
    /// Dynamic model-specific OpenCode reasoning variants reported by ACP.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) opencode_effort_options: Vec<SessionModelOption>,
    /// Persisted OpenCode primary-agent selection (`auto` or a live dynamic
    /// mode value).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) opencode_mode: Option<String>,
    /// Effective live OpenCode primary agent reported by ACP configOptions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) opencode_current_mode: Option<String>,
    /// Dynamic OpenCode primary-agent options reported by ACP.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) opencode_mode_options: Vec<SessionModelOption>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) external_session_id: Option<String>,
    #[serde(default)]
    pub(crate) agent_commands_revision: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) codex_thread_state: Option<CodexThreadState>,
    /// Explicit current-turn state. UI activity must not depend on which
    /// bounded transcript page happens to be resident.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) live_activity: Option<SessionLiveActivity>,
    pub(crate) status: SessionStatus,
    pub(crate) preview: String,
    pub(crate) messages: MessageSequence,
    /// Recent user-authored prompts, ordered oldest to newest.
    ///
    /// This is deliberately independent of the bounded transcript window so
    /// composer Up/Down history remains available after summary-only state
    /// loads and targeted tail hydration.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) prompt_history: Vec<String>,
    /// True only when a metadata projection intentionally omits prompt history.
    /// Targeted/full projections leave this false, so an omitted empty array is
    /// distinguishable from redaction on both local and remote clients.
    #[serde(default, skip_serializing_if = "is_false")]
    pub(crate) prompt_history_redacted: bool,
    #[serde(default = "session_messages_loaded_default", rename = "messagesLoaded")]
    pub(crate) messages_loaded: bool,
    #[serde(default, rename = "messageCount")]
    pub(crate) message_count: u32,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) markers: Vec<ConversationMarker>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) pending_prompts: Vec<PendingPrompt>,
    /// Delivery receipts of the session's receipted prompts, oldest first:
    /// pending, handing-off, accepted, rejected or ambiguous
    /// (`prompt_delivery.rs`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) prompt_deliveries: Vec<PromptDeliveryView>,
    /// Actual provider-channel enqueues observed by this host process.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) provider_handoffs: Vec<ProviderHandoffView>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) provider_handoff_history: Option<ProviderHandoffHistoryView>,
    /// True while queued prompts are parked behind the explicit-resume latch:
    /// a user Stop (or a failed stop persistence) keeps user and mailbox
    /// prompts durable but refuses to auto-dispatch them until the user sends
    /// a new prompt or resumes the queue. Always serialized so the UI can
    /// distinguish "paused, waiting for the user" from "about to start".
    #[serde(default)]
    pub(crate) queue_paused: bool,
    #[serde(default)]
    pub(crate) provider_capacity_waiting: bool,
    /// True while an actual pending deletion retains observation records.
    #[serde(default, skip_serializing_if = "is_false")]
    pub(crate) source_tracking_recovery: bool,
    /// Opaque identity/disposition fingerprint for the authoritative queued
    /// prompt projection. Broad summaries carry this without prompt bodies so
    /// clients can target hydration only when the queue actually changed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) queue_projection_hash: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) session_mutation_stamp: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) parent_delegation_id: Option<String>,
    /// Session-list classification of a remote proxy. An older cached row
    /// stays visible until its owner supplies a child marker.
    #[serde(default, skip_serializing_if = "is_false")]
    pub(crate) mirrored_delegation_child: bool,
}
impl Session {
    pub(crate) fn clone_without_messages(&self) -> Self {
        Self {
            body_seq: self.body_seq.clone(),
            body_seq_epoch: self.body_seq_epoch.clone(),
            kimi_effort: self.kimi_effort.clone(),
            kimi_current_effort: self.kimi_current_effort.clone(),
            kimi_effort_options: self.kimi_effort_options.clone(),
            gemini_reasoning: self.gemini_reasoning.clone(),
            kimi_approval_mode: self.kimi_approval_mode.clone(),
            kimi_mode: self.kimi_mode.clone(),
            kimi_current_mode: self.kimi_current_mode.clone(),
            opencode_approval_mode: self.opencode_approval_mode.clone(),
            id: self.id.clone(),
            name: self.name.clone(),
            role: self.role.clone(),
            emoji: self.emoji.clone(),
            agent: self.agent.clone(),
            workdir: self.workdir.clone(),
            project_id: self.project_id.clone(),
            remote_id: self.remote_id.clone(),
            model: self.model.clone(),
            model_options: self.model_options.clone(),
            approval_policy: self.approval_policy.clone(),
            reasoning_effort: self.reasoning_effort.clone(),
            codex_fast_mode: self.codex_fast_mode.clone(),
            sandbox_mode: self.sandbox_mode.clone(),
            cursor_mode: self.cursor_mode.clone(),
            claude_effort: self.claude_effort.clone(),
            claude_approval_mode: self.claude_approval_mode.clone(),
            gemini_approval_mode: self.gemini_approval_mode.clone(),
            opencode_model: self.opencode_model.clone(),
            opencode_effort: self.opencode_effort.clone(),
            opencode_current_effort: self.opencode_current_effort.clone(),
            opencode_effort_options: self.opencode_effort_options.clone(),
            opencode_mode: self.opencode_mode.clone(),
            opencode_current_mode: self.opencode_current_mode.clone(),
            opencode_mode_options: self.opencode_mode_options.clone(),
            external_session_id: self.external_session_id.clone(),
            agent_commands_revision: self.agent_commands_revision.clone(),
            codex_thread_state: self.codex_thread_state.clone(),
            live_activity: self.live_activity.clone(),
            status: self.status.clone(),
            preview: self.preview.clone(),
            messages: MessageSequence::default(),
            prompt_history: self.prompt_history.clone(),
            prompt_history_redacted: self.prompt_history_redacted.clone(),
            messages_loaded: self.messages_loaded.clone(),
            message_count: self.message_count.clone(),
            markers: self.markers.clone(),
            pending_prompts: self.pending_prompts.clone(),
            prompt_deliveries: self.prompt_deliveries.clone(),
            provider_handoffs: self.provider_handoffs.clone(),
            provider_handoff_history: self.provider_handoff_history.clone(),
            queue_paused: self.queue_paused.clone(),
            provider_capacity_waiting: self.provider_capacity_waiting.clone(),
            source_tracking_recovery: self.source_tracking_recovery.clone(),
            queue_projection_hash: self.queue_projection_hash.clone(),
            session_mutation_stamp: self.session_mutation_stamp.clone(),
            parent_delegation_id: self.parent_delegation_id.clone(),
            mirrored_delegation_child: self.mirrored_delegation_child,
        }
    }
}

/// Transcript-free session metadata carried by broad state snapshots and
/// summary lifecycle deltas. Full messages, prompt history, and queued prompt
/// bodies are available only through targeted session endpoints.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct StateSessionSummary {
    #[serde(
        default,
        skip_serializing_if = "SessionTestRunActivitySnapshot::is_empty"
    )]
    pub(crate) test_run_activity: SessionTestRunActivitySnapshot,
    /// Display/routing hint only; every domain operation validates its binding.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) mailbox_participant_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) body_seq: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) body_seq_epoch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) kimi_effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) kimi_current_effort: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) kimi_effort_options: Vec<SessionModelOption>,
    #[serde(default, skip_serializing_if = "GeminiReasoning::is_empty")]
    pub(crate) gemini_reasoning: GeminiReasoning,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) kimi_approval_mode: Option<KimiApprovalMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) kimi_mode: Option<KimiMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) kimi_current_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) opencode_approval_mode: Option<OpenCodeApprovalMode>,
    pub(crate) id: String,
    pub(crate) name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) role: Option<String>,
    pub(crate) emoji: String,
    pub(crate) agent: Agent,
    pub(crate) workdir: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) project_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) remote_id: Option<String>,
    pub(crate) model: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) model_options: Vec<SessionModelOption>,
    pub(crate) approval_policy: Option<CodexApprovalPolicy>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) reasoning_effort: Option<CodexReasoningEffort>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub(crate) codex_fast_mode: bool,
    pub(crate) sandbox_mode: Option<CodexSandboxMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) cursor_mode: Option<CursorMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) claude_effort: Option<ClaudeEffortLevel>,
    pub(crate) claude_approval_mode: Option<ClaudeApprovalMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) gemini_approval_mode: Option<GeminiApprovalMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) opencode_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) opencode_effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) opencode_current_effort: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) opencode_effort_options: Vec<SessionModelOption>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) opencode_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) opencode_current_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) opencode_mode_options: Vec<SessionModelOption>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) external_session_id: Option<String>,
    #[serde(default)]
    pub(crate) agent_commands_revision: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) codex_thread_state: Option<CodexThreadState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) live_activity: Option<SessionLiveActivity>,
    pub(crate) status: SessionStatus,
    pub(crate) preview: String,
    #[serde(rename = "messageCount")]
    pub(crate) message_count: u32,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) markers: Vec<ConversationMarker>,
    pub(crate) queue_paused: bool,
    #[serde(default)]
    pub(crate) provider_capacity_waiting: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub(crate) source_tracking_recovery: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) queue_projection_hash: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) session_mutation_stamp: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) parent_delegation_id: Option<String>,
    // Older peers strictly decode this row. Send mirror classification in
    // the enclosing state response or event instead.
    #[serde(skip)]
    pub(crate) mirrored_delegation_child: bool,
}

impl StateSessionSummary {
    pub(crate) fn is_delegation_child_for_mirror(&self) -> bool {
        self.mirrored_delegation_child || self.parent_delegation_id.is_some()
    }
}

pub(crate) fn mirrored_delegation_child_ids<'a>(
    sessions: impl IntoIterator<Item = &'a StateSessionSummary>,
) -> impl Iterator<Item = &'a str> {
    sessions
        .into_iter()
        .filter(|session| session.mirrored_delegation_child)
        .map(|session| session.id.as_str())
}

pub(crate) fn apply_mirrored_delegation_child_ids(
    sessions: &mut [StateSessionSummary],
    ids: &[String],
) {
    if !ids.is_empty() {
        let ids = ids
            .iter()
            .map(String::as_str)
            .collect::<std::collections::BTreeSet<_>>();
        for session in sessions {
            session.mirrored_delegation_child = ids.contains(session.id.as_str());
        }
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SessionLiveActivity {
    pub(crate) prompt: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) command: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) command_status: Option<CommandStatus>,
}

fn session_messages_loaded_default() -> bool {
    true
}

/// Enumerates session states.
#[allow(dead_code)]
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum SessionStatus {
    Active,
    Idle,
    Approval,
    Stopping,
    Error,
}

/// Represents the create session request payload.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CreateSessionRequest {
    pub(crate) gemini_inherited_effort: Option<String>,
    pub(crate) gemini_requested_effort: Option<String>,
    #[serde(default)]
    pub(crate) kimi_approval_mode: Option<KimiApprovalMode>,
    #[serde(default)]
    pub(crate) kimi_mode: Option<KimiMode>,
    pub(crate) opencode_approval_mode: Option<OpenCodeApprovalMode>,
    pub(crate) agent: Option<Agent>,
    pub(crate) name: Option<String>,
    pub(crate) workdir: Option<String>,
    pub(crate) project_id: Option<String>,
    pub(crate) model: Option<String>,
    pub(crate) approval_policy: Option<CodexApprovalPolicy>,
    pub(crate) reasoning_effort: Option<CodexReasoningEffort>,
    pub(crate) sandbox_mode: Option<CodexSandboxMode>,
    pub(crate) cursor_mode: Option<CursorMode>,
    pub(crate) claude_approval_mode: Option<ClaudeApprovalMode>,
    pub(crate) claude_effort: Option<ClaudeEffortLevel>,
    pub(crate) gemini_approval_mode: Option<GeminiApprovalMode>,
}

/// Deserializes a JSON field that distinguishes omitted (`None`) from explicit
/// `null` (`Some(None)`) or a string value (`Some(Some(value))`).
fn deserialize_optional_nullable_string<'de, D>(
    deserializer: D,
) -> std::result::Result<Option<Option<String>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Option::<String>::deserialize(deserializer).map(Some)
}

/// Represents the update session settings request payload.
#[derive(Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct UpdateSessionSettingsRequest {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) gemini_effort: Option<String>,
    pub(crate) kimi_effort: Option<String>,
    #[serde(default)]
    pub(crate) kimi_approval_mode: Option<KimiApprovalMode>,
    #[serde(default)]
    pub(crate) kimi_mode: Option<KimiMode>,
    pub(crate) opencode_approval_mode: Option<OpenCodeApprovalMode>,
    pub(crate) name: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_optional_nullable_string"
    )]
    pub(crate) role: Option<Option<String>>,
    pub(crate) model: Option<String>,
    pub(crate) approval_policy: Option<CodexApprovalPolicy>,
    pub(crate) reasoning_effort: Option<CodexReasoningEffort>,
    pub(crate) codex_fast_mode: Option<bool>,
    pub(crate) sandbox_mode: Option<CodexSandboxMode>,
    pub(crate) cursor_mode: Option<CursorMode>,
    pub(crate) claude_approval_mode: Option<ClaudeApprovalMode>,
    pub(crate) claude_effort: Option<ClaudeEffortLevel>,
    pub(crate) gemini_approval_mode: Option<GeminiApprovalMode>,
    pub(crate) opencode_effort: Option<String>,
    pub(crate) opencode_mode: Option<String>,
}

/// Represents a model-specific Codex service tier advertised by `model/list`.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SessionModelServiceTier {
    pub(crate) id: String,
    pub(crate) label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) description: Option<String>,
}

/// Represents session model option.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SessionModelOption {
    pub(crate) label: String,
    pub(crate) value: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) description: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) badges: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) supported_claude_effort_levels: Vec<ClaudeEffortLevel>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) default_reasoning_effort: Option<CodexReasoningEffort>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) supported_reasoning_efforts: Vec<CodexReasoningEffort>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) service_tiers: Vec<SessionModelServiceTier>,
}

impl SessionModelOption {
    /// Builds the plain response value.
    #[cfg(test)]
    pub(crate) fn plain(label: impl Into<String>, value: impl Into<String>) -> Self {
        Self {
            label: label.into(),
            value: value.into(),
            description: None,
            badges: Vec::new(),
            supported_claude_effort_levels: Vec::new(),
            default_reasoning_effort: None,
            supported_reasoning_efforts: Vec::new(),
            service_tiers: Vec::new(),
        }
    }
}

/// Represents one bounded session-tail response payload.
#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SessionResponse {
    pub(crate) revision: u64,
    pub(crate) session: Session,
    /// See `StateResponse::server_instance_id` — same semantics. The
    /// frontend's `adoptFetchedSession` uses a mismatch against the
    /// last-seen id to accept a revision downgrade after a server
    /// restart. Without this field, a session hydration in flight
    /// across a restart could be silently rejected by the monotonic
    /// revision guard until the safety-net pollers re-fetch.
    #[serde(deserialize_with = "deserialize_nonempty_server_instance_id")]
    pub(crate) server_instance_id: String,
}

/// One bounded, ascending transcript page.
///
/// `next_before` is the first message id in `messages` when older history
/// remains. Supplying it as the next request's exclusive `before` cursor walks
/// toward the beginning without relying on mutation-prone array indexes.
#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SessionHistoryResponse {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) body_seq: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) body_seq_epoch: Option<String>,
    pub(crate) messages: Vec<Message>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) next_before: Option<String>,
    pub(crate) has_more: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) next_after: Option<String>,
    #[serde(default)]
    pub(crate) has_newer: bool,
    #[serde(default)]
    pub(crate) message_start_index: usize,
    pub(crate) message_count: u32,
    pub(crate) revision: u64,
    pub(crate) session_mutation_stamp: u64,
    #[serde(deserialize_with = "deserialize_nonempty_server_instance_id")]
    pub(crate) server_instance_id: String,
}

/// Represents the create session response payload.
#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CreateSessionResponse {
    pub(crate) session_id: String,
    pub(crate) session: Session,
    pub(crate) revision: u64,
    /// See `StateResponse::server_instance_id` — same semantics. The
    /// frontend's `adoptCreatedSessionResponse` uses a mismatch
    /// against the last-seen id to accept a revision downgrade after
    /// a server restart, which is the common case for this response
    /// (POST sent from a stale browser tab against a freshly started
    /// server).
    #[serde(deserialize_with = "deserialize_nonempty_server_instance_id")]
    pub(crate) server_instance_id: String,
}
