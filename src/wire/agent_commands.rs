// Agent commands: a command and its kind, the commands response, and
// resolving a command (request, intent, delegation defaults, response).
// New file, split from wire.rs.

use crate::wire::delegations::{DelegationMode, DelegationWritePolicy};
use serde::{Deserialize, Serialize};

/// Represents a agent command.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AgentCommand {
    #[serde(default)]
    pub(crate) kind: AgentCommandKind,
    pub(crate) name: String,
    pub(crate) description: String,
    pub(crate) content: String,
    pub(crate) source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) argument_hint: Option<String>,
    #[serde(skip)]
    pub(crate) resolver_frontmatter: Option<String>,
    #[serde(skip)]
    pub(crate) resolver_frontmatter_trusted: bool,
}

/// Represents the agent commands response payload.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AgentCommandsResponse {
    pub(crate) commands: Vec<AgentCommand>,
}

/// Indicates why an agent command is being resolved.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum AgentCommandResolveIntent {
    Send,
    Delegate,
}

impl Default for AgentCommandResolveIntent {
    /// Builds the default value.
    fn default() -> Self {
        Self::Send
    }
}

/// Request payload for resolving an agent command into a concrete prompt.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ResolveAgentCommandRequest {
    #[serde(default)]
    pub(crate) arguments: Option<String>,
    #[serde(default)]
    pub(crate) note: Option<String>,
    #[serde(default)]
    pub(crate) cwd: Option<String>,
    #[serde(default)]
    pub(crate) intent: AgentCommandResolveIntent,
}

/// Optional delegation defaults derived from a resolved command.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ResolvedAgentCommandDelegationDefaults {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) mode: Option<DelegationMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) write_policy: Option<DelegationWritePolicy>,
}

/// Response payload for a resolved agent command.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ResolveAgentCommandResponse {
    pub(crate) name: String,
    pub(crate) source: String,
    pub(crate) kind: AgentCommandKind,
    pub(crate) visible_prompt: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) expanded_prompt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) delegation: Option<ResolvedAgentCommandDelegationDefaults>,
}

/// Enumerates agent command kinds.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum AgentCommandKind {
    PromptTemplate,
    NativeSlash,
}

impl Default for AgentCommandKind {
    /// Builds the default value.
    fn default() -> Self {
        Self::PromptTemplate
    }
}
