// Settings payloads: a project's Engram settings request and its
// verification response, the host's Engram settings, app settings, and
// registering or acting on an SSH remote. Does not own Telegram settings
// (telegram.rs) or session settings (sessions.rs). New file, split from
// wire.rs.

use crate::acceptance::AcceptanceEvaluatorDefaults;
use crate::engram::host_adapter::{EngramProjectSettings, default_engram_execution_observability};
use crate::turns::RemoteConfig;
use crate::wire::agents::{
    ClaudeApprovalMode, ClaudeEffortLevel, CodexApprovalPolicy, CodexReasoningEffort,
    CodexSandboxMode, GeminiApprovalMode, KimiApprovalMode, OpenCodeApprovalMode,
};
use serde::{Deserialize, Serialize};

/// Patches one project's Engram host-adapter configuration. The route is
/// intentionally project-scoped so Engram is never enabled globally by
/// accident, and a project can be disabled immediately without a restart.
#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct UpdateProjectEngramSettingsRequest {
    #[serde(default)]
    pub(crate) acceptance_evaluation: Option<AcceptanceEvaluatorDefaults>,
    #[serde(default)]
    pub(crate) enabled: bool,
    /// Absent keeps the project's stored choice: an update that does not name
    /// it, such as Disable, never turns observations back on.
    #[serde(default)]
    pub(crate) execution_observability: Option<bool>,
    #[serde(default)]
    pub(crate) binary_path: Option<String>,
    #[serde(default)]
    pub(crate) home: Option<String>,
    #[serde(default)]
    pub(crate) deadline_ms: Option<u64>,
}

/// Redacted, non-mutating verification result for the project Engram settings
/// UI.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct VerifyProjectEngramSettingsResponse {
    pub(crate) verified: bool,
    pub(crate) binary_path: String,
    pub(crate) home: String,
    pub(crate) project_id: String,
    pub(crate) database: String,
    pub(crate) ready: bool,
    pub(crate) full_audit: &'static str,
    pub(crate) host_path_status: String,
    pub(crate) elapsed_ms: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) errors: Vec<String>,
}

/// Updates the machine-scoped Engram principal, executable, and home.
/// Repository declaration and per-project tier selection remain separate
/// concerns.
#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct UpdateEngramHostSettingsRequest {
    pub(crate) developer_name: String,
    pub(crate) binary_path: String,
    pub(crate) home: String,
}

impl UpdateProjectEngramSettingsRequest {
    /// Whether the request leaves Execution Observability as the project has
    /// it stored.
    pub(crate) fn keeps_stored_observability(&self) -> bool {
        self.execution_observability.is_none()
    }

    /// The settings the request names. An absent Execution Observability
    /// takes the stored record's default here; an update replaces it with the
    /// project's stored choice (`keeps_stored_observability`).
    pub(crate) fn into_settings(self) -> EngramProjectSettings {
        EngramProjectSettings {
            acceptance_evaluation: self.acceptance_evaluation,
            enabled: self.enabled,
            execution_observability: self
                .execution_observability
                .unwrap_or_else(default_engram_execution_observability),
            binary_path: self.binary_path,
            home: self.home,
            authority_store_key: None,
            deadline_ms: self.deadline_ms,
        }
    }
}

/// Represents the update app settings request payload.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct UpdateAppSettingsRequest {
    #[serde(default)]
    pub(crate) default_kimi_approval_mode: Option<KimiApprovalMode>,
    /// `auto` (the CLI's current value) or an effort value; copied onto new
    /// Kimi sessions when they are created.
    #[serde(default)]
    pub(crate) default_kimi_effort: Option<String>,
    pub(crate) default_gemini_approval_mode: Option<GeminiApprovalMode>,
    pub(crate) default_gemini_effort: Option<String>,
    #[serde(rename = "defaultOpenCodeApprovalMode")]
    pub(crate) default_opencode_approval_mode: Option<OpenCodeApprovalMode>,
    pub(crate) default_codex_model: Option<String>,
    pub(crate) default_codex_sandbox_mode: Option<CodexSandboxMode>,
    pub(crate) default_codex_approval_policy: Option<CodexApprovalPolicy>,
    pub(crate) default_claude_model: Option<String>,
    pub(crate) default_cursor_model: Option<String>,
    pub(crate) default_gemini_model: Option<String>,
    pub(crate) default_kimi_model: Option<String>,
    #[serde(rename = "defaultOpenCodeModel")]
    pub(crate) default_opencode_model: Option<String>,
    pub(crate) default_codex_reasoning_effort: Option<CodexReasoningEffort>,
    pub(crate) default_claude_approval_mode: Option<ClaudeApprovalMode>,
    pub(crate) default_claude_effort: Option<ClaudeEffortLevel>,
    pub(crate) remotes: Option<Vec<RemoteConfig>>,
}

/// Request payload for registering an existing TermAl checkout on an SSH remote.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RemoteRegisterRequest {
    pub(crate) source_path: String,
}

/// Response payload for one-shot SSH remote lifecycle actions.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RemoteActionResponse {
    pub(crate) remote_id: String,
    pub(crate) action: String,
    pub(crate) message: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub(crate) stdout: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub(crate) stderr: String,
}
