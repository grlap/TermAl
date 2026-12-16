// The SSE delta events: `DeltaEvent` and the queue delta it carries. Does
// not own the types its variants carry. New file, split from wire.rs.

use crate::orchestrators::OrchestratorInstance;
use crate::session_waits::SessionWaitView;
use crate::test_run::TestRunSummary;
use crate::test_run::{
    TestRunActivitiesSnapshot, TestRunCardSnapshot, TestRunOverviewSnapshot,
    TestRunWaitConsumedReason, TestRunWaitRecord,
};
use crate::wire::codex::CodexState;
use crate::wire::conversation_markers::ConversationMarker;
use crate::wire::delegation_api::DelegationWaitConsumedReason;
use crate::wire::delegations::{
    DelegationHold, DelegationResultSummary, DelegationStatus, DelegationSummary,
    DelegationWaitRecord,
};
use crate::wire::interactions::CommandStatus;
use crate::wire::messages::{Message, ParallelAgentProgress, PendingPrompt};
use crate::wire::sessions::{
    SessionStatus, StateSessionSummary, apply_mirrored_delegation_child_ids,
};
use serde::{Deserialize, Serialize};

/// Defines the delta event variants.
#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SessionQueueDelta {
    pub(crate) pending_prompts: Vec<PendingPrompt>,
    pub(crate) queue_paused: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) queue_projection_hash: Option<String>,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub(crate) enum DeltaEvent {
    SessionCreated {
        revision: u64,
        #[serde(rename = "sessionId")]
        session_id: String,
        session: StateSessionSummary,
    },
    MessageCreated {
        #[serde(
            rename = "sessionSeq",
            default,
            skip_serializing_if = "Option::is_none"
        )]
        session_seq: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        body_seq_epoch: Option<String>,
        revision: u64,
        #[serde(rename = "sessionId")]
        session_id: String,
        #[serde(rename = "messageId")]
        message_id: String,
        #[serde(rename = "messageIndex")]
        message_index: usize,
        #[serde(rename = "messageCount")]
        message_count: u32,
        message: Message,
        preview: String,
        status: SessionStatus,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_queue: Option<SessionQueueDelta>,
        #[serde(
            rename = "sessionMutationStamp",
            default,
            skip_serializing_if = "Option::is_none"
        )]
        session_mutation_stamp: Option<u64>,
    },
    MessageUpdated {
        #[serde(
            rename = "sessionSeq",
            default,
            skip_serializing_if = "Option::is_none"
        )]
        session_seq: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        body_seq_epoch: Option<String>,
        revision: u64,
        #[serde(rename = "sessionId")]
        session_id: String,
        #[serde(rename = "messageId")]
        message_id: String,
        #[serde(rename = "messageIndex")]
        message_index: usize,
        #[serde(rename = "messageCount")]
        message_count: u32,
        message: Message,
        preview: String,
        status: SessionStatus,
        #[serde(
            rename = "sessionMutationStamp",
            default,
            skip_serializing_if = "Option::is_none"
        )]
        session_mutation_stamp: Option<u64>,
    },
    TextDelta {
        #[serde(
            rename = "sessionSeq",
            default,
            skip_serializing_if = "Option::is_none"
        )]
        session_seq: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        body_seq_epoch: Option<String>,
        revision: u64,
        #[serde(rename = "sessionId")]
        session_id: String,
        #[serde(rename = "messageId")]
        message_id: String,
        #[serde(rename = "messageIndex")]
        message_index: usize,
        #[serde(rename = "messageCount")]
        message_count: u32,
        #[serde(rename = "textStartByte")]
        text_start_byte: usize,
        delta: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        preview: Option<String>,
        #[serde(
            rename = "sessionMutationStamp",
            default,
            skip_serializing_if = "Option::is_none"
        )]
        session_mutation_stamp: Option<u64>,
    },
    TextReplace {
        #[serde(
            rename = "sessionSeq",
            default,
            skip_serializing_if = "Option::is_none"
        )]
        session_seq: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        body_seq_epoch: Option<String>,
        revision: u64,
        #[serde(rename = "sessionId")]
        session_id: String,
        #[serde(rename = "messageId")]
        message_id: String,
        #[serde(rename = "messageIndex")]
        message_index: usize,
        #[serde(rename = "messageCount")]
        message_count: u32,
        text: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        preview: Option<String>,
        #[serde(
            rename = "sessionMutationStamp",
            default,
            skip_serializing_if = "Option::is_none"
        )]
        session_mutation_stamp: Option<u64>,
    },
    CommandUpdate {
        #[serde(
            rename = "sessionSeq",
            default,
            skip_serializing_if = "Option::is_none"
        )]
        session_seq: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        body_seq_epoch: Option<String>,
        revision: u64,
        #[serde(rename = "sessionId")]
        session_id: String,
        #[serde(rename = "messageId")]
        message_id: String,
        #[serde(rename = "messageIndex")]
        message_index: usize,
        #[serde(rename = "messageCount")]
        message_count: u32,
        command: String,
        #[serde(rename = "commandLanguage", skip_serializing_if = "Option::is_none")]
        command_language: Option<String>,
        output: String,
        #[serde(rename = "outputLanguage", skip_serializing_if = "Option::is_none")]
        output_language: Option<String>,
        status: CommandStatus,
        preview: String,
        #[serde(
            rename = "sessionMutationStamp",
            default,
            skip_serializing_if = "Option::is_none"
        )]
        session_mutation_stamp: Option<u64>,
    },
    ParallelAgentsUpdate {
        #[serde(
            rename = "sessionSeq",
            default,
            skip_serializing_if = "Option::is_none"
        )]
        session_seq: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        body_seq_epoch: Option<String>,
        revision: u64,
        #[serde(rename = "sessionId")]
        session_id: String,
        #[serde(rename = "messageId")]
        message_id: String,
        #[serde(rename = "messageIndex")]
        message_index: usize,
        #[serde(rename = "messageCount")]
        message_count: u32,
        agents: Vec<ParallelAgentProgress>,
        preview: String,
        #[serde(
            rename = "sessionMutationStamp",
            default,
            skip_serializing_if = "Option::is_none"
        )]
        session_mutation_stamp: Option<u64>,
    },
    /// A test-run card updated in place from the index. `run` replaces the
    /// snapshot whole; the message's other fields never change.
    TestRunCardUpdated {
        #[serde(
            rename = "sessionSeq",
            default,
            skip_serializing_if = "Option::is_none"
        )]
        session_seq: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        body_seq_epoch: Option<String>,
        revision: u64,
        session_id: String,
        message_id: String,
        message_index: usize,
        message_count: u32,
        preview: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_mutation_stamp: Option<u64>,
        run: TestRunCardSnapshot,
    },
    ConversationMarkerCreated {
        revision: u64,
        session_id: String,
        marker: ConversationMarker,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_mutation_stamp: Option<u64>,
    },
    ConversationMarkerUpdated {
        revision: u64,
        session_id: String,
        marker: ConversationMarker,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_mutation_stamp: Option<u64>,
    },
    ConversationMarkerDeleted {
        revision: u64,
        session_id: String,
        marker_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_mutation_stamp: Option<u64>,
    },
    /// Process-global Codex runtime metadata. This event intentionally carries
    /// the full, currently-small CodexState snapshot (rate limits plus capped
    /// notices) so clients replace the whole subsystem atomically instead of
    /// merging partial patches. Split this into narrower delta variants before
    /// adding independently-changing fields or payloads larger than runtime
    /// chrome.
    CodexUpdated { revision: u64, codex: CodexState },
    OrchestratorsUpdated {
        revision: u64,
        orchestrators: Vec<OrchestratorInstance>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        sessions: Vec<StateSessionSummary>,
    },
    DelegationCreated {
        revision: u64,
        delegation: DelegationSummary,
    },
    DelegationWaitCreated {
        revision: u64,
        #[serde(default)]
        server_instance_id: String,
        wait: DelegationWaitRecord,
    },
    DelegationWaitConsumed {
        revision: u64,
        #[serde(default)]
        server_instance_id: String,
        wait_id: String,
        parent_session_id: String,
        reason: DelegationWaitConsumedReason,
    },
    DelegationWaitResumeDispatchFailed {
        revision: u64,
        parent_session_id: String,
        error: String,
    },
    DelegationUpdated {
        revision: u64,
        delegation_id: String,
        status: DelegationStatus,
        updated_at: String,
        /// The hold while `status` is `held`; null otherwise, so a client
        /// clears a hold it showed. Sent on every update, never omitted.
        #[serde(default)]
        hold: Option<DelegationHold>,
    },
    DelegationCompleted {
        revision: u64,
        delegation_id: String,
        result: DelegationResultSummary,
        completed_at: String,
    },
    DelegationFailed {
        revision: u64,
        delegation_id: String,
        result: DelegationResultSummary,
        failed_at: String,
    },
    DelegationCanceled {
        revision: u64,
        delegation_id: String,
        canceled_at: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    /// A test run's summary or detail changed, or the run is new.
    TestRunChanged { revision: u64, run: TestRunSummary },
    /// A test run left the index.
    TestRunRemoved { revision: u64, run_id: String },
    /// Public run updates invalidate on-demand views without accumulating
    /// run summaries in every client. Activity is a complete replacement of
    /// running-session counters; absent sessions have zero activity.
    TestRunsInvalidated {
        revision: u64,
        server_instance_id: String,
        overview: TestRunOverviewSnapshot,
        activity: TestRunActivitiesSnapshot,
        #[cfg(test)]
        #[serde(skip)]
        internal: Option<Box<DeltaEvent>>,
    },
    /// A run wait was registered (`test_run/waits.rs`).
    TestRunWaitCreated {
        revision: u64,
        #[serde(default)]
        server_instance_id: String,
        wait: TestRunWaitRecord,
    },
    /// A run wait left the pending set.
    TestRunWaitConsumed {
        revision: u64,
        #[serde(default)]
        server_instance_id: String,
        wait_id: String,
        session_id: String,
        reason: TestRunWaitConsumedReason,
    },
    /// A resume queued by a run wait could not be dispatched.
    TestRunWaitResumeDispatchFailed {
        revision: u64,
        session_id: String,
        error: String,
        /// The server instance that failed to dispatch. The UI can then keep
        /// a failure a restarted server sends before its first snapshot.
        /// Defaults to empty when decoding a remote on an older build that
        /// omits it, so remote delta decoding does not fail.
        #[serde(default)]
        server_instance_id: String,
    },
    /// Derived full replacement of one session's pending wait views. Ordered
    /// by `seq` within `server_instance_id` rather than global `revision`.
    SessionWaitsUpdated {
        revision: u64,
        #[serde(default)]
        server_instance_id: String,
        seq: u64,
        session_id: String,
        waits: Vec<SessionWaitView>,
    },
}

