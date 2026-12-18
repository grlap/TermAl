/*
Agent runtime adapters
                    +----------------------+
session dispatch -->| runtime spawn/attach |
                    +----------+-----------+
                               |
          +--------------------+--------------------+
          |                    |                    |
          v                    v                    v
   Claude stdio         shared Codex         ACP stdio
   per session          app-server           per session
                        shared by all        Cursor / Gemini
                        Codex sessions
Each adapter translates agent-native protocol events into recorder callbacks so
the rest of the backend can work with one message model.
*/

pub(crate) mod process_tree;

use crate::acceptance::EngramNamedRootContinuation;
use crate::acp::AcpConfigRefreshReply;
use crate::claude::{ClaudeHookResponse, ClaudeRetryTicket, EngramObservationProvenance};
use crate::codex::{
    CodexLaunchCalls, CodexLauncherOutput, CodexLauncherTurn, CodexReviewerMcpScope,
    DeferredCodexTerminal, SharedCodexTerminalIdentity, SharedCodexTurnStartedWatchdogConfig,
    spawn_shared_codex_completed_turn_cleanup_worker,
};
use crate::engram::host_adapter::EngramControlWorkBinding;
use crate::engram::source::EngramOpeningPrompt;
use crate::engram::turn_checks::ENGRAM_RUNNING_COMMAND_LIMIT;
use crate::federation::executor::FederationExecutorHandoffIdentity;
use crate::gemini::{GeminiDefaultReset, GeminiEffortSetter, GeminiObservedModels};
use crate::kimi::KimiReadOnlyObservations;
use crate::prompt_queue::CodexPromptReceipt;
use crate::session::RuntimeToken;
use crate::state::AppState;
use crate::turns::summarize_error;
use crate::wire::{
    Agent, ApiError, ApprovalDecision, CodexApprovalPolicy, CodexReasoningEffort, CodexSandboxMode,
    CursorMode, GeminiApprovalMode, McpElicitationRequestPayload, MessageImageAttachment,
    SessionModelOption, SessionModelServiceTier, UserInputQuestion,
};
use anyhow::{Context, Result, anyhow};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

/// Deterministic, session-stable jitter percentage in `75..=125`.
///
/// Peers released by the same saturation event dephase because their session
/// ids hash to different schedules, while one session's schedule remains exact
/// and testable.
pub(crate) fn session_stable_retry_jitter_percent(
    session_id: &str,
    completed_attempts: u32,
) -> u32 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in session_id.bytes().chain(completed_attempts.to_le_bytes()) {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    75 + u32::try_from(hash % 51).expect("modulo 51 fits in u32")
}

/// Exponential retry delay after the Nth failed attempt, scaled by the
/// session's deterministic jitter percentage.
pub(crate) fn session_stable_retry_delay(
    base_delay: Duration,
    session_id: &str,
    completed_attempts: u32,
) -> Duration {
    let base = base_delay * 2u32.saturating_pow(completed_attempts.saturating_sub(1));
    base * session_stable_retry_jitter_percent(session_id, completed_attempts) / 100
}

/// Represents a Codex runtime command.
#[derive(Clone)]
pub(crate) enum CodexRuntimeCommand {
    Prompt {
        session_id: String,
        command: CodexPromptCommand,
    },
    /// Internal: config/read resolved the effective instructions for a new
    /// Engram-enabled thread. The original setup slot still owns the prompt.
    StartThreadAfterConfig {
        session_id: String,
        request_id: String,
        params: Value,
    },
    /// Internal: a resume that waited for another load of its thread to
    /// settle. The writer decides again what that resume must send.
    ContinueThreadSetup {
        session_id: String,
        request_id: String,
        params: Value,
    },
    /// Internal: the archive that unloads a thread before a configuration
    /// reload is over. The original setup slot still owns the prompt, unless
    /// a stop took it; the thread is restored either way.
    UnarchiveThreadForReload {
        session_id: String,
        request_id: String,
        archive: CodexThreadArchiveOutcome,
        resume_params: Value,
        load: Arc<SharedCodexThreadLoad>,
    },
    /// Internal: the thread is restored after its reload; the writer sends
    /// the resume that loads it with its configuration.
    ResumeThreadAfterReload {
        session_id: String,
        request_id: String,
        resume_params: Value,
        load: Arc<SharedCodexThreadLoad>,
    },
    /// Internal: a reload that is over left `thread_id` announced archived.
    /// The writer restores it unless another load of the thread has begun.
    RestoreThreadAfterReload { thread_id: String },
    /// A definitive lost-rollout reply; the writer revalidates the setup and
    /// starts fresh without dropping the pending user prompt.
    RecoverLostThread {
        session_id: String,
        request_id: String,
        thread_id: String,
        detail: String,
    },
    /// Internal: sent by the thread-setup waiter after extracting the thread id
    /// from a `thread/start` or `thread/resume` response. The writer thread
    /// picks this up and fires the `turn/start` request.
    StartTurnAfterSetup {
        session_id: String,
        thread_id: String,
        command: CodexPromptCommand,
    },
    ReviewerMcpReady {
        scope: CodexReviewerMcpScope,
        command: CodexPromptCommand,
        watchdog: Option<SharedCodexTurnStartedWatchdogConfig>,
    },
    JsonRpcRequest {
        method: String,
        params: Value,
        timeout: Duration,
        // Preserve definitive server replies versus uncompleted local waits.
        response_tx: Sender<std::result::Result<Value, CodexResponseError>>,
        /// Set by the caller when it stops waiting for the reply. The writer
        /// drops a request that has not been written by then instead of
        /// sending it after its failure was reported.
        caller_gave_up: Arc<AtomicBool>,
    },
    JsonRpcResponse {
        response: CodexJsonRpcResponseCommand,
    },
    /// Fire-and-forget JSON-RPC notification (no response expected).
    JsonRpcNotification { method: String },
    InterruptTurn {
        response_tx: Sender<std::result::Result<(), String>>,
        thread_id: String,
        turn_id: String,
    },
    RefreshModelList {
        response_tx: Sender<std::result::Result<Vec<SessionModelOption>, String>>,
    },
    /// Internal: sent by the waiter once the app-server has exited and that
    /// exit has been reported. The writer ends without writing, so it cannot
    /// block on a pipe a surviving descendant still holds open.
    ServerExited,
    /// Internal: sent by the model-list waiter to fetch the next page.
    RefreshModelListPage {
        cursor: String,
        accumulated: Vec<SessionModelOption>,
        page_count: usize,
        response_tx: Sender<std::result::Result<Vec<SessionModelOption>, String>>,
    },
}

/// Represents a Codex prompt command.
#[derive(Clone)]
pub(crate) struct CodexPromptCommand {
    pub(crate) active_turn_generation: u64,
    pub(crate) approval_policy: CodexApprovalPolicy,
    pub(crate) attachments: Vec<PromptImageAttachment>,
    pub(crate) cwd: String,
    pub(crate) model: String,
    pub(crate) prompt: String,
    pub(crate) reasoning_effort: CodexReasoningEffort,
    pub(crate) service_tier: Option<String>,
    pub(crate) resume_thread_id: Option<String>,
    pub(crate) sandbox_mode: CodexSandboxMode,
    /// The receipted attempt this command carries, set at its promotion;
    /// `None` only for a prompt that was never receipted
    /// (prompt_delivery.rs).
    pub(crate) delivery_receipt: Option<CodexPromptReceipt>,
}

/// Finds Fast in the active model's advertised service tiers.
pub(crate) fn codex_fast_service_tier<'a>(
    model: &str,
    options: &'a [SessionModelOption],
) -> Option<&'a SessionModelServiceTier> {
    codex_model_option(model, options).and_then(|option| {
        option.service_tiers.iter().find(|tier| {
            tier.label.eq_ignore_ascii_case("fast")
                || tier.id.eq_ignore_ascii_case("priority")
                || tier.id.eq_ignore_ascii_case("fast")
        })
    })
}

/// The retry must keep Fast enabled; only an explicit user choice selects Standard.
pub(crate) fn unresolved_codex_fast_error(model: &str) -> anyhow::Error {
    anyhow!(
        "Codex Fast is enabled, but the current model catalog does not advertise a Fast service tier for '{model}'. Retry after refreshing the model catalog, or use /fast or settings to select Standard"
    )
}

pub(crate) fn codex_model_supports_fast(model: &str, model_options: &[SessionModelOption]) -> bool {
    codex_fast_service_tier(model, model_options).is_some()
}

