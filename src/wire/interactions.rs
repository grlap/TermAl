// Transcript vocabulary and interaction answers: `Author`,
// `CommandStatus`, `ChangeType`, `ApprovalDecision`, and the requests that
// submit an approval, user input, an MCP elicitation or a Codex app
// request. Does not own the message types (wire_messages.rs). New file,
// split from wire.rs.

use crate::wire_messages::McpElicitationAction;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

/// Defines the author variants.
#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Author {
    You,
    Assistant,
    /// Written by TermAl itself, not by the user or the agent: the test-run
    /// card (`test_run/cards.rs`).
    System,
}

/// Enumerates command states.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum CommandStatus {
    Running,
    Success,
    Error,
}

impl CommandStatus {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Success => "success",
            Self::Error => "error",
        }
    }
}

/// Defines the change type variants.
#[allow(dead_code)]
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum ChangeType {
    Edit,
    Create,
}

/// Enumerates approval decisions.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum ApprovalDecision {
    Pending,
    Interrupted,
    Canceled,
    Accepted,
    AcceptedForSession,
    Rejected,
}

/// Represents the approval request payload.
#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ApprovalRequest {
    pub(crate) decision: ApprovalDecision,
}

/// Represents the user input submission request payload. `declined: true`
/// skips the questions instead of answering them (`answers` must then be
/// empty or omitted entirely); only declinable requests accept it.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct UserInputSubmissionRequest {
    #[serde(default)]
    pub(crate) answers: BTreeMap<String, Vec<String>>,
    #[serde(default)]
    pub(crate) declined: bool,
}

/// Represents the MCP elicitation submission request payload.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct McpElicitationSubmissionRequest {
    pub(crate) action: McpElicitationAction,
    #[serde(default)]
    pub(crate) content: Option<Value>,
}

/// Represents the Codex app request submission request payload.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CodexAppRequestSubmissionRequest {
    pub(crate) result: Value,
}
