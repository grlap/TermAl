// Per-session settings overrides and on-demand model-option refresh.
//
// Settings live in three tiers that compose at session-create time and
// diverge after: global app settings (the default model, approval mode,
// and effort per agent), per-project defaults (inherited into freshly
// created sessions), and per-session overrides (this file). See
// `src/tests/session_settings.rs` for the tier composition pins.
//
// Live-update vs restart-required semantics vary by agent. Codex hot-
// swaps the model on the next `thread/resume` and applies effort, Fast mode,
// approval_policy, and sandbox_mode to the next turn without a restart.
// A root crossing the Never approval boundary detaches its logical thread
// first, so resume regenerates the scoped MCP approval exceptions.
// Claude has no hot reconfig path: model + effort changes flip
// `runtime_reset_required = true` so the next `send_message` in
// `state.rs` re-spawns the CLI — except that a live Claude runtime
// accepts an in-process `SetModel` command when the CLI understands the
// new model arg, which lets the model change without a restart. Cursor
// and Gemini are ACP-hosted. Cursor's `cursor_mode` and selected model
// propagate to the live session via `session/set_config_option`
// JSON-RPC messages (see the `JsonRpcMessage` command in
// `src/acp/spawn.rs` for the writer side). Gemini's selected model is
// saved and applied when the next prompt or config refresh prepares the
// session (`configure_gemini_acp_session` in `src/gemini.rs`); Gemini
// approval-mode changes require a restart.
// OpenCode approvals are a TermAl policy, not an ACP config option. Changes
// require an idle session; legacy missing values resolve to Ask without rewrite.
// Approval policy and provider config must be separate settings requests so a
// failed provider acknowledgement cannot leave a policy change committed.
// An installed Engram MCP descriptor tightens those rules for per-session
// Claude/ACP processes: model or reasoning changes that alter the process's
// Engram actor context require rotation so the agent process and MCP child
// keep one frozen identity. Shared Codex applies that identity per thread, so
// an identity-changing update detaches the logical session and re-sends the
// thread-scoped configuration without restarting the shared app-server.
//
// Codex reasoning-effort normalization: changing the model can
// invalidate the current effort. `normalized_codex_reasoning_effort` in
// `src/runtime/mod.rs` inspects the new model's
// `supported_reasoning_efforts` and either preserves, reduces, or (when
// the request set effort directly) returns a "model does not support
// ... reasoning effort; choose ..." error.
//
// `refresh_session_model_options` takes three distinct handshake paths:
// Codex paginated `model/list` JSON-RPC (see
// `src/codex/rpc.rs::fire_codex_model_list_page`); ACP agents
// (Cursor, Gemini, OpenCode, Kimi) re-trigger the session setup that emits
// model options on first session creation via
// `AcpRuntimeCommand::RefreshSessionConfig`; Claude CLI re-spawns and
// parses the initialize NDJSON response through `claude_model_options`
// in `src/claude/args.rs`, called from `src/claude/frame_application.rs`.
//
// Cross-refs: `src/turn/turn_lifecycle.rs` clears `runtime_reset_required`
// in its runtime-exit, failed-turn and revocation paths, and
// `src/session/lifecycle.rs` on a session's Stop;
// `src/wire/sessions.rs::UpdateSessionSettingsRequest` and `SessionModelOption`
// pin the wire shape; `src/tests/session_settings.rs` and
// `src/tests/codex_threads.rs` cover the behaviour.

use crate::acp::{AcpConfigRefreshReply, GEMINI_MODEL_REFRESH_TIMEOUT, GeminiRefreshBudget};
use crate::claude::{claude_cli_model_arg, spawn_claude_runtime_with_environment};
use crate::codex::owned_server::CodexServerOwnership;
use crate::codex::spawn_codex_runtime_owned_by;
use crate::engram::host_adapter::{engram_actor_context, engram_seat_id};
use crate::engram::mcp_config::{
    engram_mcp_runtime_config_for_session_locked, session_is_acceptance_evaluator_child_locked,
    session_is_read_only_delegation_child_locked,
};
use crate::gemini::{
    GEMINI_PROVIDER_DEFAULT_EFFORT, gemini_reset_wire_value, normalize_gemini_effort,
};
use crate::kimi::KIMI_MODEL_REFRESH_TIMEOUT;
use crate::opencode::{
    OPENCODE_CONFIG_AUTO, normalize_opencode_effort, normalize_opencode_mode,
    normalize_opencode_model,
};
use crate::project_environment::{
    AppliedProjectEnvironment, project_environment_for_session_locked,
};
use crate::runtime::{
    AcpConfigRefreshError, AcpPromptCommand, AcpRuntimeCommand, ClaudeRuntimeCommand,
    CodexRuntimeCommand, OpenCodeConfigSelections, codex_model_option, codex_model_supports_fast,
    format_codex_reasoning_efforts, json_rpc_request_message, matching_session_model_option_value,
    normalized_codex_reasoning_effort,
};
use crate::session::runtime::{AcpRuntimeHandle, ClaudeRuntimeHandle, SessionRuntime};
use crate::state::AppState;
use crate::turns::{default_claude_approval_mode, default_claude_effort};
use crate::wire::{
    Agent, ApiError, CodexApprovalPolicy, SessionModelOption, SessionStatus, StateResponse,
    UpdateSessionSettingsRequest,
};
use serde_json::{Value, json};
use std::sync::{Arc, mpsc};
use std::time::Duration;
use uuid::Uuid;

/// Maximum session role length, counted in UTF-16 code units to match the
/// browser `<input maxLength={120}>` contract.
pub(crate) const MAX_SESSION_ROLE_UTF16_UNITS: usize = 120;

pub(crate) fn normalize_session_role(role: &str) -> std::result::Result<Option<String>, ApiError> {
    let trimmed = role.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.chars().any(char::is_control) {
        return Err(ApiError::bad_request(
            "session role must not contain control characters",
        ));
    }
    if trimmed.encode_utf16().count() > MAX_SESSION_ROLE_UTF16_UNITS {
        return Err(ApiError::bad_request(format!(
            "session role must be at most {MAX_SESSION_ROLE_UTF16_UNITS} UTF-16 code units"
        )));
    }
    Ok(Some(trimmed.to_owned()))
}