pub(crate) fn codex_fast_service_tier_value(
    model: &str,
    model_options: &[SessionModelOption],
    fast_mode: bool,
) -> Result<Option<String>> {
    if !fast_mode {
        return Ok(None);
    }
    codex_fast_service_tier(model, model_options)
        .map(|tier| Some(tier.id.clone()))
        .ok_or_else(|| unresolved_codex_fast_error(model))
}

/// Represents a Codex JSON RPC response command.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum CodexJsonRpcResponsePayload {
    Result(Value),
    Error { code: i64, message: String },
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct CodexJsonRpcResponseCommand {
    pub(crate) request_id: Value,
    pub(crate) payload: CodexJsonRpcResponsePayload,
}

pub(crate) const JSON_RPC_VERSION: &str = "2.0";

#[derive(Serialize)]
struct JsonRpcNotificationMessage<'a> {
    jsonrpc: &'static str,
    method: &'a str,
}

#[derive(Serialize)]
struct JsonRpcRequestMessage<'a> {
    jsonrpc: &'static str,
    id: Value,
    method: &'a str,
    params: Value,
}

#[derive(Serialize)]
struct JsonRpcResultResponseMessage {
    jsonrpc: &'static str,
    id: Value,
    result: Value,
}

#[derive(Serialize)]
struct JsonRpcErrorObject {
    code: i64,
    message: String,
}

#[derive(Serialize)]
struct JsonRpcErrorResponseMessage {
    jsonrpc: &'static str,
    id: Value,
    error: JsonRpcErrorObject,
}

/// Tracks an in-flight Codex JSON-RPC request.
pub(crate) struct PendingCodexJsonRpcRequest {
    pub(crate) request_id: String,
    pub(crate) response_rx: mpsc::Receiver<std::result::Result<Value, CodexResponseError>>,
}

/// Enumerates Codex approval kinds.
#[derive(Clone)]
pub(crate) enum CodexApprovalKind {
    CommandExecution,
    FileChange,
    Permissions { requested_permissions: Value },
}

/// Represents Codex pending approval.
#[derive(Clone)]
pub(crate) struct CodexPendingApproval {
    pub(crate) kind: CodexApprovalKind,
    pub(crate) request_id: Value,
}

/// Represents Codex pending user input.
#[derive(Clone)]
pub(crate) struct CodexPendingUserInput {
    pub(crate) questions: Vec<UserInputQuestion>,
    pub(crate) request_id: Value,
}

/// Represents Codex pending MCP elicitation.
#[derive(Clone)]
pub(crate) struct CodexPendingMcpElicitation {
    pub(crate) request: McpElicitationRequestPayload,
    pub(crate) request_id: Value,
}

/// Represents the Codex pending app request payload.
#[derive(Clone)]
pub(crate) struct CodexPendingAppRequest {
    pub(crate) request_id: Value,
}

/// Represents a Claude prompt command.
#[derive(Clone)]
pub(crate) struct ClaudePromptCommand {
    pub(crate) attachments: Vec<PromptImageAttachment>,
    /// Identifies the exact accepted turn whose prompt may be replayed.
    /// Delayed retry commands carry this value so they cannot replay a newer
    /// turn that reached the same persistent runtime in the meantime.
    pub(crate) replay_generation: String,
    pub(crate) text: String,
    /// The session turn generation this prompt was dispatched under: a
    /// `result` of the turn this prompt opens finalizes that generation only
    /// (`claude/turn_ownership.rs`).
    pub(crate) turn_generation: u64,
}

/// Represents a Claude runtime command.
#[derive(Clone)]
pub(crate) enum ClaudeRuntimeCommand {
    Prompt(ClaudePromptCommand),
    /// Internal: replays the last accepted prompt after a transient Claude API
    /// rejection. The writer owns the saved prompt so the retry cannot drift
    /// from the exact text and attachments originally dispatched. `ticket`
    /// names the prompt, its turn generation and the attempt the retry
    /// writes; the writer writes it only while it is still the retry pending
    /// (`claude/frame_router.rs`).
    RetryLastPrompt {
        ticket: ClaudeRetryTicket,
        retry_detail: String,
    },
    PermissionResponse(ClaudePermissionDecision),
    /// The answer to a hook callback (`claude/compact_hook.rs`).
    HookResponse(ClaudeHookResponse),
    SetModel(String),
    SetPermissionMode(String),
}

/// Represents prompt image attachment.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) struct PromptImageAttachment {
    pub(crate) data: String,
    pub(crate) metadata: MessageImageAttachment,
}

/// Represents Claude pending approval.
#[derive(Clone)]
pub(crate) struct ClaudePendingApproval {
    pub(crate) permission_mode_for_session: Option<String>,
    pub(crate) request_id: String,
    pub(crate) tool_input: Value,
}

/// Represents an AskUserQuestion permission request waiting for structured
/// answers.
#[derive(Clone)]
pub(crate) struct ClaudePendingUserInput {
    pub(crate) input: Value,
    pub(crate) questions: Vec<UserInputQuestion>,
    pub(crate) request_id: String,
}

/// Enumerates Claude permission decisions.
#[derive(Clone)]
pub(crate) enum ClaudePermissionDecision {
    Allow {
        request_id: String,
        updated_input: Value,
    },
    Deny {
        request_id: String,
        message: String,
    },
}

/// Enumerates Claude control request actions.
pub(crate) enum ClaudeControlRequestAction {
    QueueApproval {
        title: String,
        command: String,
        detail: String,
        approval: ClaudePendingApproval,
    },
    QueueUserInput {
        title: String,
        detail: String,
        questions: Vec<UserInputQuestion>,
        request: ClaudePendingUserInput,
    },
    /// Self-resolves an unattended AskUserQuestion: records a resolved
    /// (`Declined`, non-declinable) transcript card with the parsed
    /// questions — no pending claim, nothing waits for the browser — and
    /// denies the permission request after recording the audit card.
    RecordSelfResolvedQuestion {
        title: String,
        detail: String,
        questions: Vec<UserInputQuestion>,
        response: ClaudePermissionDecision,
    },
    /// Records a protocol diagnostic before denying an unattended malformed
    /// question. There are no parsed questions to put on an audit card, but
    /// the transcript must still explain why TermAl answered automatically.
    RecordSelfResolvedQuestionError {
        detail: String,
        response: ClaudePermissionDecision,
    },
    Respond(ClaudePermissionDecision),
}

/// Represents a ACP runtime command.
pub(crate) enum AcpRuntimeCommand {
    Prompt(AcpPromptCommand),
    JsonRpcMessage(Value),
    Cancel,
    RefreshSessionConfig {
        command: AcpPromptCommand,
        response_tx: AcpConfigRefreshReply,
    },
    ApplyOpenCodeConfig {
        selections: OpenCodeConfigSelections,
        execution_deadline: std::time::Instant,
        started_tx: Sender<()>,
        proceed_rx: mpsc::Receiver<()>,
        response_tx: Sender<std::result::Result<(), String>>,
    },
    ReconcileOpenCodeConfig {
        config_result: Value,
    },
}

/// Holds ACP launch options.
#[derive(Clone, Copy, Default)]
pub(crate) struct AcpLaunchOptions {
    pub(crate) gemini_approval_mode: Option<GeminiApprovalMode>,
}

/// Represents a ACP prompt command.
#[derive(Clone)]
pub(crate) struct AcpPromptCommand {
    pub(crate) cwd: String,
    pub(crate) cursor_mode: Option<CursorMode>,
    pub(crate) model: String,
    pub(crate) opencode_effort: Option<String>,
    pub(crate) opencode_mode: Option<String>,
    pub(crate) prompt: String,
    pub(crate) resume_session_id: Option<String>,
}

/// Names the three independently optional OpenCode authority changes so
/// model, effort, and mode cannot be transposed at call sites.
#[derive(Clone, Default)]
pub(crate) struct OpenCodeConfigSelections {
    pub(crate) model: Option<String>,
    pub(crate) effort: Option<String>,
    pub(crate) mode: Option<String>,
}

/// Carries one authoritative OpenCode option-list update from ACP.
#[derive(Clone)]
pub(crate) struct OpenCodeConfigOptionUpdate {
    pub(crate) selection: String,
    pub(crate) current: Option<String>,
    pub(crate) options: Vec<SessionModelOption>,
}

