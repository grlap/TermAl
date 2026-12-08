// Wire contract: the serde types of the HTTP API and the SSE stream. The
// module defines the JSON shape of the request and response envelopes and
// of the delta events. Most types use `#[serde(rename_all = "camelCase")]`,
// so Rust's snake_case fields appear in camelCase on the wire.
//
// This file is the module's parent. Every type lives in a child module, one
// per area; the parent re-exports what the rest of termal names and keeps
// the two serde helpers that several areas name in their attributes.
//
// Children:
// - errors: `ApiError`, `ApiErrorKind` and the HTTP error response.
// - agents: `Agent`, the Codex thread state and the agents' approval,
//   sandbox, effort and mode enums.
// - projects: `Project` and the create-project and pick-root payloads.
// - conversation_markers: markers with their requests and responses.
// - sessions: `Session`, its summary and status, the create and
//   update-settings requests, model options and the session responses.
// - interactions: `Author`, `CommandStatus`, `ChangeType`,
//   `ApprovalDecision` and the requests that answer an interaction.
// - delegations: delegation state, results and records.
// - acceptance_evaluation: the acceptance evaluation a delegation carries.
// - delegation_api: requests and responses of the delegation routes.
// - settings: Engram, app and remote settings payloads.
// - telegram: Telegram relay payloads.
// - files: file and directory payloads.
// - instructions: instruction search.
// - codex: the thread rollback request, Codex state, notices, rate limits
//   and MCP server status.
// - state: the error body, health, agent readiness and the state response.
// - prompts: prompt requests.
// - workspace: workspace layouts.
// - agent_commands: agent commands and resolving one.
// - delta: `DeltaEvent` and the queue delta it carries.
// - messages: the `Message` enum, the interaction request shapes that
//   travel with it, pending prompts and parallel-agent progress.
// - git: Git requests, responses and file status shapes.
// - terminal: terminal command requests, responses and stream events, the
//   SSE stream that carries them and the terminal limits.
// - project_digest: the project digest and the functions that build its
//   status and progress text.
//
// The last four were files in src/, named wire_*.rs.

use anyhow::Result;
use serde::Deserialize;

mod acceptance_evaluation;
mod agent_commands;
mod agents;
mod codex;
mod conversation_markers;
mod delegation_api;
mod delegations;
mod delta;
mod errors;
mod files;
mod git;
mod instructions;
mod interactions;
mod messages;
mod project_digest;
mod projects;
mod prompts;
mod sessions;
mod settings;
mod state;
mod telegram;
mod terminal;
mod workspace;