impl AppState {
    /// Applies a user-initiated settings change to a live session.
    ///
    /// The per-agent match validates that only fields that agent
    /// supports are present, then mutates the record:
    /// - Codex: updates `model`, `codex_sandbox_mode`,
    ///   `codex_approval_policy`, `codex_reasoning_effort`, and catalog-gated
    ///   Fast mode in place;
    ///   model hot-swaps on the next turn and effort is re-validated
    ///   against the target model's `supported_reasoning_efforts`.
    /// - Claude: sets `runtime_reset_required` on effort change; model
    ///   changes queue a `SetModel` command on the live runtime when
    ///   the CLI supports the model arg, otherwise also flip the reset
    ///   flag so the next `send_message` re-spawns.
    /// - Cursor (ACP): model and `cursor_mode` propagate live via
    ///   `session/set_config_option` JSON-RPC messages queued for the
    ///   ACP writer.
    /// - Gemini (ACP): model and reasoning updates apply before a prompt; approval-mode changes
    ///   flip `runtime_reset_required` for the next send.
    /// - Kimi (ACP): model changes restart the runtime; effort changes only
    ///   require rotation when an installed Engram actor context changes.
    ///   Both are idle-only. Explicit effort survives model changes and is
    ///   revalidated/acknowledged before every prompt; `auto` clears the request
    ///   without requiring a catalog, leaving the CLI's current effort alone.
    /// Remote-hosted sessions proxy the entire call unchanged.
    pub(crate) fn update_session_settings(
        &self,
        session_id: &str,
        request: UpdateSessionSettingsRequest,
    ) -> std::result::Result<StateResponse, ApiError> {
        if self.remote_session_target(session_id)?.is_some() {
            return self.proxy_remote_session_settings(session_id, request);
        }
        // Selecting the host policy is explicit consent to recover its old
        // routine permission prompts, not to answer forms or user questions.
        let recover_mcp_approvals =
            request.approval_policy == Some(CodexApprovalPolicy::AutoApprove);
        self.ensure_read_only_delegation_allows_session_write_action(
            Some(session_id),
            "session settings updates",
        )?;
        let mut inner = self.inner.lock().expect("state mutex poisoned");
        let index = inner
            .find_visible_session_index(session_id)
            .ok_or_else(|| ApiError::not_found("session not found"))?;
        if request.model.is_some()
            && inner.sessions[index]
                .session
                .parent_delegation_id
                .as_deref()
                .is_some_and(|id| {
                    inner
                        .acceptance_evaluation_submissions_in_flight
                        .contains_key(id)
                        || inner.delegation_followup_admissions.contains_key(id)
                        || inner
                            .find_delegation_index(id)
                            .and_then(|i| inner.delegations[i].acceptance_evaluation.as_ref())
                            .and_then(|target| target.attempt_history.as_ref())
                            .is_some_and(|history| history.prepared_brief.is_some())
                })
        {
            return Err(ApiError::conflict(
                "the evaluator model is reserved by an evaluation submission or retained host brief",
            ));
        }
        let engram_developer_name = inner.preferences.engram.developer_name.clone();
        let record = &inner.sessions[index];
        let requested_model = request
            .model
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(|value| {
                if record.session.agent == Agent::Gemini && gemini_reset_wire_value(value) {
                    return value.to_ascii_lowercase();
                }
                let selected =
                    matching_session_model_option_value(value, &record.session.model_options)
                        .unwrap_or_else(|| value.to_owned());
                if record.session.agent == Agent::Gemini && gemini_reset_wire_value(&selected) {
                    selected.to_ascii_lowercase()
                } else {
                    selected
                }
            });
        let gemini_effort = request
            .gemini_effort
            .as_deref()
            .map(normalize_gemini_effort)
            .transpose()?;
        if let Some(effort) = gemini_effort.as_deref() {
            if record.session.agent != Agent::Gemini {
                return Err(ApiError::bad_request(
                    "geminiEffort is only supported by Gemini",
                ));
            }
            if matches!(
                record.session.status,
                SessionStatus::Active | SessionStatus::Approval | SessionStatus::Stopping
            ) {
                return Err(ApiError::conflict(
                    "Change Gemini reasoning effort between turns",
                ));
            }
            if effort != GEMINI_PROVIDER_DEFAULT_EFFORT
                && (requested_model
                    .as_deref()
                    .is_some_and(|model| model != record.session.model)
                    || !record
                        .session
                        .gemini_reasoning
                        .options
                        .iter()
                        .any(|option| option.value == effort))
            {
                return Err(ApiError::bad_request(
                    "Gemini did not advertise this reasoning effort for the current model",
                ));
            }
        }
        if request.kimi_effort.is_some() && record.session.agent != Agent::Kimi {
            return Err(ApiError::bad_request(
                "kimiEffort is only supported by Kimi",
            ));
        }
        if (request.kimi_approval_mode.is_some() || request.kimi_mode.is_some())
            && record.session.agent != Agent::Kimi
        {
            return Err(ApiError::bad_request(
                "kimiApprovalMode and kimiMode are only supported by Kimi",
            ));
        }
        // A payload contract, as for OpenCode: TermAl's policy never shares a
        // request with provider configuration, even when a value is unchanged.
        if request.kimi_approval_mode.is_some()
            && (request.model.is_some()
                || request.kimi_effort.is_some()
                || request.kimi_mode.is_some())
        {
            return Err(ApiError::bad_request(
                "Change kimiApprovalMode separately from model, kimiEffort, and kimiMode",
            ));
        }
        let session_busy = matches!(
            record.session.status,
            SessionStatus::Active | SessionStatus::Approval | SessionStatus::Stopping
        );
        if record.session.agent == Agent::Kimi
            && (request.model.is_some()
                || request.kimi_effort.is_some()
                || request.kimi_mode.is_some())
            && session_busy
        {
            return Err(ApiError::conflict(
                "Stop the Kimi turn before changing its model, reasoning effort or mode",
            ));
        }
        if request
            .kimi_approval_mode
            .is_some_and(|mode| mode != record.session.kimi_approval_mode.unwrap_or_default())
            && session_busy
        {
            return Err(ApiError::conflict(
                "Stop the Kimi turn before changing its approval mode",
            ));
        }
        if let Some(effort) = request.kimi_effort.as_deref() {
            if effort != "auto" {
                if requested_model
                    .as_deref()
                    .is_some_and(|model| model != record.session.model)
                {
                    return Err(ApiError::bad_request(
                        "Change the Kimi model first, then refresh its reasoning choices before selecting an effort",
                    ));
                }
                if !record
                    .session
                    .kimi_effort_options
                    .iter()
                    .any(|option| option.value == effort)
                {
                    return Err(ApiError::bad_request(
                        "Kimi did not advertise this reasoning effort; refresh its choices first",
                    ));
                }
            }
        }
        if request.opencode_approval_mode.is_some() && record.session.agent != Agent::OpenCode {
            return Err(ApiError::bad_request(
                "opencodeApprovalMode is only supported by OpenCode",
            ));
        }
        // This is a payload contract, including repeated/current values and
        // sessions without a live runtime. Validate before any record mutation;
        // the TermAl policy cannot share the provider's fallible commit path.
        if request.opencode_approval_mode.is_some()
            && (request.model.is_some()
                || request.opencode_effort.is_some()
                || request.opencode_mode.is_some())
        {
            return Err(ApiError::bad_request(
                "Change opencodeApprovalMode separately from model, opencodeEffort, and opencodeMode",
            ));
        }
        // Keep session role out of OpenCode's asynchronous acknowledged config
        // path so a provider rejection or timeout cannot leave role persisted.
        if record.session.agent.supports_opencode_settings()
            && request.role.is_some()
            && (request.model.is_some()
                || request.opencode_effort.is_some()
                || request.opencode_mode.is_some())
        {
            return Err(ApiError::bad_request(
                "Change session role separately from OpenCode model, opencodeEffort, and opencodeMode",
            ));
        }
        // Keep session role out of Codex's post-commit MCP approval recovery
        // path so a delivery failure cannot return 500 after persisting role.
        if record.session.agent.supports_codex_prompt_settings()
            && request.role.is_some()
            && recover_mcp_approvals
        {
            return Err(ApiError::bad_request(
                "Change session role separately from Codex approvalPolicy auto-approve",
            ));
        }
        if request
            .opencode_approval_mode
            .is_some_and(|mode| mode != record.session.opencode_approval_mode.unwrap_or_default())
            && matches!(
                record.session.status,
                SessionStatus::Active | SessionStatus::Approval | SessionStatus::Stopping
            )
        {
            return Err(ApiError::conflict(
                "Stop the OpenCode turn before changing its approval mode",
            ));
        }
        let requested_name = match request.name.as_deref() {
            Some(name) => {
                let trimmed = name.trim();
                if trimmed.is_empty() {
                    return Err(ApiError::bad_request("session name cannot be empty"));
                }
                Some(trimmed.to_owned())
            }
            None => None,
        };
        let requested_role = match request.role.as_ref() {
            Some(Some(role)) => Some(normalize_session_role(role)?),
            Some(None) => Some(None),
            None => None,
        };
        // Mutable access advances the session's mutation stamp, so even that
        // access must follow the approval-policy payload validation above.
        let codex_root = !Self::engram_session_has_child_binding_shape_locked(&inner, session_id);
        let record = inner
            .session_mut_by_index(index)
            .expect("session index should be valid");
        // Detect only identity changes made by this settings request. ACP may
        // synchronize a configured model alias to the runtime's resolved id,
        // so the live session can legitimately differ from the immutable
        // identity installed in the current process before this call begins.
        let previous_engram_process_identity = record.engram_mcp_installed.as_ref().map(|_| {
            (
                engram_seat_id(&engram_developer_name, &record.session),
                engram_actor_context(&record.session),
            )
        });
        let mut claude_model_update: Option<(ClaudeRuntimeHandle, String)> = None;
        let mut claude_permission_mode_update: Option<(ClaudeRuntimeHandle, String)> = None;
        let mut acp_config_updates: Vec<(AcpRuntimeHandle, Value)> = Vec::new();
        let mut opencode_config_update: Option<(AcpRuntimeHandle, OpenCodeConfigSelections)> = None;
        let mut force_engram_process_rotation = false;

        match record.session.agent {
            agent if agent.supports_opencode_settings() => {
                if request.sandbox_mode.is_some()
                    || request.approval_policy.is_some()
                    || request.reasoning_effort.is_some()
                    || request.codex_fast_mode.is_some()
                    || request.claude_approval_mode.is_some()
                    || request.claude_effort.is_some()
                    || request.cursor_mode.is_some()
                    || request.gemini_approval_mode.is_some()
                {
                    return Err(ApiError::bad_request(
                        "OpenCode sessions only support model, reasoning variant, mode, and OpenCode approval settings",
                    ));
                }
            }
            agent if agent.supports_codex_prompt_settings() => {
                if request.claude_approval_mode.is_some()
                    || request.claude_effort.is_some()
                    || request.opencode_effort.is_some()
                    || request.opencode_mode.is_some()
                {
                    return Err(ApiError::bad_request(
                        "Claude/OpenCode settings can only be changed for their matching sessions",
                    ));
                }
                if request.cursor_mode.is_some() || request.gemini_approval_mode.is_some() {
                    return Err(ApiError::bad_request(
                        "Codex sessions do not support Cursor or Gemini settings",
                    ));
                }
            }
            agent if agent.supports_claude_approval_mode() => {
                if request.sandbox_mode.is_some()
                    || request.approval_policy.is_some()
                    || request.reasoning_effort.is_some()
                    || request.codex_fast_mode.is_some()
                    || request.cursor_mode.is_some()
                    || request.gemini_approval_mode.is_some()
                    || request.opencode_effort.is_some()
                    || request.opencode_mode.is_some()
                {
                    return Err(ApiError::bad_request(
                        "Claude sessions only support model, mode, and effort settings",
                    ));
                }
            }
            agent if agent.supports_cursor_mode() => {
                if request.sandbox_mode.is_some()
                    || request.approval_policy.is_some()
                    || request.reasoning_effort.is_some()
                    || request.codex_fast_mode.is_some()
                    || request.claude_approval_mode.is_some()
                    || request.claude_effort.is_some()
                    || request.gemini_approval_mode.is_some()
                    || request.opencode_effort.is_some()
                    || request.opencode_mode.is_some()
                {
                    return Err(ApiError::bad_request(
                        "Cursor sessions only support model and mode settings",
                    ));
                }
            }
            agent if agent.supports_gemini_approval_mode() => {
                if request.sandbox_mode.is_some()
                    || request.approval_policy.is_some()
                    || request.reasoning_effort.is_some()
                    || request.codex_fast_mode.is_some()
                    || request.claude_approval_mode.is_some()
                    || request.claude_effort.is_some()
                    || request.cursor_mode.is_some()
                    || request.opencode_effort.is_some()
                    || request.opencode_mode.is_some()
                {
                    return Err(ApiError::bad_request(
                        "Gemini sessions only support model, geminiApprovalMode and geminiEffort settings",
                    ));
                }
            }
            Agent::Kimi => {
                if request.sandbox_mode.is_some()
                    || request.approval_policy.is_some()
                    || request.reasoning_effort.is_some()
                    || request.codex_fast_mode.is_some()
                    || request.claude_approval_mode.is_some()
                    || request.claude_effort.is_some()
                    || request.cursor_mode.is_some()
                    || request.gemini_approval_mode.is_some()
                    || request.opencode_effort.is_some()
                    || request.opencode_mode.is_some()
                {
                    return Err(ApiError::bad_request(
                        "Kimi sessions only support model, reasoning effort, kimiMode and kimiApprovalMode settings",
                    ));
                }
            }
            agent => {
                if request.model.is_some()
                    || request.sandbox_mode.is_some()
                    || request.approval_policy.is_some()
                    || request.reasoning_effort.is_some()
                    || request.codex_fast_mode.is_some()
                    || request.claude_approval_mode.is_some()
                    || request.claude_effort.is_some()
                    || request.cursor_mode.is_some()
                    || request.gemini_approval_mode.is_some()
                    || request.opencode_effort.is_some()
                    || request.opencode_mode.is_some()
                {
                    return Err(ApiError::bad_request(format!(
                        "{} sessions do not support prompt settings yet",
                        agent.name()
                    )));
                }
            }
        }

        // Checked before any field of the record is written.
        if record.session.agent == Agent::Codex {
            if let Some(refusal) = request
                .sandbox_mode
                .and_then(|sandbox_mode| record.codex_sandbox_change_refusal(sandbox_mode))
            {
                return Err(ApiError::conflict(refusal));
            }
        }

        if let Some(model) = request.model.as_deref() {
            let trimmed = model.trim();
            if trimmed.is_empty() {
                return Err(ApiError::bad_request("session model cannot be empty"));
            }
        }
        let requested_opencode_model = if record.session.agent.supports_opencode_settings() {
            request
                .model
                .as_deref()
                .map(normalize_opencode_model)
                .transpose()
                .map_err(|err| ApiError::bad_request(err.to_string()))?
                .map(|value| {
                    if value == OPENCODE_CONFIG_AUTO {
                        return Ok(value);
                    }
                    if record.session.model_options.is_empty() {
                        return Ok(value);
                    }
                    matching_session_model_option_value(&value, &record.session.model_options)
                        .ok_or_else(|| {
                            ApiError::bad_request(format!(
                                "OpenCode no longer offers model `{value}`"
                            ))
                        })
                })
                .transpose()?
        } else {
            None
        };
        let opencode_model_change_requested = requested_opencode_model
            .as_deref()
            .is_some_and(|model| record.session.opencode_model.as_deref() != Some(model));
        let requested_opencode_effort = if record.session.agent.supports_opencode_settings() {
            request
                .opencode_effort
                .as_deref()
                .map(normalize_opencode_effort)
                .transpose()
                .map_err(|err| ApiError::bad_request(err.to_string()))?
                .map(|value| {
                    if value == OPENCODE_CONFIG_AUTO {
                        return Ok(value);
                    }
                    // Effort lists are model-specific. A combined model+effort
                    // request must be validated by the serialized writer only
                    // after OpenCode advertises the new model's options.
                    if opencode_model_change_requested
                        || record.session.opencode_effort_options.is_empty()
                    {
                        return Ok(value);
                    }
                    matching_session_model_option_value(
                        &value,
                        &record.session.opencode_effort_options,
                    )
                    .ok_or_else(|| {
                        ApiError::bad_request(format!(
                            "OpenCode no longer offers reasoning variant `{value}`"
                        ))
                    })
                })
                .transpose()?
        } else {
            None
        };
        let requested_opencode_mode = if record.session.agent.supports_opencode_settings() {
            request
                .opencode_mode
                .as_deref()
                .map(normalize_opencode_mode)
                .transpose()
                .map_err(|err| ApiError::bad_request(err.to_string()))?
                .map(|value| {
                    if value == OPENCODE_CONFIG_AUTO {
                        return Ok(value);
                    }
                    if opencode_model_change_requested
                        || record.session.opencode_mode_options.is_empty()
                    {
                        return Ok(value);
                    }
                    matching_session_model_option_value(
                        &value,
                        &record.session.opencode_mode_options,
                    )
                    .ok_or_else(|| {
                        ApiError::bad_request(format!("OpenCode no longer offers mode `{value}`"))
                    })
                })
                .transpose()?
        } else {
            None
        };

        match record.session.agent {
            agent if agent.supports_opencode_settings() => {
                let live_handle = match (&record.runtime, record.external_session_id.as_deref()) {
                    (SessionRuntime::Acp(handle), Some(_)) => Some(handle.clone()),
                    _ => None,
                };
                if let Some(mode) = request.opencode_approval_mode {
                    record.session.opencode_approval_mode = Some(mode);
                }
                let changed_model = requested_opencode_model.filter(|model| {
                    record.session.opencode_model.as_deref() != Some(model.as_str())
                });
                let changed_effort = requested_opencode_effort.clone().filter(|effort| {
                    record.session.opencode_effort.as_deref() != Some(effort.as_str())
                });
                let changed_mode = requested_opencode_mode
                    .clone()
                    .filter(|mode| record.session.opencode_mode.as_deref() != Some(mode.as_str()));
                let engram_identity_change_requested = record.engram_mcp_installed.is_some()
                    && (changed_model.is_some() || changed_effort.is_some());
                if engram_identity_change_requested {
                    force_engram_process_rotation = true;
                    if let Some(model) = changed_model {
                        record.session.opencode_model = Some(model.clone());
                        if model != OPENCODE_CONFIG_AUTO {
                            record.session.model = model;
                        }
                    }
                    if let Some(effort) = changed_effort {
                        record.session.opencode_effort = Some(effort);
                    }
                    if let Some(mode) = changed_mode {
                        record.session.opencode_mode = Some(mode);
                    }
                } else if let Some(handle) = live_handle
                    && (changed_model.is_some()
                        || changed_effort.is_some()
                        || changed_mode.is_some())
                {
                    let selections = if changed_model.is_some() {
                        // Model changes can replace both dependent option
                        // lists. Re-apply the existing explicit authority even
                        // when the request did not change its stored string.
                        OpenCodeConfigSelections {
                            model: changed_model,
                            effort: requested_opencode_effort
                                .or_else(|| record.session.opencode_effort.clone()),
                            mode: requested_opencode_mode
                                .or_else(|| record.session.opencode_mode.clone()),
                        }
                    } else {
                        OpenCodeConfigSelections {
                            model: None,
                            effort: changed_effort,
                            mode: changed_mode,
                        }
                    };
                    opencode_config_update = Some((handle, selections));
                } else {
                    if let Some(model) = changed_model {
                        record.session.opencode_model = Some(model.clone());
                        if model != OPENCODE_CONFIG_AUTO {
                            record.session.model = model;
                        }
                    }
                    if let Some(effort) = changed_effort {
                        record.session.opencode_effort = Some(effort);
                    }
                    if let Some(mode) = changed_mode {
                        record.session.opencode_mode = Some(mode.clone());
                    }
                }
            }
            agent if agent.supports_codex_prompt_settings() => {
                // Metadata-only updates (name/role) must not normalize or
                // rewrite stored Codex model/effort settings or rotate an
                // installed Engram runtime identity.
                let codex_provider_setting_requested = requested_model.is_some()
                    || request.reasoning_effort.is_some()
                    || request.codex_fast_mode.is_some()
                    || request.sandbox_mode.is_some()
                    || request.approval_policy.is_some();
                if codex_provider_setting_requested {
                    let next_model = requested_model
                        .clone()
                        .unwrap_or_else(|| record.session.model.clone());
                    let model_changed = next_model != record.session.model;
                    let next_model_supports_fast =
                        codex_model_supports_fast(&next_model, &record.session.model_options);
                    let actively_enabling_fast =
                        request.codex_fast_mode == Some(true) && !record.session.codex_fast_mode;
                    if actively_enabling_fast && !next_model_supports_fast {
                        if record.session.model_options.is_empty() {
                            return Err(ApiError::bad_request(
                                "refresh models before enabling Fast mode",
                            ));
                        } else {
                            return Err(ApiError::bad_request(format!(
                                "model `{next_model}` does not advertise Codex Fast mode"
                            )));
                        }
                    }
                    let next_fast_mode = match request.codex_fast_mode {
                        Some(true) if model_changed && !record.session.model_options.is_empty() => {
                            // A client may carry a previously enabled Fast value
                            // with a stale catalog snapshot. The current server
                            // catalog owns model capability: switch the model and
                            // safely clear Fast instead of rejecting the whole
                            // settings request for an authority the user did not
                            // explicitly change.
                            next_model_supports_fast
                        }
                        Some(enabled) => enabled,
                        None if model_changed && !record.session.model_options.is_empty() => {
                            record.session.codex_fast_mode && next_model_supports_fast
                        }
                        None => record.session.codex_fast_mode,
                    };
                    let next_reasoning_effort = request
                        .reasoning_effort
                        .unwrap_or(record.codex_reasoning_effort);
                    let normalized_reasoning_effort = normalized_codex_reasoning_effort(
                        &next_model,
                        next_reasoning_effort,
                        &record.session.model_options,
                    );
                    if request.reasoning_effort.is_some() {
                        if let Some(normalized_reasoning_effort) = normalized_reasoning_effort {
                            if normalized_reasoning_effort != next_reasoning_effort {
                                if let Some(option) =
                                    codex_model_option(&next_model, &record.session.model_options)
                                {
                                    return Err(ApiError::bad_request(format!(
                                        "model `{}` does not support `{}` reasoning effort; choose {}",
                                        option.label,
                                        next_reasoning_effort.as_api_value(),
                                        format_codex_reasoning_efforts(
                                            &option.supported_reasoning_efforts
                                        )
                                    )));
                                }
                            }
                        }
                    }
                    if let Some(model) = requested_model.as_deref() {
                        if record.session.model != model {
                            record.session.model = model.to_owned();
                        }
                    }
                    record.session.codex_fast_mode = next_fast_mode;
                    if let Some(sandbox_mode) = request.sandbox_mode {
                        let profile_before = record.shared_codex_profile();
                        record.codex_sandbox_mode = sandbox_mode;
                        record.session.sandbox_mode = Some(sandbox_mode);
                        // A session without a thread creates it on the app-server
                        // its sandbox needs; one attached to the other profile's
                        // app-server starts on the right one at its next turn.
                        if record.external_session_id.is_none()
                            && record.shared_codex_profile() != profile_before
                            && matches!(record.runtime, SessionRuntime::Codex(_))
                        {
                            record.runtime_reset_required = true;
                        }
                    }
                    if let Some(approval_policy) = request.approval_policy {
                        if codex_root
                            && (record.codex_approval_policy == CodexApprovalPolicy::Never)
                                != (approval_policy == CodexApprovalPolicy::Never)
                            && matches!(record.runtime, SessionRuntime::Codex(_))
                        {
                            // Refresh thread-scoped approvals before the next turn,
                            // without fencing the current turn's live interactions.
                            record.codex_mcp_config_refresh_pending = true;
                        }
                        record.codex_approval_policy = approval_policy;
                        record.session.approval_policy = Some(approval_policy);
                    }
                    if let Some(reasoning_effort) = request.reasoning_effort {
                        record.codex_reasoning_effort = reasoning_effort;
                        record.session.reasoning_effort = Some(reasoning_effort);
                    } else if let Some(normalized_reasoning_effort) = normalized_reasoning_effort {
                        if record.codex_reasoning_effort != normalized_reasoning_effort {
                            record.codex_reasoning_effort = normalized_reasoning_effort;
                            record.session.reasoning_effort = Some(normalized_reasoning_effort);
                        }
                    }
                }
            }
            agent if agent.supports_claude_approval_mode() => {
                let should_restart_for_effort =
                    request.claude_effort.is_some_and(|claude_effort| {
                        record.session.claude_effort != Some(claude_effort)
                    });
                if should_restart_for_effort {
                    record.runtime_reset_required = true;
                }
                if let Some(model) = requested_model.as_deref() {
                    if record.session.model != model {
                        record.session.model = model.to_owned();
                        if should_restart_for_effort {
                            record.runtime_reset_required = true;
                        } else if let SessionRuntime::Claude(handle) = &record.runtime {
                            if claude_cli_model_arg(model).is_some() {
                                claude_model_update = Some((handle.clone(), model.to_owned()));
                            } else {
                                record.runtime_reset_required = true;
                            }
                        }
                    }
                }
                if let Some(claude_approval_mode) = request.claude_approval_mode {
                    record.session.claude_approval_mode = Some(claude_approval_mode);
                    if let SessionRuntime::Claude(handle) = &record.runtime {
                        claude_permission_mode_update = Some((
                            handle.clone(),
                            claude_approval_mode
                                .session_cli_permission_mode()
                                .to_owned(),
                        ));
                    }
                }
                if let Some(claude_effort) = request.claude_effort {
                    record.session.claude_effort = Some(claude_effort);
                }
            }
            agent if agent.supports_cursor_mode() => {
                if let Some(model) = requested_model.as_deref() {
                    if record.session.model != model {
                        record.session.model = model.to_owned();
                        if let (SessionRuntime::Acp(handle), Some(external_session_id)) =
                            (&record.runtime, record.external_session_id.as_deref())
                        {
                            acp_config_updates.push((
                                handle.clone(),
                                json_rpc_request_message(
                                    Uuid::new_v4().to_string(),
                                    "session/set_config_option",
                                    json!({
                                        "sessionId": external_session_id,
                                        "configId": "model",
                                        "value": model,
                                    }),
                                ),
                            ));
                        }
                    }
                }
                if let Some(cursor_mode) = request.cursor_mode {
                    if record.session.cursor_mode != Some(cursor_mode) {
                        record.session.cursor_mode = Some(cursor_mode);
                        if let (SessionRuntime::Acp(handle), Some(external_session_id)) =
                            (&record.runtime, record.external_session_id.as_deref())
                        {
                            acp_config_updates.push((
                                handle.clone(),
                                json_rpc_request_message(
                                    Uuid::new_v4().to_string(),
                                    "session/set_config_option",
                                    json!({
                                        "sessionId": external_session_id,
                                        "configId": "mode",
                                        "value": cursor_mode.as_acp_value(),
                                    }),
                                ),
                            ));
                        }
                    }
                }
            }
            agent if agent.supports_gemini_approval_mode() => {
                if let Some(model) = requested_model.as_deref() {
                    if record.session.model != model {
                        record.session.model = model.to_owned();
                        record.session.gemini_reasoning.clear_observation();
                    }
                }
                if let Some(effort) = gemini_effort {
                    record.session.gemini_reasoning.requested = Some(effort);
                }
                if let Some(gemini_approval_mode) = request.gemini_approval_mode {
                    if record.session.gemini_approval_mode != Some(gemini_approval_mode) {
                        record.runtime_reset_required = true;
                    }
                    record.session.gemini_approval_mode = Some(gemini_approval_mode);
                }
            }
            Agent::Kimi => {
                if let Some(model) = requested_model.as_deref() {
                    if record.session.model != model {
                        record.session.model = model.to_owned();
                        // Thinking choices belong to the selected model. Keep
                        // explicit intent, but never validate against the old catalog.
                        record.session.kimi_effort_options.clear();
                        record.session.kimi_current_effort = None;
                        // The fresh runtime has not reported or acknowledged a
                        // mode yet; the next prompt's mode ACK shows it again.
                        record.session.kimi_current_mode = None;
                        // Resume the same conversation in a fresh runtime, then
                        // require the model setter ACK before the next prompt.
                        record.runtime_reset_required = true;
                    }
                }
                if let Some(effort) = request.kimi_effort {
                    // Applied and acknowledged before every prompt. Unlike model
                    // changes this needs no restart unless an installed Engram
                    // descriptor's immutable actor context changes below.
                    record.session.kimi_effort = (effort != "auto").then_some(effort);
                }
                if let Some(mode) = request.kimi_mode {
                    // Applied and acknowledged before every prompt, like effort.
                    record.session.kimi_mode = Some(mode);
                }
                if let Some(mode) = request.kimi_approval_mode {
                    // TermAl's own policy: read under the state lock on every
                    // permission request, so it needs no runtime message.
                    record.session.kimi_approval_mode = Some(mode);
                }
            }
            _ => {}
        }

        // Apply validated name/role only after every fallible synchronous
        // validation above has succeeded, so rejected mixed requests never
        // leave uncommitted in-memory name or role mutations.
        if let Some(name) = requested_name {
            record.session.name = name;
        }
        if let Some(role) = requested_role {
            record.session.role = role;
        }

        let engram_process_identity_changed =
            previous_engram_process_identity.is_some_and(|previous| {
                previous
                    != (
                        engram_seat_id(&engram_developer_name, &record.session),
                        engram_actor_context(&record.session),
                    )
            });
        if force_engram_process_rotation || engram_process_identity_changed {
            // The descriptor supplied to the current agent process and its MCP
            // child is immutable. Do not hot-apply a model/config update that
            // would make session state disagree with that frozen identity.
            record.runtime_reset_required = true;
            record.engram.invalidate_context_nudge();
            claude_model_update = None;
            acp_config_updates.clear();
            opencode_config_update = None;
        }

        self.commit_locked(&mut inner).map_err(|err| {
            ApiError::internal(format!("failed to persist session state: {err:#}"))
        })?;
        let snapshot = opencode_config_update
            .is_none()
            .then(|| self.immutable_state_snapshot_locked(&inner));
        drop(inner);

        if recover_mcp_approvals
            && let Some(recovered) = self.recover_codex_mcp_tool_approvals(session_id)?
        {
            return Ok(recovered);
        }
        if let Some((handle, model)) = claude_model_update {
            let _ = handle.input_tx.send(ClaudeRuntimeCommand::SetModel(model));
        }
        if let Some((handle, permission_mode)) = claude_permission_mode_update {
            let _ = handle
                .input_tx
                .send(ClaudeRuntimeCommand::SetPermissionMode(permission_mode));
        }
        for (handle, request) in acp_config_updates {
            let _ = handle
                .input_tx
                .send(AcpRuntimeCommand::JsonRpcMessage(request));
        }

        let Some((handle, selections)) = opencode_config_update else {
            return Ok(snapshot
                .expect("immutable cut captured when no OpenCode config update is pending")
                .materialize());
        };
        const REQUEST_TIMEOUT_SECONDS: u64 = 55;
        const RESPONSE_HANDOFF_SLACK_SECONDS: u64 = 1;
        const REQUEST_TIMEOUT: Duration = Duration::from_secs(REQUEST_TIMEOUT_SECONDS);
        const EXECUTION_TIMEOUT: Duration =
            Duration::from_secs(REQUEST_TIMEOUT_SECONDS - RESPONSE_HANDOFF_SLACK_SECONDS);
        let request_started_at = std::time::Instant::now();
        let deadline = request_started_at + REQUEST_TIMEOUT;
        let execution_deadline = request_started_at + EXECUTION_TIMEOUT;
        let (started_tx, started_rx) = mpsc::channel();
        let (proceed_tx, proceed_rx) = mpsc::channel();
        let (response_tx, response_rx) = mpsc::channel();
        handle
            .input_tx
            .send(AcpRuntimeCommand::ApplyOpenCodeConfig {
                selections,
                execution_deadline,
                started_tx,
                proceed_rx,
                response_tx,
            })
            .map_err(|err| {
                ApiError::internal(format!(
                    "failed to queue acknowledged OpenCode config update: {err}"
                ))
            })?;
        let scheduling_budget = deadline
            .saturating_duration_since(std::time::Instant::now())
            .min(Duration::from_secs(5));
        match started_rx.recv_timeout(scheduling_budget) {
            Ok(()) => {
                proceed_tx.send(()).map_err(|_| {
                    ApiError::internal(
                        "OpenCode runtime closed before the config update could proceed",
                    )
                })?;
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                return Err(ApiError::conflict(
                    "OpenCode runtime remained busy before the config update could start; retry the setting change",
                ));
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                return Err(ApiError::internal(
                    "OpenCode runtime closed before the config update could start",
                ));
            }
        }

        // The writer receives an execution deadline one second earlier than
        // this response deadline. Its three 15-second acknowledgements plus a
        // four-second model-options notification fit after the bounded
        // five-second scheduling window, while the reserved second prevents a
        // completed/expired writer result from racing the API timeout.
        let acknowledgement_budget = deadline.saturating_duration_since(std::time::Instant::now());
        match response_rx.recv_timeout(acknowledgement_budget) {
            Ok(Ok(())) => Ok(self.snapshot()),
            Ok(Err(detail)) => Err(ApiError::conflict(format!(
                "OpenCode rejected the config update: {detail}"
            ))),
            Err(err) => Err(ApiError::internal(format!(
                "timed out waiting for OpenCode config acknowledgement: {err}"
            ))),
        }
    }