/// Groups the independently optional config lists advertised in one ACP
/// handshake/update payload.
#[derive(Clone, Default)]
pub(crate) struct OpenCodeConfigUpdate {
    pub(crate) model: Option<OpenCodeConfigOptionUpdate>,
    pub(crate) effort: Option<OpenCodeConfigOptionUpdate>,
    pub(crate) mode: Option<OpenCodeConfigOptionUpdate>,
    pub(crate) notices: Vec<String>,
}

/// Bounded OpenCode config facts delivered directly from the ACP reader to the
/// serialized writer while a model-dependent update is waiting. Raw agent JSON
/// never enters runtime state; option extraction applies the normal ingress
/// bounds before this value is constructed.
#[derive(Clone, Default)]
pub(crate) struct OpenCodeConfigNotification {
    pub(crate) model: Option<String>,
    pub(crate) effort: Option<(Option<String>, Vec<SessionModelOption>)>,
    pub(crate) mode: Option<(Option<String>, Vec<SessionModelOption>)>,
}

/// Snapshots the OpenCode authority and live option state at writer execution.
#[derive(Clone)]
pub(crate) struct OpenCodeConfigSnapshot {
    pub(crate) model_selection: String,
    pub(crate) effective_model: String,
    pub(crate) model_options: Vec<SessionModelOption>,
    pub(crate) effort_selection: String,
    pub(crate) current_effort: Option<String>,
    pub(crate) effort_options: Vec<SessionModelOption>,
    pub(crate) mode_selection: String,
    pub(crate) current_mode: Option<String>,
    pub(crate) mode_options: Vec<SessionModelOption>,
}

/// Represents ACP pending approval.
#[derive(Clone)]
pub(crate) struct AcpPendingApproval {
    pub(crate) question: Option<UserInputQuestion>,
    pub(crate) allow_once_option_id: Option<String>,
    pub(crate) allow_always_option_id: Option<String>,
    pub(crate) reject_option_id: Option<String>,
    pub(crate) request_id: Value,
}

impl AcpPendingApproval {
    /// Returns only the user decisions represented by this request's exact
    /// protocol options. The UI uses this to avoid offering actions that the
    /// fail-closed backend cannot honor.
    pub(crate) fn supported_decisions(&self) -> Vec<ApprovalDecision> {
        let mut decisions = Vec::new();
        if self.allow_once_option_id.is_some() {
            decisions.push(ApprovalDecision::Accepted);
        }
        if self.allow_always_option_id.is_some() {
            decisions.push(ApprovalDecision::AcceptedForSession);
        }
        if self.reject_option_id.is_some() {
            decisions.push(ApprovalDecision::Rejected);
        }
        decisions
    }
}

/// Tracks ACP runtime state.
///
/// Shape mirrors the ACP handshake contract documented in `src/acp/mod.rs`:
/// - `capabilities` is `None` until the `initialize` handshake completes,
///   then carries the typed capability bundle learned from the response.
///   Future capability fields (model list shape, tool rules, etc.) land
///   inside `AcpCapabilities` rather than growing this struct flat.
/// - `current_session_id` is `None` during spawn / initialize /
///   authenticate phases, then carries the ACP conversation id after
///   `session/new` or `session/load` succeeds.
/// - `is_loading_history` is true only during an in-flight `session/load`
///   call. Outside that window it must be false.
#[derive(Default)]
pub(crate) struct AcpRuntimeState {
    // Set by the serialized prompt writer before the request is flushed.
    // Reader events retain this owner rather than borrowing a successor's.
    pub(crate) observation_turn_generation: Option<u64>,
    /// Open only between admission of a Gemini prompt and its response.
    pub(crate) gemini_prompt_active: bool,
    /// Writer-owned: set only after the first host-guided prompt is flushed.
    /// Process-local; external-session resume skips teaching independently.
    pub(crate) host_guidance_sent: bool,
    /// Writer-owned: true from the moment Kimi acknowledged Default mode for
    /// the current prompt until that prompt settles. The read-only gate's
    /// mode guard acts only inside this window, so a mode Kimi reports during
    /// session setup, before TermAl sets Default, never fails a child.
    pub(crate) kimi_mode_gate_armed: bool,
    pub(crate) capabilities: Option<AcpCapabilities>,
    pub(crate) current_session_id: Option<String>,
    pub(crate) is_loading_history: bool,
    pub(crate) gemini_config: Option<Value>,
    pub(crate) gemini_rejected_efforts: HashSet<String>,
    pub(crate) gemini_default_reset: GeminiDefaultReset,
    // Local to the bound conversation. A known explicit override cannot
    // become the provider default merely because no reset is advertised.
    pub(crate) gemini_model_override_applied: bool,
    pub(crate) gemini_model_only_discovery_complete: bool,
    pub(crate) gemini_config_generation: u64,
    pub(crate) gemini_pending_effort: Option<GeminiEffortSetter>,
    pub(crate) gemini_refresh_active: bool,
    pub(crate) gemini_config_notification_tx: Option<mpsc::SyncSender<()>>,
    /// Recent OpenCode authority/config snapshots reconciled from unsolicited
    /// updates. A bounded history breaks both exact duplicate and alternating
    /// A/B/A notification cycles without permanently suppressing a later
    /// legitimate selection after the window rolls forward.
    pub(crate) opencode_reconcile_fingerprints: VecDeque<Value>,
    /// The serialized writer installs one subscriber while a model change is
    /// awaiting model-specific effort/mode lists. The ACP reader signals it
    /// before queuing reconciliation, avoiding both writer deadlock and polling.
    pub(crate) opencode_config_notification_tx: Option<Sender<OpenCodeConfigNotification>>,
}

/// Capability bundle learned from the `initialize` response. `None`
/// inside `AcpRuntimeState.capabilities` means "initialize has not
/// completed yet"; once present, the contract is "the value inside is
/// authoritative for this runtime's lifetime".
#[derive(Clone, Default)]
pub(crate) struct AcpCapabilities {
    /// Only `Some(true)` from ACP v1 initialize permits `session/load`.
    /// An omitted flag is unsupported, not permission to probe.
    pub(crate) supports_session_load: Option<bool>,
    /// `Some(true)` means the agent explicitly advertised ACP
    /// `session/resume`, which restores a session without replaying its
    /// transcript. An omitted or malformed capability is unsupported.
    pub(crate) supports_session_resume: Option<bool>,
}

impl AcpCapabilities {
    /// Returns whether initialize explicitly advertised `session/load`.
    pub(crate) fn session_load_supported(&self) -> bool {
        self.supports_session_load == Some(true)
    }

    /// Returns whether the runtime explicitly advertised `session/resume`.
    pub(crate) fn session_resume_supported(&self) -> bool {
        self.supports_session_resume == Some(true)
    }
}

/// Tracks ACP turn state.
#[derive(Default)]
pub(crate) struct AcpTurnState {
    pub(crate) current_agent_message_id: Option<String>,
    pub(crate) thinking_buffer: String,
    /// Gemini streams the executed command and its exit in separate frames.
    pub(crate) gemini_call_origin: EngramObservationProvenance,
    pub(crate) gemini_calls: HashMap<String, GeminiToolInput>,
    /// ACP frames identify a conversation and a call, but not a prompt.
    /// Keep only retired IDs across prompts on this conversation's reader.
    pub(crate) gemini_call_conversation: Option<String>,
    pub(crate) gemini_finished_calls: HashSet<String>,
    /// Kimi tool calls observed by the reader, for the read-only gate.
    pub(crate) kimi_read_only: KimiReadOnlyObservations,
    /// Observation origin for Kimi's skipped pending tool-call placeholders.
    pub(crate) kimi_placeholder_origin: EngramObservationProvenance,
    /// Kimi `tool_call` (`status: "pending"`) IDs skipped before first runnable
    /// dispatch on the current observation origin, bounded by
    /// `ENGRAM_RUNNING_COMMAND_LIMIT`.
    pub(crate) kimi_pending_placeholders: VecDeque<String>,
    #[cfg(test)]
    pub(crate) before_cursor_permission_fallback: Option<fn(&AppState, &str)>,
}

impl AcpTurnState {
    pub(crate) fn retire_gemini_calls(&mut self) {
        // Interrupted invocations must not reopen on a replayed create either.
        self.gemini_finished_calls
            .extend(self.gemini_calls.drain().map(|(key, _)| key));
    }

