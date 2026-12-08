// The bridge: the session it serves, the host it calls, its request
// timeout and turn-delivery budget, what it caches about its caller, its
// retry sleep hook and compact-tools flag, with its construction. Does
// not own serving a message (serve.rs) or any tool handler.
// New file, split from delegation_mcp.rs.

use crate::delegation_mcp::agent_config::normalize_termal_http_base_url;
use crate::delegation_mcp::arguments::required_path_identifier;
use crate::delegation_mcp::timeouts::termal_delegation_turn_delivery_budget;
use anyhow::{Context, Result};
use serde_json::Value;
use std::sync::OnceLock;
use std::time::Duration;

pub(crate) const TERMAL_DELEGATION_MCP_HTTP_TIMEOUT: Duration = Duration::from_secs(30);

pub(crate) struct TermalDelegationMcpBridge {
    pub(crate) serving_session_id: String,
    pub(crate) base_url: String,
    pub(crate) client: reqwest::blocking::Client,
    pub(crate) request_timeout: Duration,
    // A caller classified as a root by both `is_root_peer_session` link
    // sources cannot become a delegation child under the same session id.
    // Repair may restore a missing parent marker only for a session already
    // present in the durable delegation-child index. The conjunctive rule is
    // pinned by
    // `delegation_mcp_indexed_child_with_null_marker_is_not_a_root_peer`.
    // Revisit this lifetime cache before introducing root-to-child adoption,
    // conversion, or id reuse.
    pub(crate) caller_is_delegation_child: OnceLock<bool>,
    /// Derived from the same state snapshot as caller kind so explorer and
    /// worker children never receive the reviewer-only submission tool.
    pub(super) caller_requires_structured_review_result: OnceLock<bool>,
    /// Same snapshot again: only an evaluator child sees the submission tool.
    pub(super) caller_allows_acceptance_evaluation: OnceLock<bool>,
    // Sleep hook for explicit safe-replay retries. Production uses
    // `std::thread::sleep`; tests inject a recording no-op so retry cadence is
    // asserted without real waiting (no-flaky-tests law: no timing
    // assumptions, no wall-clock dependence).
    pub(super) safe_replay_retry_sleeper: fn(Duration),
    /// What a call that delivers a turn inline may spend beyond an ordinary
    /// request (`termal_delegation_turn_delivery_budget`); tests may inject
    /// a smaller one so a withheld response does not hold them for it.
    pub(crate) turn_delivery_budget: Duration,
    /// When enabled (Gemini ACP sessions), compacts verbose prose descriptions
    /// in `tools/list` while keeping every tool name, role filter, and JSON
    /// Schema structural constraint unchanged.
    pub(super) compact_tools: bool,
}

impl TermalDelegationMcpBridge {
    pub(crate) fn new(serving_session_id: String, base_url: String) -> Result<Self> {
        Self::new_with_timeout(
            serving_session_id,
            base_url,
            TERMAL_DELEGATION_MCP_HTTP_TIMEOUT,
        )
    }

    pub(crate) fn new_with_timeout(
        serving_session_id: String,
        base_url: String,
        request_timeout: Duration,
    ) -> Result<Self> {
        let serving_session_id = required_path_identifier(
            Some(&Value::String(serving_session_id)),
            "delegation MCP serving session id",
        )?;
        Ok(Self {
            serving_session_id,
            base_url: normalize_termal_http_base_url(base_url),
            client: reqwest::blocking::Client::builder()
                .timeout(request_timeout)
                .build()
                .context("failed to build delegation MCP HTTP client")?,
            request_timeout,
            caller_is_delegation_child: OnceLock::new(),
            caller_requires_structured_review_result: OnceLock::new(),
            caller_allows_acceptance_evaluation: OnceLock::new(),
            safe_replay_retry_sleeper: std::thread::sleep,
            turn_delivery_budget: termal_delegation_turn_delivery_budget(),
            compact_tools: false,
        })
    }

    pub(crate) fn with_compact_tools(mut self, compact_tools: bool) -> Self {
        self.compact_tools = compact_tools;
        self
    }

    /// Test-only injection point for the safe-replay sleep hook; keeps the
    /// production constructors byte-identical while letting tests assert exact
    /// backoff cadence without real waiting.
    #[cfg(test)]
    pub(super) fn with_safe_replay_retry_sleeper(mut self, sleeper: fn(Duration)) -> Self {
        self.safe_replay_retry_sleeper = sleeper;
        self
    }
}