    /// Asks the agent runtime for its current model list and syncs the
    /// returned `SessionModelOption`s onto the session record. Invoked
    /// when the UI opens the model picker.
    ///
    /// Three handshake paths:
    /// - Codex: sends `CodexRuntimeCommand::RefreshModelList` which
    ///   drives the paginated `model/list` JSON-RPC walk (see
    ///   `fire_codex_model_list_page`), waiting up to 30s for the
    ///   accumulated result.
    /// - Claude CLI (native, not ACP): kills and re-spawns the runtime
    ///   with a response channel so the initialize NDJSON's
    ///   `response.response.models` array is parsed by
    ///   `claude_model_options` and forwarded back.
    /// - ACP agents: Cursor/Gemini reuse the existing runtime (or spawn one);
    ///   OpenCode/Kimi reconnect to obtain an authoritative catalog. Each sends
    ///   `AcpRuntimeCommand::RefreshSessionConfig`, which re-triggers
    ///   the session-setup path that emits model options on first
    ///   creation. Kimi discovery does not apply saved model intent; prompt
    ///   admission validates that separately after resume.
    ///
    /// All three paths honour `runtime_reset_required` by tearing down
    /// the current runtime before refreshing. Remote-hosted sessions
    /// proxy the entire call unchanged. Local sessions return `409 Conflict`
    /// while Active/Approval/Stopping or while a Stop/revocation owner holds
    /// the runtime fence, preventing replacement during teardown.
    pub(crate) fn refresh_session_model_options(
        &self,
        session_id: &str,
    ) -> std::result::Result<StateResponse, ApiError> {
        let refresh_started_at = std::time::Instant::now();
        if self.remote_session_target(session_id)?.is_some() {
            return self.proxy_remote_refresh_session_model_options(session_id);
        }
        self.refresh_engram_project_declaration_for_session_off_lock(session_id);
        self.prepare_dedicated_runtime_reset_off_lock(session_id, true)
            .map_err(|error| {
                ApiError::conflict(format!(
                    "failed preparing dedicated model refresh: {error:#}"
                ))
            })?;
        let mut inner = self.inner.lock().expect("state mutex poisoned");
        let index = inner
            .find_visible_session_index(session_id)
            .ok_or_else(|| ApiError::not_found("session not found"))?;
        if let Some(detail) = inner.sessions[index].runtime.dedicated_cleanup_failure() {
            return Err(ApiError::conflict(format!(
                "{detail}; Stop or Delete must finish cleanup before model refresh"
            )));
        }
        if inner.sessions[index].dedicated_predecessor_pending() {
            return Err(ApiError::conflict(
                "previous runtime cleanup remains pending",
            ));
        }
        if inner.sessions[index].runtime_stop_in_progress
            || matches!(
                inner.sessions[index].session.status,
                SessionStatus::Active | SessionStatus::Approval | SessionStatus::Stopping
            )
        {
            return Err(ApiError::conflict(
                "session model options cannot be refreshed while the session is active or stopping",
            ));
        }
        let agent = inner.sessions[index].session.agent;
        let read_only_git = session_is_read_only_delegation_child_locked(&inner, session_id);
        let project_environment = AppliedProjectEnvironment {
            values: project_environment_for_session_locked(&inner, session_id),
        };
        let engram_mcp = engram_mcp_runtime_config_for_session_locked(&inner, session_id);
        let host_mcp_servers_only =
            session_is_acceptance_evaluator_child_locked(&inner, session_id);
        let record = inner
            .session_mut_by_index(index)
            .expect("session index should be valid");
        if agent == Agent::Claude {
            if crate::prompt_queue::wait_delivery::quarantined_wait(record) {
                return Err(ApiError::conflict(
                    "Claude cleanup changed during model refresh. Retry the refresh.",
                ));
            }
            if record.runtime_reset_required {
                if let SessionRuntime::Claude(handle) = &record.runtime {
                    handle.kill_for_locked_reset().map_err(|err| {
                        ApiError::internal(format!(
                            "failed to restart Claude session runtime: {err:#}"
                        ))
                    })?;
                }
                record.clear_runtime();
                record.pending_claude_approvals.clear();
                record.pending_claude_user_inputs.clear();
                record.clear_runtime_reset();
            }

            match &record.runtime {
                SessionRuntime::Acp(_) => {
                    return Err(ApiError::internal(
                        "unexpected ACP runtime attached to Claude session",
                    ));
                }
                SessionRuntime::Codex(_) => {
                    return Err(ApiError::internal(
                        "unexpected Codex runtime attached to Claude session",
                    ));
                }
                SessionRuntime::Claude(handle) => {
                    handle.kill_for_locked_reset().map_err(|err| {
                        ApiError::internal(format!(
                            "failed to restart Claude session runtime: {err:#}"
                        ))
                    })?;
                    record.clear_runtime();
                    record.pending_claude_approvals.clear();
                    record.pending_claude_user_inputs.clear();
                }
                SessionRuntime::None => {}
            }

            let (response_tx, response_rx) =
                mpsc::channel::<std::result::Result<Vec<SessionModelOption>, String>>();
            let delegation_mcp_config = self
                .termal_delegation_mcp_claude_config_json_with_engram(
                    session_id,
                    engram_mcp.as_ref().map(|config| &config.stdio),
                )
                .map_err(|err| {
                    ApiError::internal(format!(
                        "failed to build Claude delegation MCP config: {err:#}"
                    ))
                })?;
            let root_session_role = (!record.hidden
                && record.is_local_session()
                && record.session.parent_delegation_id.is_none())
            .then(|| record.session.role.as_deref());
            let handle = spawn_claude_runtime_with_environment(
                self.clone(),
                record.session.id.clone(),
                record.session.workdir.clone(),
                record.session.model.clone(),
                record
                    .session
                    .claude_approval_mode
                    .unwrap_or_else(default_claude_approval_mode),
                record
                    .session
                    .claude_effort
                    .unwrap_or_else(default_claude_effort),
                record.external_session_id.clone(),
                delegation_mcp_config,
                engram_mcp.as_ref().map(|config| &config.stdio),
                host_mcp_servers_only,
                Some(response_tx),
                &project_environment,
                read_only_git,
                root_session_role,
            )
            .map_err(|err| {
                ApiError::internal(format!(
                    "failed to start persistent Claude session: {err:#}"
                ))
            })?;
            record.runtime = SessionRuntime::Claude(handle);
            record.project_environment = project_environment;
            record.register_dedicated_runtime();
            record.engram_mcp_installed = engram_mcp.map(|config| config.installed);
            drop(inner);

            let model_options = match response_rx.recv_timeout(Duration::from_secs(30)) {
                Ok(Ok(model_options)) => model_options,
                Ok(Err(detail)) => {
                    return Err(ApiError::internal(format!(
                        "failed to refresh Claude model options: {detail}"
                    )));
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    return Err(ApiError::internal(
                        "timed out refreshing Claude model options".to_owned(),
                    ));
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(ApiError::internal(
                        "Claude model refresh did not return a result".to_owned(),
                    ));
                }
            };

            self.sync_session_model_options(session_id, None, model_options)
                .map_err(|err| {
                    ApiError::internal(format!("failed to sync Claude model options: {err:#}"))
                })?;
            return Ok(self.snapshot());
        }

        if agent == Agent::Codex {
            if record.runtime_reset_required {
                if let SessionRuntime::Codex(handle) = &record.runtime {
                    if let Some(shared_session) = &handle.shared_session {
                        shared_session.detach();
                    } else {
                        handle.kill().map_err(|err| {
                            ApiError::internal(format!(
                                "failed to restart Codex session runtime: {err:#}"
                            ))
                        })?;
                    }
                }
                record.clear_runtime();
                record.pending_codex_approvals.clear();
                record.pending_codex_user_inputs.clear();
                record.pending_codex_mcp_elicitations.clear();
                record.pending_codex_app_requests.clear();
                record.clear_runtime_reset();
            }

            let input_tx = match &record.runtime {
                SessionRuntime::Codex(handle) => handle.input_tx.clone(),
                SessionRuntime::Acp(_) => {
                    return Err(ApiError::internal(
                        "unexpected ACP runtime attached to Codex session",
                    ));
                }
                SessionRuntime::Claude(_) => {
                    return Err(ApiError::internal(
                        "unexpected Claude runtime attached to Codex session",
                    ));
                }
                // The catalog belongs to the profile, not to a thread: a
                // delegation child without a runtime asks its profile's
                // shared server and attaches nothing, so no app-server of
                // its own is started that no later transition would end.
                SessionRuntime::None
                    if CodexServerOwnership::of_record(record)
                        == CodexServerOwnership::Delegation =>
                {
                    self.shared_codex_runtime_for(record.shared_codex_profile())
                        .map_err(|err| {
                            ApiError::internal(format!(
                                "failed to start the shared Codex app-server: {err:#}"
                            ))
                        })?
                        .input_tx
                }
                SessionRuntime::None => {
                    let profile = record.shared_codex_profile();
                    let handle = spawn_codex_runtime_owned_by(
                        self.clone(),
                        record.session.id.clone(),
                        record.session.workdir.clone(),
                        profile,
                        CodexServerOwnership::of_record(record),
                    )
                    .map_err(|err| {
                        ApiError::internal(format!(
                            "failed to start persistent Codex session: {err:#}"
                        ))
                    })?;
                    record.runtime = SessionRuntime::Codex(handle.clone());
                    record.attach_to_shared_codex_profile(profile);
                    handle.input_tx
                }
            };
            drop(inner);

            let (response_tx, response_rx) =
                mpsc::channel::<std::result::Result<Vec<SessionModelOption>, String>>();
            input_tx
                .send(CodexRuntimeCommand::RefreshModelList { response_tx })
                .map_err(|err| {
                    ApiError::internal(format!("failed to queue Codex model refresh: {err}"))
                })?;

            let model_options = match response_rx.recv_timeout(Duration::from_secs(30)) {
                Ok(Ok(model_options)) => model_options,
                Ok(Err(detail)) => {
                    return Err(ApiError::internal(format!(
                        "failed to refresh Codex model options: {detail}"
                    )));
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    return Err(ApiError::internal(
                        "timed out refreshing Codex model options".to_owned(),
                    ));
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(ApiError::internal(
                        "Codex model refresh did not return a result".to_owned(),
                    ));
                }
            };

            self.sync_session_model_options(session_id, None, model_options)
                .map_err(|err| {
                    ApiError::internal(format!("failed to sync Codex model options: {err:#}"))
                })?;
            return Ok(self.snapshot());
        }

        let expected_acp_agent = agent.acp_runtime().ok_or_else(|| {
            ApiError::bad_request(format!(
                "{} sessions do not expose live model options",
                agent.name()
            ))
        })?;
        let gemini_budget = (agent == Agent::Gemini).then(|| {
            Arc::new(GeminiRefreshBudget::new(
                refresh_started_at + GEMINI_MODEL_REFRESH_TIMEOUT,
            ))
        });
        if let Some(budget) = &gemini_budget {
            budget
                .remaining()
                .map_err(|err| ApiError::internal(err.to_string()))?;
        }

        if record.runtime_reset_required {
            if let SessionRuntime::Acp(handle) = &record.runtime {
                handle.kill_for_locked_reset().map_err(|err| {
                    ApiError::internal(format!(
                        "failed to restart {} session runtime: {err:#}",
                        agent.name()
                    ))
                })?;
            }
            record.clear_runtime();
            record.pending_acp_approvals.clear();
            record.pending_acp_approval_order.clear();
            record.clear_runtime_reset();
        }

        // ACP has no standalone "get config options" request. For OpenCode and Kimi,
        // refresh therefore performs a controlled runtime restart and resumes
        // the persisted external session on the new connection. That fresh
        // handshake is the authoritative source of configOptions; queueing the
        // setup command on an already-ready runtime would be a false-success
        // no-op because `ensure_acp_session_ready` returns immediately.
        if matches!(agent, Agent::OpenCode | Agent::Kimi) {
            match &record.runtime {
                SessionRuntime::Acp(handle) if handle.agent == expected_acp_agent => {
                    handle.kill_for_locked_reset().map_err(|err| {
                        ApiError::internal(format!(
                            "failed to restart {} session runtime for model refresh: {err:#}",
                            agent.name()
                        ))
                    })?;
                    record.clear_runtime();
                    record.pending_acp_approvals.clear();
                    record.pending_acp_approval_order.clear();
                }
                SessionRuntime::Acp(_) => {
                    return Err(ApiError::internal(format!(
                        "unexpected ACP runtime attached to {} session",
                        agent.name()
                    )));
                }
                SessionRuntime::Claude(_) | SessionRuntime::Codex(_) => {
                    return Err(ApiError::internal(format!(
                        "unexpected non-ACP runtime attached to {} session",
                        agent.name()
                    )));
                }
                SessionRuntime::None => {}
            }
        }

        let handle = match &record.runtime {
            SessionRuntime::Acp(handle) if handle.agent == expected_acp_agent => handle.clone(),
            SessionRuntime::Acp(_) => {
                return Err(ApiError::internal(
                    "unexpected ACP runtime attached to session",
                ));
            }
            SessionRuntime::Claude(_) => {
                return Err(ApiError::internal(
                    "unexpected Claude runtime attached to ACP session",
                ));
            }
            SessionRuntime::Codex(_) => {
                return Err(ApiError::internal(
                    "unexpected Codex runtime attached to ACP session",
                ));
            }
            SessionRuntime::None => {
                let session_role = (!record.hidden
                    && record.is_local_session()
                    && record.session.parent_delegation_id.is_none())
                .then(|| record.session.role.as_deref())
                .flatten();
                let handle = self
                    .start_acp_runtime_for_turn(
                        record.session.id.clone(),
                        record.session.workdir.clone(),
                        expected_acp_agent,
                        record.session.gemini_approval_mode,
                        engram_mcp.as_ref().map(|config| &config.stdio),
                        &project_environment,
                        read_only_git,
                        session_role,
                    )
                    .map_err(|err| {
                        ApiError::internal(format!(
                            "failed to start persistent {} session: {err:#}",
                            agent.name()
                        ))
                    })?;
                record.runtime = SessionRuntime::Acp(handle.clone());
                record.project_environment = project_environment;
                record.register_dedicated_runtime();
                record.engram_mcp_installed =
                    engram_mcp.as_ref().map(|config| config.installed.clone());
                handle
            }
        };

        let command = AcpPromptCommand {
            cwd: record.session.workdir.clone(),
            cursor_mode: record.session.cursor_mode,
            model: record
                .session
                .opencode_model
                .clone()
                .unwrap_or_else(|| record.session.model.clone()),
            opencode_effort: record.session.opencode_effort.clone(),
            opencode_mode: record.session.opencode_mode.clone(),
            prompt: String::new(),
            resume_session_id: record.external_session_id.clone(),
        };
        drop(inner);

        let (response_tx, response_rx) = mpsc::channel();
        if let Some(budget) = &gemini_budget {
            budget
                .remaining()
                .map_err(|err| ApiError::internal(err.to_string()))?;
        }
        handle
            .input_tx
            .send(AcpRuntimeCommand::RefreshSessionConfig {
                command,
                response_tx: AcpConfigRefreshReply {
                    tx: response_tx,
                    gemini_budget: gemini_budget.clone(),
                },
            })
            .map_err(|err| {
                ApiError::internal(format!(
                    "failed to queue {} model refresh: {err}",
                    agent.name()
                ))
            })?;

        let refresh_timeout = if let Some(budget) = &gemini_budget {
            budget.remaining().unwrap_or_default()
        } else if agent == Agent::Kimi {
            KIMI_MODEL_REFRESH_TIMEOUT
        } else {
            Duration::from_secs(30)
        };
        let mut result = response_rx.recv_timeout(refresh_timeout);
        if matches!(&result, Err(mpsc::RecvTimeoutError::Timeout))
            && gemini_budget
                .as_ref()
                .is_some_and(|budget| !budget.expire())
        {
            // The writer admitted terminal publication before expiration.
            // Return its actual outcome instead of racing it with a timeout.
            result = response_rx
                .recv()
                .map_err(|_| mpsc::RecvTimeoutError::Disconnected);
        }
        match result {
            Ok(Ok(())) => Ok(self.snapshot()),
            Ok(Err(AcpConfigRefreshError::Deferred)) => Err(ApiError::conflict(
                "Gemini session settings or turn state changed before model refresh",
            )),
            Ok(Err(AcpConfigRefreshError::Failed(detail))) => Err(ApiError::internal(format!(
                "failed to refresh {} model options: {detail}",
                agent.name()
            ))),
            Err(mpsc::RecvTimeoutError::Timeout) => Err(ApiError::internal(format!(
                "timed out refreshing {} model options",
                agent.name()
            ))),
            Err(mpsc::RecvTimeoutError::Disconnected) => Err(ApiError::internal(format!(
                "{} model refresh did not return a result",
                agent.name()
            ))),
        }
    }
}