    pub(crate) fn reset_kimi_pending_placeholders_if_origin_changed(
        &mut self,
        origin: &EngramObservationProvenance,
    ) {
        if self.kimi_placeholder_origin != *origin {
            self.kimi_pending_placeholders.clear();
            self.kimi_placeholder_origin = origin.clone();
        }
    }

    pub(crate) fn note_kimi_pending_placeholder(placeholders: &mut VecDeque<String>, key: &str) {
        if key.trim().is_empty() {
            return;
        }
        placeholders.retain(|existing| existing != key);
        placeholders.push_back(key.to_owned());
        while placeholders.len() > ENGRAM_RUNNING_COMMAND_LIMIT {
            placeholders.pop_front();
        }
    }

    pub(crate) fn take_kimi_pending_placeholder(
        placeholders: &mut VecDeque<String>,
        key: &str,
    ) -> bool {
        let Some(pos) = placeholders.iter().position(|existing| existing == key) else {
            return false;
        };
        placeholders.remove(pos);
        true
    }

    pub(crate) fn clear_kimi_pending_placeholder(placeholders: &mut VecDeque<String>, key: &str) {
        placeholders.retain(|existing| existing != key);
    }

    pub(crate) fn clear_kimi_pending_placeholders(&mut self) {
        self.kimi_pending_placeholders.clear();
    }
}

#[derive(Default)]
pub(crate) struct GeminiToolInput {
    pub(crate) command: Option<String>,
    pub(crate) cwd: Option<String>,
    pub(crate) conflicted: bool,
}

/// Holds turn configuration.
#[derive(Clone)]
pub(crate) struct TurnConfig {
    pub(crate) codex_approval_policy: Option<CodexApprovalPolicy>,
    pub(crate) codex_reasoning_effort: Option<CodexReasoningEffort>,
    pub(crate) codex_fast_mode: bool,
    pub(crate) codex_sandbox_mode: Option<CodexSandboxMode>,
    pub(crate) agent: Agent,
    pub(crate) cwd: String,
    pub(crate) model: String,
    pub(crate) prompt: String,
    pub(crate) external_session_id: Option<String>,
}

/// Durable mailbox notification metadata that must not be marked delivered
/// until the runtime command channel accepts the turn.
#[derive(Clone, Debug)]
pub(crate) struct MailboxNotificationDelivery {
    pub(crate) mailbox_id: String,
    pub(crate) session_id: String,
    pub(crate) through_sequence: u64,
    pub(crate) typed_test_request: bool,
}

/// Defines the turn dispatch variants.
pub(crate) enum TurnDispatch {
    PersistentClaude {
        human_prompt_id: Option<String>,
        federation_handoff: Option<FederationExecutorHandoffIdentity>,
        active_turn_generation: u64,
        opening_prompt: Option<EngramOpeningPrompt>,
        command: ClaudePromptCommand,
        mailbox_notification: Option<MailboxNotificationDelivery>,
        runtime_token: RuntimeToken,
        sender: Sender<ClaudeRuntimeCommand>,
        session_id: String,
    },
    PersistentCodex {
        human_prompt_id: Option<String>,
        federation_handoff: Option<FederationExecutorHandoffIdentity>,
        active_turn_generation: u64,
        opening_prompt: Option<EngramOpeningPrompt>,
        command: CodexPromptCommand,
        service_tier: Result<Option<String>>,
        mailbox_notification: Option<MailboxNotificationDelivery>,
        runtime_token: RuntimeToken,
        sender: Sender<CodexRuntimeCommand>,
        session_id: String,
    },
    PersistentAcp {
        human_prompt_id: Option<String>,
        federation_handoff: Option<FederationExecutorHandoffIdentity>,
        active_turn_generation: u64,
        opening_prompt: Option<EngramOpeningPrompt>,
        command: AcpPromptCommand,
        mailbox_notification: Option<MailboxNotificationDelivery>,
        runtime_token: RuntimeToken,
        sender: Sender<AcpRuntimeCommand>,
        session_id: String,
        turn_lifecycle: AcpTurnLifecycle,
    },
}

impl TurnDispatch {
    pub(crate) fn engram_opening_prompt_mut(
        &mut self,
    ) -> (&mut String, &mut Option<EngramOpeningPrompt>) {
        match self {
            Self::PersistentClaude {
                command,
                opening_prompt,
                ..
            } => (&mut command.text, opening_prompt),
            Self::PersistentCodex {
                command,
                opening_prompt,
                ..
            } => (&mut command.prompt, opening_prompt),
            Self::PersistentAcp {
                command,
                opening_prompt,
                ..
            } => (&mut command.prompt, opening_prompt),
        }
    }

    fn engram_opening_prompt(&self) -> Option<&EngramOpeningPrompt> {
        match self {
            Self::PersistentClaude { opening_prompt, .. }
            | Self::PersistentCodex { opening_prompt, .. }
            | Self::PersistentAcp { opening_prompt, .. } => opening_prompt.as_ref(),
        }
    }

    pub(crate) fn named_root_continuation(
        &self,
    ) -> Option<(
        &EngramNamedRootContinuation,
        Option<&EngramControlWorkBinding>,
    )> {
        self.engram_opening_prompt()?
            .named_root_continuation
            .as_ref()
            .map(|(continuation, binding)| (continuation, binding.as_ref()))
    }

    pub(crate) fn resumed_pause_epoch(&self) -> Option<u64> {
        self.engram_opening_prompt()?.resume_pause_epoch
    }

    pub(crate) fn set_named_root_continuation(
        &mut self,
        continuation: EngramNamedRootContinuation,
        binding: Option<EngramControlWorkBinding>,
        resume_pause_epoch: Option<u64>,
    ) {
        let (prompt, slot) = self.engram_opening_prompt_mut();
        let opening = slot.get_or_insert_with(|| EngramOpeningPrompt {
            base: prompt.clone(),
            named_root_continuation: None,
            resume_pause_epoch: None,
        });
        opening.named_root_continuation = Some((continuation, binding));
        opening.resume_pause_epoch = resume_pause_epoch;
    }

    pub(crate) fn human_prompt_id(&self) -> Option<&str> {
        match self {
            Self::PersistentClaude {
                human_prompt_id, ..
            }
            | Self::PersistentCodex {
                human_prompt_id, ..
            }
            | Self::PersistentAcp {
                human_prompt_id, ..
            } => human_prompt_id.as_deref(),
        }
    }

    pub(crate) fn set_human_prompt_id(&mut self, prompt_id: String) {
        match self {
            Self::PersistentClaude {
                human_prompt_id, ..
            }
            | Self::PersistentCodex {
                human_prompt_id, ..
            }
            | Self::PersistentAcp {
                human_prompt_id, ..
            } => *human_prompt_id = Some(prompt_id),
        }
    }

    pub(crate) fn federation_handoff(&self) -> Option<&FederationExecutorHandoffIdentity> {
        match self {
            Self::PersistentClaude {
                federation_handoff, ..
            }
            | Self::PersistentCodex {
                federation_handoff, ..
            }
            | Self::PersistentAcp {
                federation_handoff, ..
            } => federation_handoff.as_ref(),
        }
    }

    pub(crate) fn set_federation_handoff(&mut self, identity: FederationExecutorHandoffIdentity) {
        match self {
            Self::PersistentClaude {
                federation_handoff, ..
            }
            | Self::PersistentCodex {
                federation_handoff, ..
            }
            | Self::PersistentAcp {
                federation_handoff, ..
            } => *federation_handoff = Some(identity),
        }
    }

    pub(crate) fn session_id(&self) -> &str {
        match self {
            Self::PersistentClaude { session_id, .. }
            | Self::PersistentCodex { session_id, .. }
            | Self::PersistentAcp { session_id, .. } => session_id,
        }
    }

    pub(crate) fn active_turn_generation(&self) -> u64 {
        match self {
            Self::PersistentClaude {
                active_turn_generation,
                ..
            }
            | Self::PersistentCodex {
                active_turn_generation,
                ..
            }
            | Self::PersistentAcp {
                active_turn_generation,
                ..
            } => *active_turn_generation,
        }
    }

    pub(crate) fn runtime_token(&self) -> &RuntimeToken {
        match self {
            Self::PersistentClaude { runtime_token, .. }
            | Self::PersistentCodex { runtime_token, .. }
            | Self::PersistentAcp { runtime_token, .. } => runtime_token,
        }
    }

