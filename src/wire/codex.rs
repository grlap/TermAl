// Codex-specific payloads: the thread rollback request, the shared Codex
// state with its notices and rate limits, and the MCP server status
// response. Does not own Codex's approval, sandbox and effort enums
// (agents.rs). New file, split from wire.rs.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Represents the Codex thread rollback request payload.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CodexThreadRollbackRequest {
    #[serde(default = "default_codex_thread_rollback_turns")]
    pub(crate) num_turns: usize,
}

/// Returns the default Codex thread rollback turns.
fn default_codex_thread_rollback_turns() -> usize {
    1
}

/// Maximum number of Codex notices retained in state and sent over SSE.
pub(crate) const CODEX_NOTICE_CAP: usize = 5;

/// Tracks Codex state.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CodexState {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) rate_limits: Option<CodexRateLimits>,
    /// Most-recent-first Codex notices, capped at [`CODEX_NOTICE_CAP`] by
    /// `AppState::note_codex_notice`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) notices: Vec<CodexNotice>,
}

impl CodexState {
    /// Returns whether empty.
    pub(crate) fn is_empty(&self) -> bool {
        self.rate_limits.is_none() && self.notices.is_empty()
    }
}

/// Enumerates Codex notice kinds.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum CodexNoticeKind {
    ConfigWarning,
    DeprecationNotice,
    RuntimeNotice,
}

/// Defines the Codex notice level variants.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum CodexNoticeLevel {
    Info,
    Warning,
}

/// Represents Codex notice.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CodexNotice {
    pub(crate) kind: CodexNoticeKind,
    pub(crate) level: CodexNoticeLevel,
    pub(crate) title: String,
    pub(crate) detail: String,
    pub(crate) timestamp: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) code: Option<String>,
}

/// Represents Codex rate limits.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CodexRateLimits {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) credits: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    limit_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    limit_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) plan_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) primary: Option<CodexRateLimitWindow>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) secondary: Option<CodexRateLimitWindow>,
}

/// Represents Codex rate limit window.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CodexRateLimitWindow {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    resets_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) used_percent: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    window_duration_mins: Option<u64>,
}

/// Sanitized MCP tool metadata returned by Codex's app-server.
///
/// The app-server also reports each tool's input schema and opaque metadata,
/// but the composer only needs human-readable inventory information. Keeping
/// the public response narrow avoids turning `/mcp` into a raw protocol dump.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CodexMcpToolSummary {
    pub(crate) name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) description: Option<String>,
}

/// Sanitized status for one MCP server configured in the Codex app-server.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CodexMcpServerStatus {
    pub(crate) name: String,
    pub(crate) auth_status: String,
    pub(crate) tools: Vec<CodexMcpToolSummary>,
}

/// Response payload for the Codex `/mcp` composer command.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CodexMcpServersResponse {
    pub(crate) servers: Vec<CodexMcpServerStatus>,
}