// What the rest of termal uses from the child modules.
pub(crate) use self::acceptance_evaluation::{
    AcceptanceEvaluationBlockingVerdict, AcceptanceEvaluationMode, AcceptanceEvaluationOpenWrite,
    AcceptanceEvaluationReceiptExtract, AcceptanceEvaluationSubmission,
    DelegationAcceptanceEvaluation,
};
pub(crate) use self::agent_commands::{
    AgentCommand, AgentCommandKind, AgentCommandResolveIntent, AgentCommandsResponse,
    ResolveAgentCommandRequest, ResolveAgentCommandResponse,
    ResolvedAgentCommandDelegationDefaults,
};
pub(crate) use self::agents::{
    Agent, ClaudeApprovalMode, ClaudeEffortLevel, CodexApprovalPolicy, CodexReasoningEffort,
    CodexSandboxMode, CodexThreadState, CursorMode, GeminiApprovalMode, KimiApprovalMode, KimiMode,
    OpenCodeApprovalMode,
};
pub(crate) use self::codex::{
    CODEX_NOTICE_CAP, CodexMcpServerStatus, CodexMcpServersResponse, CodexMcpToolSummary,
    CodexNotice, CodexNoticeKind, CodexNoticeLevel, CodexRateLimits, CodexState,
    CodexThreadRollbackRequest,
};
pub(crate) use self::conversation_markers::{
    ConversationMarker, ConversationMarkerAuthor, ConversationMarkerResponse,
    ConversationMarkersResponse, CreateConversationMarkerRequest, DeleteConversationMarkerResponse,
    UpdateConversationMarkerRequest,
};
pub(crate) use self::delegation_api::{
    CreateDelegationRequest, CreateDelegationWaitRequest, DelegationListResponse,
    DelegationResponse, DelegationResultOutputQuery, DelegationResultOutputResponse,
    DelegationResultResponse, DelegationResultSelection, DelegationStatusResponse,
    DelegationWaitConsumedReason, DelegationWaitResponse, FollowupDelegationRequest,
    RetainedReviewAttemptIdentity,
};
pub(crate) use self::delegations::{
    DelegationAttemptState, DelegationCommandResult, DelegationFinding, DelegationHold,
    DelegationHoldAction, DelegationHoldReason, DelegationMode, DelegationRecord, DelegationResult,
    DelegationResultSummary, DelegationReviewMailboxResult, DelegationStateSummary,
    DelegationStatus, DelegationSummary, DelegationTurnDelivery, DelegationTurnDeliveryState,
    DelegationWaitMode, DelegationWaitRecord, DelegationWritePolicy,
    SubmitDelegationReviewResultRequest, public_delegation_status,
};
pub(crate) use self::delta::{DeltaEvent, SessionQueueDelta};
pub(crate) use self::errors::{ApiError, ApiErrorKind, DurabilityPendingOperation};
pub(crate) use self::files::{
    DirectoryEntry, DirectoryResponse, FileQuery, FileResponse, FileSystemEntryKind,
    WriteFileRequest,
};
pub(crate) use self::git::{
    GitCommitRequest, GitCommitResponse, GitDiffChangeType, GitDiffDocumentContent,
    GitDiffDocumentSide, GitDiffDocumentSideSource, GitDiffRequest, GitDiffResponse,
    GitDiffSection, GitFileAction, GitFileActionRequest, GitRepoActionRequest,
    GitRepoActionResponse, GitStatusFile, GitStatusResponse, GitSubmoduleCheckout,
    GitSubmoduleFiles, GitSubmoduleStatus,
};
pub(crate) use self::instructions::{
    InstructionDocumentInternal, InstructionDocumentKind, InstructionPathStep, InstructionRelation,
    InstructionRootPath, InstructionSearchGraph, InstructionSearchMatch, InstructionSearchQuery,
    InstructionSearchResponse,
};
pub(crate) use self::interactions::{
    ApprovalDecision, ApprovalRequest, Author, ChangeType, CodexAppRequestSubmissionRequest,
    CommandStatus, McpElicitationSubmissionRequest, UserInputSubmissionRequest,
};
pub(crate) use self::messages::{
    InteractionRequestState, MailboxMessageSource, McpElicitationAction, McpElicitationRequestMode,
    McpElicitationRequestPayload, Message, MessageImageAttachment, MessageSource,
    ParallelAgentProgress, ParallelAgentSource, ParallelAgentStatus, PendingPrompt,
    UserInputQuestion, UserInputQuestionOption, parallel_agents_preview_text,
};
pub(crate) use self::project_digest::{
    PROJECT_DIGESTS_ENABLED, ProjectActionId, ProjectApprovalTarget, ProjectDigestInputs,
    ProjectDigestResponse, ProjectDigestSession, ProjectDigestSummary, active_project_status_text,
    build_project_deep_link, find_latest_project_pending_approval,
    find_latest_project_pending_nonapproval_interaction, latest_project_progress_summary,
    normalize_project_text, project_digest_session_from_record, select_project_done_summary,
};
pub(crate) use self::projects::{
    CreateProjectRequest, CreateProjectResponse, PickProjectRootResponse, Project,
    serialize_client_projects_with_engram_status,
};
pub(crate) use self::prompts::{
    ExplicitPromptOrigin, HumanPromptSelection, ResumeQueueRequest, SendMessageAttachmentRequest,
    SendMessageRequest, SendMessageRouteRequest,
};
pub(crate) use self::sessions::{
    CreateSessionRequest, CreateSessionResponse, Session, SessionHistoryResponse,
    SessionLiveActivity, SessionModelOption, SessionModelServiceTier, SessionResponse,
    SessionStatus, StateSessionSummary, UpdateSessionSettingsRequest,
    apply_mirrored_delegation_child_ids, mirrored_delegation_child_ids,
};
pub(crate) use self::settings::{
    RemoteActionResponse, RemoteRegisterRequest, UpdateAppSettingsRequest,
    UpdateEngramHostSettingsRequest, UpdateProjectEngramSettingsRequest,
    VerifyProjectEngramSettingsResponse,
};
pub(crate) use self::state::{
    AgentReadiness, AgentReadinessStatus, ErrorResponse, HealthResponse, RemoteTransportStatus,
    StateResponse,
};
pub(crate) use self::telegram::{
    TelegramLifecycle, TelegramStatusResponse, TelegramTestRequest, TelegramTestResponse,
    TelegramUiConfig, UpdateTelegramConfigRequest, telegram_ui_config_is_default,
};
pub(crate) use self::terminal::{
    REMOTE_TERMINAL_COMMAND_TIMEOUT, TERMINAL_COMMAND_CANCEL_POLL_INTERVAL,
    TERMINAL_COMMAND_MAX_CHARS, TERMINAL_OUTPUT_MAX_BYTES, TERMINAL_OUTPUT_READER_JOIN_TIMEOUT,
    TERMINAL_REMOTE_SSE_PENDING_MAX_BYTES, TERMINAL_STREAM_EVENT_QUEUE_CAPACITY,
    TERMINAL_WORKDIR_MAX_CHARS, TerminalCommandRequest, TerminalCommandResponse,
    TerminalCommandSseStream, TerminalCommandStreamEvent, TerminalCommandStreamSender,
    TerminalOutputStream, TerminalOutputStreamPayload, TerminalStreamCancelGuard,
    TerminalStreamErrorPayload,
};
pub(crate) use self::workspace::{
    PatchWorkspaceLabelRequest, PutWorkspaceLayoutRequest, WorkspaceLayoutDocument,
    WorkspaceLayoutResponse, WorkspaceLayoutSummary, WorkspaceLayoutsResponse,
};

// The test tree reaches the children's items through the crate root.
#[cfg(test)]
pub(crate) use self::{
    acceptance_evaluation::*, conversation_markers::*, delegations::*, messages::*,
    project_digest::*, state::*, workspace::*,
};

fn deserialize_nullable_marker_field<'de, D, T>(
    deserializer: D,
) -> Result<Option<Option<T>>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: serde::Deserialize<'de>,
{
    <Option<T> as serde::Deserialize>::deserialize(deserializer).map(Some)
}

fn deserialize_nonempty_server_instance_id<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = String::deserialize(deserializer)?;
    if value.trim().is_empty() {
        return Err(serde::de::Error::custom(
            "serverInstanceId must be a non-empty string",
        ));
    }
    Ok(value)
}