    pub(crate) fn mailbox_notification(&self) -> Option<&MailboxNotificationDelivery> {
        match self {
            Self::PersistentClaude {
                mailbox_notification,
                ..
            }
            | Self::PersistentCodex {
                mailbox_notification,
                ..
            }
            | Self::PersistentAcp {
                mailbox_notification,
                ..
            } => mailbox_notification.as_ref(),
        }
    }
}

/// Defines the dispatch turn result variants.
pub(crate) enum DispatchTurnResult {
    Dispatched(TurnDispatch),
    /// The submitted prompt remained queued while a pre-existing queue head
    /// was dispatched to recover an otherwise-idle queue.
    DispatchedAfterQueue(TurnDispatch),
    Queued,
}

pub(crate) type CodexPendingRequestMap =
    Arc<Mutex<HashMap<String, Sender<std::result::Result<Value, CodexResponseError>>>>>;
pub(crate) type AcpPendingRequestMap = Arc<Mutex<HashMap<String, AcpPendingResponder>>>;
pub(crate) type AcpTurnLifecycle = Arc<(Mutex<bool>, Condvar)>;

pub(crate) struct AcpPendingResponder {
    pub(crate) is_prompt: bool,
    pub(crate) sender: Sender<std::result::Result<Value, AcpResponseError>>,
    pub(crate) gemini_config_reply: Option<GeminiConfigReply>,
}

pub(crate) enum GeminiConfigReply {
    NewSession,
    Continuation {
        external_id: String,
        models: GeminiObservedModels,
    },
    ModelReset(String),
    Setter(String),
}

#[derive(Debug)]
pub(crate) enum AcpConfigRefreshError {
    Deferred,
    Failed(String),
}

/// Represents the pending ACP JSON RPC request payload.
pub(crate) struct PendingAcpJsonRpcRequest {
    pub(crate) request_id: String,
    pub(crate) response_rx: mpsc::Receiver<std::result::Result<Value, AcpResponseError>>,
}

/// Represents a Codex request failure.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum CodexResponseError {
    JsonRpc(String),
    /// The local wait for a Codex JSON-RPC response exceeded its deadline.
    /// Distinguished from `Transport` because a timeout does not indicate a
    /// broken connection — the app-server may still be healthy but slow. Callers
    /// should treat this as a per-session/per-turn failure rather than tearing
    /// down the entire shared runtime.
    Timeout(String),
    Transport(String),
}

impl CodexResponseError {
    /// Maps typed RPC failures consistently at the HTTP boundary.
    pub(crate) fn into_api_error(self, method: &str) -> ApiError {
        match self {
            Self::Transport(detail) | Self::Timeout(detail) => ApiError::internal(detail),
            Self::JsonRpc(detail) => {
                ApiError::bad_request(format!("Codex request `{method}` failed: {detail}"))
            }
        }
    }

    /// Returns the transport detail when the request failed before Codex sent a JSON-RPC result.
    pub(crate) fn as_transport(&self) -> Option<&str> {
        match self {
            Self::JsonRpc(_) | Self::Timeout(_) => None,
            Self::Transport(detail) => Some(detail),
        }
    }
}

impl std::fmt::Display for CodexResponseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::JsonRpc(detail) | Self::Timeout(detail) | Self::Transport(detail) => {
                f.write_str(detail)
            }
        }
    }
}

impl std::error::Error for CodexResponseError {}

/// Represents an ACP JSON RPC error payload.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct AcpJsonRpcError {
    pub(crate) code: Option<i64>,
    pub(crate) message: String,
    pub(crate) data: Option<Value>,
}

impl std::fmt::Display for AcpJsonRpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.code {
            Some(code) => write!(f, "ACP JSON-RPC error {code}: {}", self.message),
            None => f.write_str(&self.message),
        }?;
        if let Some(data) = self.data.as_ref().filter(|data| !data.is_null()) {
            write!(f, " (data: {data})")?;
        }
        Ok(())
    }
}

impl std::error::Error for AcpJsonRpcError {}

/// Represents an ACP request failure.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum AcpResponseError {
    JsonRpc(AcpJsonRpcError),
    GeminiUnsupportedEffort(AcpJsonRpcError),
    GeminiPersistence(String),
    Transport(String),
}

impl AcpResponseError {
    /// Returns the JSON-RPC error details when the request reached the ACP runtime.
    pub(crate) fn as_json_rpc(&self) -> Option<&AcpJsonRpcError> {
        match self {
            Self::JsonRpc(error) | Self::GeminiUnsupportedEffort(error) => Some(error),
            Self::GeminiPersistence(_) | Self::Transport(_) => None,
        }
    }
}

impl std::fmt::Display for AcpResponseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::JsonRpc(error) | Self::GeminiUnsupportedEffort(error) => error.fmt(f),
            Self::GeminiPersistence(detail) => {
                write!(f, "Gemini conversation could not be saved: {detail}")
            }
            Self::Transport(detail) => f.write_str(detail),
        }
    }
}

impl std::error::Error for AcpResponseError {}

/// Represents pending subagent result.
pub(crate) struct PendingSubagentResult {
    pub(crate) title: String,
    pub(crate) summary: String,
    pub(crate) conversation_id: Option<String>,
    pub(crate) turn_id: Option<String>,
}

/// Tracks Codex turn state.
#[derive(Default)]
pub(crate) struct CodexTurnState {
    pub(crate) launcher_output: HashMap<(String, CodexLauncherTurn, String), CodexLauncherOutput>,
    pub(crate) remote_compaction_progressed: bool,
    pub(crate) current_agent_message_id: Option<String>,
    pub(crate) streamed_agent_message_text_by_item_id: HashMap<String, String>,
    pub(crate) streamed_agent_message_item_ids: HashSet<String>,
    pub(crate) pending_subagent_results: Vec<PendingSubagentResult>,
    pub(crate) assistant_output_started: bool,
    pub(crate) first_visible_assistant_message_id: Option<String>,
}

/// Tracks session recorder state.
#[derive(Default)]
pub(crate) struct SessionRecorderState {
    pub(crate) command_messages: HashMap<String, String>,
    pub(crate) parallel_agents_messages: HashMap<String, String>,
    pub(crate) streaming_text_message_id: Option<String>,
    /// Who produced what the recorder observes now (a Claude frame's runtime
    /// and turn), given to the Engram sink with each observation. Set by the
    /// caller for each frame; a turn reset leaves it.
    pub(crate) observation_provenance: EngramObservationProvenance,
    /// Producing runtime token for `Ambient` observations from a runtime reader
    /// (Codex / ACP) so in-flight `Ambient` events remain scoped to their
    /// producing runtime even after a replacement runtime attaches.
    pub(crate) reported_start_runtime: Option<RuntimeToken>,
    // Frame-local native execution proof; an ambient/replayed event cannot
    // acquire a new turn's opening snapshot.
    pub(crate) native_tool_provenance: Option<EngramObservationProvenance>,
    /// Frame-local wire turn proof for reported-start matching only (includes
    /// legacy `codex/event/item_completed` frames carrying a confirmed wire
    /// `turn_id` without altering `native_tool_provenance` / native END
    /// admission).
    pub(crate) reported_start_provenance: Option<EngramObservationProvenance>,
    /// Commands whose message a turn reset keeps: a Claude subagent's tool
    /// calls still pending across the root turn's reset, so their late
    /// results update the same card.
    pub(crate) kept_command_keys: HashSet<String>,
}

pub(crate) fn reset_recorder_state_fields(recorder_state: &mut SessionRecorderState) {
    recorder_state.native_tool_provenance = None;
    recorder_state.reported_start_provenance = None;
    let kept = &recorder_state.kept_command_keys;
    recorder_state
        .command_messages
        .retain(|key, _| kept.contains(key));
    recorder_state.parallel_agents_messages.clear();
    recorder_state.streaming_text_message_id = None;
}