impl DeltaEvent {
    pub(crate) fn session_summaries(&self) -> &[StateSessionSummary] {
        match self {
            Self::SessionCreated { session, .. } => std::slice::from_ref(session),
            Self::OrchestratorsUpdated { sessions, .. } => sessions,
            _ => &[],
        }
    }

    pub(crate) fn restore_mirror_classification(&mut self, ids: &[String]) {
        let sessions = match self {
            Self::SessionCreated { session, .. } => std::slice::from_mut(session),
            Self::OrchestratorsUpdated { sessions, .. } => sessions,
            _ => return,
        };
        apply_mirrored_delegation_child_ids(sessions, ids);
    }

    pub(crate) fn revision(&self) -> u64 {
        match self {
            Self::SessionCreated { revision, .. }
            | Self::MessageCreated { revision, .. }
            | Self::MessageUpdated { revision, .. }
            | Self::TextDelta { revision, .. }
            | Self::TextReplace { revision, .. }
            | Self::CommandUpdate { revision, .. }
            | Self::ParallelAgentsUpdate { revision, .. }
            | Self::TestRunCardUpdated { revision, .. }
            | Self::ConversationMarkerCreated { revision, .. }
            | Self::ConversationMarkerUpdated { revision, .. }
            | Self::ConversationMarkerDeleted { revision, .. }
            | Self::CodexUpdated { revision, .. }
            | Self::OrchestratorsUpdated { revision, .. }
            | Self::DelegationCreated { revision, .. }
            | Self::DelegationWaitCreated { revision, .. }
            | Self::DelegationWaitConsumed { revision, .. }
            | Self::DelegationWaitResumeDispatchFailed { revision, .. }
            | Self::DelegationUpdated { revision, .. }
            | Self::DelegationCompleted { revision, .. }
            | Self::DelegationFailed { revision, .. }
            | Self::DelegationCanceled { revision, .. }
            | Self::TestRunChanged { revision, .. }
            | Self::TestRunRemoved { revision, .. }
            | Self::TestRunsInvalidated { revision, .. }
            | Self::TestRunWaitCreated { revision, .. }
            | Self::TestRunWaitConsumed { revision, .. }
            | Self::TestRunWaitResumeDispatchFailed { revision, .. }
            | Self::SessionWaitsUpdated { revision, .. } => *revision,
        }
    }
}
