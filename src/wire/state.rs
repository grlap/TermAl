// Top-level responses: the `{ error }` body, health, agent readiness, the
// stale remote transport status and the state response, with the
// test-only full state snapshot. Does not own the types the state response
// carries from the other areas. New file, split from wire.rs.

use crate::orchestrators::OrchestratorInstance;
use crate::prompt_queue::QueuePauseReason;
use crate::session_waits::SessionWaitView;
use crate::test_run::{TestRunOverviewSnapshot, TestRunWaitRecord};
use crate::turns::AppPreferences;
use crate::wire::agents::Agent;
use crate::wire::codex::CodexState;
use crate::wire::delegations::{DelegationStateSummary, DelegationWaitRecord};
use crate::wire::deserialize_nonempty_server_instance_id;
use crate::wire::projects::{Project, serialize_client_projects_with_engram_status};
#[cfg(test)]
use crate::wire::sessions::Session;
use crate::wire::sessions::StateSessionSummary;
use crate::wire::workspace::WorkspaceLayoutSummary;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Represents the error response payload.
#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ErrorResponse {
    pub(crate) error: String,
}

/// Represents the health response payload.
#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct HealthResponse {
    pub(crate) ok: bool,
    /// UUID generated at `AppState::new_with_paths` boot. Stable for
    /// the lifetime of the process, changes on every restart. Clients
    /// use a mismatch between this and their last-seen id to detect a
    /// server restart deterministically — see `shouldAdoptSnapshotRevision`
    /// in the frontend.
    #[serde(deserialize_with = "deserialize_nonempty_server_instance_id")]
    pub(crate) server_instance_id: String,
}

/// Enumerates agent readiness states.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum AgentReadinessStatus {
    Ready,
    Missing,
    NeedsSetup,
}

/// Represents agent readiness.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AgentReadiness {
    pub(crate) agent: Agent,
    pub(crate) status: AgentReadinessStatus,
    pub(crate) blocking: bool,
    pub(crate) detail: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) warning_detail: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) command_path: Option<String>,
}

/// Stale remote-mirror status and its required recovery action.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RemoteTransportStatus {
    pub(crate) remote_id: String,
    pub(crate) code: String,
    pub(crate) stale: bool,
    pub(crate) detail: String,
    pub(crate) recovery_action: String,
}

/// Represents the state response payload.
#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct StateResponse {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) remote_transport_statuses: Vec<RemoteTransportStatus>,
    pub(crate) revision: u64,
    /// UUID generated at `AppState::new_with_paths` boot; see
    /// `HealthResponse::server_instance_id` for semantics. Carried on
    /// every snapshot so clients can distinguish "revision decreased
    /// because the server restarted" from "revision decreased because
    /// this response is stale".
    #[serde(deserialize_with = "deserialize_nonempty_server_instance_id")]
    pub(crate) server_instance_id: String,
    #[serde(default)]
    pub(crate) codex: CodexState,
    #[serde(default)]
    pub(crate) agent_readiness: Vec<AgentReadiness>,
    pub(crate) preferences: AppPreferences,
    #[serde(
        default,
        serialize_with = "serialize_client_projects_with_engram_status"
    )]
    pub(crate) projects: Vec<Project>,
    #[serde(default)]
    pub(crate) orchestrators: Vec<OrchestratorInstance>,
    #[serde(default)]
    pub(crate) workspaces: Vec<WorkspaceLayoutSummary>,
    #[serde(default)]
    pub(crate) sessions: Vec<StateSessionSummary>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) mirrored_delegation_child_ids: Vec<String>,
    /// Why each paused local session's queue is paused, keyed by session id.
    /// Older peers strictly decode the session rows, so the reason travels
    /// here, beside them, and a peer that does not know it ignores it.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(crate) queue_pause_reasons: BTreeMap<String, QueuePauseReason>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) delegations: Vec<DelegationStateSummary>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) delegation_waits: Vec<DelegationWaitRecord>,
    /// Revision-coherent counters, never a global catalogue of run rows.
    #[serde(default)]
    pub(crate) test_run_overview: TestRunOverviewSnapshot,
    /// Pending run waits only (docs/features/test-runs.md, run waits).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) test_run_waits: Vec<TestRunWaitRecord>,
    /// Process-local view sequence for `session_waits`, scoped to
    /// `server_instance_id`. Clients order wait updates by this sequence
    /// rather than global `revision`.
    #[serde(default)]
    pub(crate) session_waits_seq: u64,
    /// Host-projected pending wait views keyed by owning session id.
    /// Always serialized (even when empty `{}`) so peers can distinguish a
    /// known empty wait table from an older host that omits the field.
    #[serde(default)]
    pub(crate) session_waits: BTreeMap<String, Vec<SessionWaitView>>,
    /// Sessions whose stale Engram MCP runtime will be revoked by the Stop
    /// operation that already owns their runtime fence. Normal snapshots and
    /// SSE state events preserve this durable-in-memory pending state so a
    /// mixed cleanup failure cannot hide the sessions still awaiting Stop.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) pending_engram_mcp_revocation_session_ids: Vec<String>,
}

/// Test-only view of retained state. This is deliberately a different type
/// from `StateResponse`, so test introspection cannot accidentally weaken the
/// transcript-free production wire contract.
#[cfg(test)]
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct FullStateSnapshot {
    pub(crate) revision: u64,
    pub(crate) server_instance_id: String,
    pub(crate) codex: CodexState,
    pub(crate) agent_readiness: Vec<AgentReadiness>,
    pub(crate) preferences: AppPreferences,
    #[serde(serialize_with = "serialize_client_projects_with_engram_status")]
    pub(crate) projects: Vec<Project>,
    pub(crate) orchestrators: Vec<OrchestratorInstance>,
    pub(crate) workspaces: Vec<WorkspaceLayoutSummary>,
    pub(crate) sessions: Vec<Session>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) delegations: Vec<DelegationStateSummary>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) delegation_waits: Vec<DelegationWaitRecord>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) pending_engram_mcp_revocation_session_ids: Vec<String>,
}