/// An in-flight `thread/start` / `thread/resume` for a shared Codex session.
///
/// Two fields, and they move together: the request we are waiting on, and the
/// prompt parked on it. One value rather than two `Option`s that can drift apart.
///
/// It deliberately does NOT track the thread the request targets. A prompt parks
/// on an in-flight setup unconditionally, without comparing thread identities,
/// because a prompt can never arrive wanting a *different* thread while a setup is
/// pending — anything that changes the session's thread identity goes through
/// `detach()`, which removes this whole entry. Earlier revisions did carry a
/// `resume_thread_id` here and superseded on a mismatch; that comparison was
/// guarding an unreachable state, and it is what made a superseded waiter
/// permanently suppress the session's own LIVE thread. Do not add it back.
pub(crate) struct PendingCodexThreadSetup {
    pub(crate) request_id: String,
    /// The newest prompt handed to this setup.
    ///
    /// `thread_id` is only populated when the setup response arrives, so a
    /// command showing up in the meantime used to see "no thread" and fire
    /// *another* `thread/start` — and the app-server writes a thread to disk for
    /// every one of them. Only one could ever be bound to the session; the rest
    /// became orphans that resurface as phantom top-level sessions. Commands now
    /// replace this instead, which keeps the previous last-writer-wins behaviour
    /// (the superseded waiters already dropped their turns) without minting a
    /// thread per command.
    ///
    /// Never absent while a setup exists — that is the point of storing it here.
    ///
    /// Note which params come from where: the setup REQUEST (`cwd`, `model`,
    /// `sandbox`, `approvalPolicy`) is built from the command that OPENED the
    /// setup, because it is already on the wire by the time a later prompt parks.
    /// The TURN then runs with the parked command's params, and `turn/start`
    /// re-sends model/sandbox/approval/effort/cwd every time — so the turn is
    /// authoritative and a parked prompt never inherits stale ones. Only the
    /// thread's creation-time attributes come from the opener.
    pub(crate) command: CodexPromptCommand,
}

/// Tracks shared Codex session state.
#[derive(Default)]
pub(crate) struct SharedCodexSessionState {
    // A replacement attachment can reuse the runtime, thread and turn ids.
    // Retain allocation identity while an off-lock terminal action is pending.
    pub(crate) attachment: Arc<()>,
    pub(crate) reviewer_mcp_setup_started: Option<std::time::Instant>,
    pub(crate) reviewer_mcp_failure: Option<String>,
    pub(crate) reviewer_mcp_gate: Option<String>,
    pub(crate) pending_thread_setup: Option<PendingCodexThreadSetup>,
    pub(crate) pending_turn_start_request_id: Option<String>,
    pub(crate) turn_started_watchdog_cancel_tx: Option<mpsc::Sender<()>>,
    /// An id-less `turn/started` can overtake the matching `turn/start`
    /// response on the reader thread. Keep that proof until the response
    /// waiter installs the response-derived turn id.
    pub(crate) turn_started_before_response: bool,
    /// Item routing may learn an id before the handshake proves it.
    pub(crate) turn_id_provisional: bool,
    pub(crate) deferred_terminals: Vec<DeferredCodexTerminal>,
    pub(crate) launch_calls: CodexLaunchCalls,
    pub(crate) terminal_identity_unresolved: bool,
    /// Defense against delayed starts/terminals across subsequent requests.
    pub(crate) retired_turn_ids: VecDeque<(String, String)>,
    pub(crate) active_turn_generation: Option<u64>,
    pub(crate) recorder: SessionRecorderState,
    pub(crate) thread_id: Option<String>,
    pub(crate) turn_id: Option<String>,
    pub(crate) completed_turn_id: Option<String>,
    pub(crate) turn_started: bool,
    pub(crate) turn_started_at: Option<std::time::Instant>,
    pub(crate) turn_state: CodexTurnState,
}

#[cfg(test)]
const SHARED_CODEX_COMPLETED_TURN_GRACE_PERIOD: Duration = Duration::from_millis(25);
#[cfg(not(test))]
const SHARED_CODEX_COMPLETED_TURN_GRACE_PERIOD: Duration = Duration::from_secs(5);
// Shared Codex `item/completed` notifications can carry large
// `aggregatedOutput` payloads from command executions. Keep enough
// headroom that legitimate app-server JSON lines are not silently
// drained before they reach the normal transcript/state path.
pub(crate) const SHARED_CODEX_STDOUT_LINE_MAX_BYTES: usize = 32 * 1024 * 1024;
pub(crate) const SHARED_CODEX_STDOUT_LOG_PREVIEW_MAX_CHARS: usize = 200;
pub(crate) const SHARED_CODEX_MAX_CONSECUTIVE_BAD_JSON_LINES: usize = 5;

#[derive(Clone)]
pub(crate) struct SharedCodexCompletedTurnCleanup {
    pub(crate) launcher_outputs: Option<(AppState, Vec<String>)>,
    pub(crate) owner: SharedCodexTerminalIdentity,
    pub(crate) completed_turn_id: String,
    pub(crate) due_at: std::time::Instant,
}

/// What became of the archive that starts a thread reload.
#[derive(Clone)]
pub(crate) enum CodexThreadArchiveOutcome {
    Archived,
    /// The app-server answered that it did not archive the thread.
    Refused(String),
    /// No reply came in time, so the archive may still take effect.
    Unanswered(String),
}

/// What the writer does with a request that needs its thread loaded.
pub(crate) enum LoadedThreadRequest {
    /// Send it now.
    Send(CodexRuntimeCommand),
    /// A load of the thread is in flight; the request waits for it.
    Kept,
    /// A restore left the thread out of memory and no load has begun.
    ThreadNotLoaded(CodexRuntimeCommand),
}

/// The one load of a thread in flight on an app-server: a resume, the reload
/// before one, or the restore after a reload that gave up. Dropping the last
/// handle settles it: a thread it leaves announced archived is handed to the
/// writer to restore, and then the setups that waited for it.
pub(crate) struct SharedCodexThreadLoad {
    sessions: SharedCodexSessionMap,
    input_tx: Sender<CodexRuntimeCommand>,
    thread_id: String,
    /// Set when this load ends with the thread unarchived and in nobody's
    /// memory: a restore, which the session's next prompt follows with a
    /// load.
    leaves_thread_unloaded: AtomicBool,
}

impl SharedCodexThreadLoad {
    /// This load ends with its thread out of the app-server's memory. When it
    /// settles, the thread is recorded as not loaded until a load of it
    /// begins, and a request that needs a loaded thread is answered and not
    /// sent while that holds.
    pub(crate) fn note_thread_left_unloaded(&self) {
        self.leaves_thread_unloaded.store(true, Ordering::SeqCst);
    }
}

impl Drop for SharedCodexThreadLoad {
    fn drop(&mut self) {
        // Never panic here: this also runs while a waiter unwinds.
        let (waiting, restore) = match self.sessions.thread_loads.lock() {
            Ok(mut loads) => {
                loads.taken_over.remove(&self.thread_id);
                if self.leaves_thread_unloaded.load(Ordering::SeqCst) {
                    // Recorded as the load ends, under one lock: a request
                    // the writer takes from now on finds either this mark or
                    // a newer load.
                    loads.left_unloaded.insert(self.thread_id.clone());
                }
                (
                    loads.in_flight.remove(&self.thread_id),
                    loads.reloading.contains(&self.thread_id)
                        && loads.announced_archived.contains(&self.thread_id),
                )
            }
            Err(_) => (None, false),
        };
        if restore {
            // Ahead of the waiting setups: a restored thread needs no reload.
            let _ = self
                .input_tx
                .send(CodexRuntimeCommand::RestoreThreadAfterReload {
                    thread_id: self.thread_id.clone(),
                });
        }
        for setup in waiting.unwrap_or_default() {
            // A closed channel means the writer is gone, and its setups with it.
            let _ = self.input_tx.send(setup);
        }
    }
}

pub(crate) struct SharedCodexSessions {
    pub(crate) inner: Mutex<HashMap<String, SharedCodexSessionState>>,
    pub(crate) cleanup_tx: mpsc::Sender<SharedCodexCompletedTurnCleanup>,
    /// What this app-server holds of its threads. It outlives a session's
    /// detach, as a loaded thread does (codex/thread_reload.rs).
    thread_loads: Mutex<SharedCodexThreadLoads>,
}

#[derive(Default)]
struct SharedCodexThreadLoads {
    /// The thread-scoped configuration each thread in the app-server's
    /// memory was started or loaded with, by thread id; null for a thread
    /// that got none of TermAl's (a fork).
    configs: HashMap<String, Value>,
    /// Threads a reload archived, or may have, until one is seen restored.
    reloading: HashSet<String>,
    /// Of those, the threads whose archive the app-server announced and
    /// whose restore it has not. One restore is tried for each announcement.
    announced_archived: HashSet<String>,
    /// Threads with a load in flight, each with the setups waiting for it.
    in_flight: HashMap<String, Vec<CodexRuntimeCommand>>,
    /// Threads whose load in flight was overtaken by an archive or unarchive
    /// asked for outside it. That load archives and restores nothing more.
    taken_over: HashSet<String>,
    /// Threads a restore left unarchived and out of the app-server's memory,
    /// until a load of the thread begins.
    left_unloaded: HashSet<String>,
}

pub(crate) type SharedCodexSessionsGuard<'a> =
    std::sync::MutexGuard<'a, HashMap<String, SharedCodexSessionState>>;

impl SharedCodexSessions {
    pub(crate) fn new() -> SharedCodexSessionMap {
        let (cleanup_tx, cleanup_rx) = mpsc::channel();
        let sessions = Arc::new(Self {
            inner: Mutex::new(HashMap::new()),
            cleanup_tx,
            thread_loads: Mutex::new(SharedCodexThreadLoads::default()),
        });
        spawn_shared_codex_completed_turn_cleanup_worker(&sessions, cleanup_rx);
        sessions
    }

    fn thread_loads(&self) -> std::sync::MutexGuard<'_, SharedCodexThreadLoads> {
        self.thread_loads
            .lock()
            .expect("shared Codex thread load mutex poisoned")
    }

    /// Records that this app-server has `thread_id` in memory with `config`.
    pub(crate) fn note_thread_config(&self, thread_id: &str, config: Value) {
        self.thread_loads()
            .configs
            .insert(thread_id.to_owned(), config);
    }

    /// The thread left this app-server's memory: it was archived, or lost.
    pub(crate) fn forget_thread_config(&self, thread_id: &str) {
        self.thread_loads().configs.remove(thread_id);
    }

    /// Whether a resume carrying `config` must reload `thread_id` first: the
    /// app-server holds it with another configuration, or an earlier reload
    /// may have left it archived. A thread it never loaded needs none.
    pub(crate) fn thread_needs_reload(&self, thread_id: &str, config: &Value) -> bool {
        let loads = self.thread_loads();
        loads.reloading.contains(thread_id)
            || loads
                .configs
                .get(thread_id)
                .is_some_and(|held| held != config)
    }

    /// Starts a load of `thread_id`, of which one runs at a time: what a
    /// resume must send depends on how the load before it ended. While
    /// another is in flight, `waiting` is kept for the writer and `None` is
    /// returned.
    pub(crate) fn begin_thread_load(
        sessions: &SharedCodexSessionMap,
        input_tx: &Sender<CodexRuntimeCommand>,
        thread_id: &str,
        waiting: impl FnOnce() -> CodexRuntimeCommand,
    ) -> Option<Arc<SharedCodexThreadLoad>> {
        let mut loads = sessions.thread_loads();
        if let Some(queue) = loads.in_flight.get_mut(thread_id) {
            queue.push(waiting());
            return None;
        }
        loads.left_unloaded.remove(thread_id);
        loads.in_flight.insert(thread_id.to_owned(), Vec::new());
        Some(Arc::new(SharedCodexThreadLoad {
            sessions: sessions.clone(),
            input_tx: input_tx.clone(),
            thread_id: thread_id.to_owned(),
            leaves_thread_unloaded: AtomicBool::new(false),
        }))
    }

    /// Starts the restore of a thread a reload left announced archived, as
    /// its one load. `None` when the thread is not marked, another load of it
    /// is in flight (that load restores it, or hands it back when it
    /// settles), or this announcement's restore was already tried.
    pub(crate) fn begin_thread_restore(
        sessions: &SharedCodexSessionMap,
        input_tx: &Sender<CodexRuntimeCommand>,
        thread_id: &str,
    ) -> Option<Arc<SharedCodexThreadLoad>> {
        let mut loads = sessions.thread_loads();
        if loads.in_flight.contains_key(thread_id)
            || !loads.reloading.contains(thread_id)
            || !loads.announced_archived.remove(thread_id)
        {
            return None;
        }
        loads.left_unloaded.remove(thread_id);
        loads.in_flight.insert(thread_id.to_owned(), Vec::new());
        Some(Arc::new(SharedCodexThreadLoad {
            sessions: sessions.clone(),
            input_tx: input_tx.clone(),
            thread_id: thread_id.to_owned(),
            leaves_thread_unloaded: AtomicBool::new(false),
        }))
    }

    /// Records the app-server's announcement that `thread_id` was archived
    /// (`archived`) or restored. `None` when no reload marked the thread: the
    /// announcement is then a change of the thread's state. Otherwise it is
    /// a reload's doing, and the answer is whether the writer must restore
    /// the thread now: it is archived and no load is in flight to do so.
    pub(crate) fn note_reload_announcement(&self, thread_id: &str, archived: bool) -> Option<bool> {
        let mut loads = self.thread_loads();
        if !loads.reloading.contains(thread_id) {
            return None;
        }
        let in_flight = loads.in_flight.contains_key(thread_id);
        if archived {
            loads.announced_archived.insert(thread_id.to_owned());
            return Some(!in_flight);
        }
        loads.announced_archived.remove(thread_id);
        if !in_flight {
            // The reload that marked the thread is over, and it is restored.
            loads.reloading.remove(thread_id);
        }
        Some(false)
    }

    /// An archive or unarchive of `thread_id` was asked for outside a reload.
    /// From here the thread's announcements are that request's: no mark of a
    /// reload decides what they mean, and a load of the thread still in
    /// flight (a stopped reload, a restore) sends no further archive step.
    pub(crate) fn take_thread_over_from_reload(&self, thread_id: &str) {
        let mut loads = self.thread_loads();
        loads.reloading.remove(thread_id);
        loads.announced_archived.remove(thread_id);
        if loads.in_flight.contains_key(thread_id) {
            loads.taken_over.insert(thread_id.to_owned());
        }
    }

    /// Decides what becomes of `command`, which needs `thread_id` in the
    /// app-server's memory. While a load of the thread is in flight it is
    /// kept and handed back to the writer when that load settles, after the
    /// setups already waiting. With no load in flight it comes back at once,
    /// marked when a restore left the thread out of memory and nothing has
    /// begun to load it since.
    pub(crate) fn admit_request_for_loaded_thread(
        &self,
        thread_id: &str,
        command: CodexRuntimeCommand,
    ) -> LoadedThreadRequest {
        let mut loads = self.thread_loads();
        if let Some(waiting) = loads.in_flight.get_mut(thread_id) {
            waiting.push(command);
            LoadedThreadRequest::Kept
        } else if loads.left_unloaded.contains(thread_id) {
            LoadedThreadRequest::ThreadNotLoaded(command)
        } else {
            LoadedThreadRequest::Send(command)
        }
    }

    /// Whether the load of `thread_id` in flight was overtaken by an archive
    /// or unarchive asked for outside it.
    pub(crate) fn thread_taken_over(&self, thread_id: &str) -> bool {
        self.thread_loads().taken_over.contains(thread_id)
    }

    /// A reload is about to archive `thread_id`.
    pub(crate) fn begin_thread_reload(&self, thread_id: &str) {
        self.thread_loads().reloading.insert(thread_id.to_owned());
    }

    /// `thread_id` is known not to be archived by a reload any more.
    pub(crate) fn end_thread_reload(&self, thread_id: &str) {
        let mut loads = self.thread_loads();
        loads.reloading.remove(thread_id);
        loads.announced_archived.remove(thread_id);
    }

    pub(crate) fn lock(&self) -> std::sync::LockResult<SharedCodexSessionsGuard<'_>> {
        self.inner.lock()
    }

    pub(crate) fn try_lock(&self) -> std::sync::TryLockResult<SharedCodexSessionsGuard<'_>> {
        self.inner.try_lock()
    }

    pub(crate) fn schedule_completed_turn_cleanup(
        &self,
        owner: SharedCodexTerminalIdentity,
        completed_turn_id: &str,
    ) {
        let _ = self.cleanup_tx.send(SharedCodexCompletedTurnCleanup {
            launcher_outputs: None,
            owner,
            completed_turn_id: completed_turn_id.to_owned(),
            due_at: std::time::Instant::now() + SHARED_CODEX_COMPLETED_TURN_GRACE_PERIOD,
        });
    }
}

pub(crate) type SharedCodexSessionMap = Arc<SharedCodexSessions>;
pub(crate) type SharedCodexThreadMap = Arc<Mutex<HashMap<String, String>>>;

/// Parses Codex reasoning effort.
fn parse_codex_reasoning_effort(value: &str) -> Option<CodexReasoningEffort> {
    match value.trim() {
        "none" => Some(CodexReasoningEffort::None),
        "minimal" => Some(CodexReasoningEffort::Minimal),
        "low" => Some(CodexReasoningEffort::Low),
        "medium" => Some(CodexReasoningEffort::Medium),
        "high" => Some(CodexReasoningEffort::High),
        "xhigh" => Some(CodexReasoningEffort::XHigh),
        "max" => Some(CodexReasoningEffort::Max),
        "ultra" => Some(CodexReasoningEffort::Ultra),
        _ => None,
    }
}

/// Handles Codex reasoning effort rank.
fn codex_reasoning_effort_rank(effort: CodexReasoningEffort) -> usize {
    match effort {
        CodexReasoningEffort::None => 0,
        CodexReasoningEffort::Minimal => 1,
        CodexReasoningEffort::Low => 2,
        CodexReasoningEffort::Medium => 3,
        CodexReasoningEffort::High => 4,
        CodexReasoningEffort::XHigh => 5,
        CodexReasoningEffort::Max => 6,
        CodexReasoningEffort::Ultra => 7,
    }
}

/// Handles Codex model option.
pub(crate) fn codex_model_option<'a>(
    model: &str,
    model_options: &'a [SessionModelOption],
) -> Option<&'a SessionModelOption> {
    model_options.iter().find(|option| option.value == model)
}

/// Returns the matching session model option value.
pub(crate) fn matching_session_model_option_value(
    requested_model: &str,
    model_options: &[SessionModelOption],
) -> Option<String> {
    let trimmed_model = requested_model.trim();
    if trimmed_model.is_empty() {
        return None;
    }

    model_options
        .iter()
        .find(|option| {
            option.value.eq_ignore_ascii_case(trimmed_model)
                || option.label.eq_ignore_ascii_case(trimmed_model)
        })
        .map(|option| option.value.clone())
}

/// Returns the normalized Codex reasoning effort.
pub(crate) fn normalized_codex_reasoning_effort(
    model: &str,
    current_effort: CodexReasoningEffort,
    model_options: &[SessionModelOption],
) -> Option<CodexReasoningEffort> {
    let option = codex_model_option(model, model_options)?;
    if option.supported_reasoning_efforts.is_empty() {
        return None;
    }
    if option.supported_reasoning_efforts.contains(&current_effort) {
        return Some(current_effort);
    }

    option
        .default_reasoning_effort
        .filter(|effort| option.supported_reasoning_efforts.contains(effort))
        .or_else(|| option.supported_reasoning_efforts.first().copied())
}

/// Formats Codex reasoning efforts.
pub(crate) fn format_codex_reasoning_efforts(efforts: &[CodexReasoningEffort]) -> String {
    let efforts = efforts
        .iter()
        .map(|effort| effort.as_api_value())
        .collect::<Vec<_>>();
    match efforts.as_slice() {
        [] => "the available reasoning levels".to_owned(),
        [only] => (*only).to_owned(),
        [first, second] => format!("{first} or {second}"),
        _ => {
            let last = efforts.last().copied().unwrap_or_default();
            format!("{}, or {}", efforts[..efforts.len() - 1].join(", "), last)
        }
    }
}

/// Handles Codex model options.
pub(crate) fn codex_model_options(model_list_result: &Value) -> Vec<SessionModelOption> {
    model_list_result
        .get("data")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|entry| {
            let value = entry
                .get("model")
                .or_else(|| entry.get("id"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())?
                .to_owned();
            let label = entry
                .get("displayName")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|label| !label.is_empty())
                .unwrap_or(&value)
                .to_owned();
            let description = entry
                .get("description")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|description| !description.is_empty())
                .map(str::to_owned);
            let default_reasoning_effort = entry
                .get("default_reasoning_level")
                .or_else(|| entry.get("defaultReasoningLevel"))
                .and_then(Value::as_str)
                .and_then(parse_codex_reasoning_effort);
            let mut supported_reasoning_efforts = entry
                .get("supported_reasoning_levels")
                .or_else(|| entry.get("supportedReasoningLevels"))
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|level| {
                    level
                        .get("effort")
                        .or_else(|| level.get("value"))
                        .and_then(Value::as_str)
                        .or_else(|| level.as_str())
                        .and_then(parse_codex_reasoning_effort)
                })
                .collect::<Vec<_>>();
            supported_reasoning_efforts.sort_by_key(|effort| codex_reasoning_effort_rank(*effort));
            supported_reasoning_efforts.dedup();
            let service_tiers = entry
                .get("serviceTiers")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|tier| {
                    let id = tier
                        .get("id")
                        .and_then(Value::as_str)
                        .filter(|id| !id.trim().is_empty())?
                        .to_owned();
                    let label = tier
                        .get("name")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|label| !label.is_empty())
                        .unwrap_or(&id)
                        .to_owned();
                    let description = tier
                        .get("description")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|description| !description.is_empty())
                        .map(str::to_owned);
                    Some(SessionModelServiceTier {
                        id,
                        label,
                        description,
                    })
                })
                .collect::<Vec<_>>();
            Some(SessionModelOption {
                label,
                value,
                description,
                badges: Vec::new(),
                supported_claude_effort_levels: Vec::new(),
                default_reasoning_effort,
                supported_reasoning_efforts,
                service_tiers,
            })
        })
        .collect()
}

/// Writes Codex JSON RPC message.
pub(crate) fn write_codex_json_rpc_message(writer: &mut impl Write, message: &Value) -> Result<()> {
    serde_json::to_writer(&mut *writer, message)
        .context("failed to encode Codex app-server message")?;
    writer
        .write_all(b"\n")
        .context("failed to write Codex app-server message delimiter")?;
    writer
        .flush()
        .context("failed to flush Codex app-server stdin")
}

pub(crate) fn json_rpc_notification_message(method: &str) -> Value {
    serde_json::to_value(JsonRpcNotificationMessage {
        jsonrpc: JSON_RPC_VERSION,
        method,
    })
    .expect("JSON-RPC notification should serialize")
}

pub(crate) fn json_rpc_request_message(
    request_id: impl Into<Value>,
    method: &str,
    params: Value,
) -> Value {
    serde_json::to_value(JsonRpcRequestMessage {
        jsonrpc: JSON_RPC_VERSION,
        id: request_id.into(),
        method,
        params,
    })
    .expect("JSON-RPC request should serialize")
}

pub(crate) fn json_rpc_result_response_message(
    request_id: impl Into<Value>,
    result: Value,
) -> Value {
    serde_json::to_value(JsonRpcResultResponseMessage {
        jsonrpc: JSON_RPC_VERSION,
        id: request_id.into(),
        result,
    })
    .expect("JSON-RPC result response should serialize")
}

pub(crate) fn json_rpc_error_response_message(
    request_id: impl Into<Value>,
    code: i64,
    message: impl Into<String>,
) -> Value {
    serde_json::to_value(JsonRpcErrorResponseMessage {
        jsonrpc: JSON_RPC_VERSION,
        id: request_id.into(),
        error: JsonRpcErrorObject {
            code,
            message: message.into(),
        },
    })
    .expect("JSON-RPC error response should serialize")
}

pub(crate) fn codex_json_rpc_response_message(response: &CodexJsonRpcResponseCommand) -> Value {
    match &response.payload {
        CodexJsonRpcResponsePayload::Result(result) => {
            json_rpc_result_response_message(response.request_id.clone(), result.clone())
        }
        CodexJsonRpcResponsePayload::Error { code, message } => {
            json_rpc_error_response_message(response.request_id.clone(), *code, message.clone())
        }
    }
}

/// Handles Codex request ID key.
pub(crate) fn codex_request_id_key(id: &Value) -> String {
    id.as_str()
        .map(str::to_owned)
        .unwrap_or_else(|| id.to_string())
}

/// Summarizes Codex JSON RPC error.
pub(crate) fn summarize_codex_json_rpc_error(error: &Value) -> String {
    if let Some(message) = error.get("message").and_then(Value::as_str) {
        return message.to_owned();
    }

    summarize_error(error)
}

/// Handles Codex sandbox policy value.
pub(crate) fn codex_sandbox_policy_value(mode: CodexSandboxMode) -> Value {
    match mode {
        CodexSandboxMode::ReadOnly => json!({
            "type": "readOnly",
        }),
        CodexSandboxMode::WorkspaceWrite => json!({
            "type": "workspaceWrite",
        }),
        CodexSandboxMode::DangerFullAccess => json!({
            "type": "dangerFullAccess",
        }),
    }
}
