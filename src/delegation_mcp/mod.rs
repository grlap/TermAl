// The TermAl delegation MCP server: the stdio JSON-RPC bridge an agent
// process runs (`termal delegation-mcp`), which dispatches tool calls to
// handlers that use the host's HTTP API as the session it was started
// for, and the configuration that gives each agent that server. Does not
// own what the tools do on the host (the delegation, mailbox, board and
// acceptance routes) or which workspace mutations a session may make.
//
// This file is the module's parent: it declares the child modules, one per
// area, and re-exports what the rest of termal names. Seventeen children
// are split from the former single delegation_mcp.rs; projection and
// federation were sibling files of it. Under cfg(test) the parent also
// holds the imports the module's test tree (delegation_mcp_tests.rs)
// takes from its scope.
//
// Children:
// - capability: the delegation operations outside workspace mutation
//   policy, recognised from a Claude tool name or a Codex elicitation.
// - agent_config: the server's name, the agent process environment and
//   the MCP configuration each agent is given for a command.
// - session_config: the AppState methods that build that configuration
//   for a session or runtime.
// - bridge: `TermalDelegationMcpBridge` and its construction.
// - serve: the launch arguments, the stdio loop, JSON-RPC dispatch, the
//   per-caller checks on a tool call and the envelopes.
// - caller: root-or-child classification of the serving session, the
//   tool predicates and the tools each kind of caller sees.
// - http: requests to the host, their error types and safe-replay retry.
// - tool_list: the `tools/list` result; compact_tools: its compact form.
// - arguments: reading tool arguments.
// - spawn, delegation_tools, wait_tools, acceptance_tools, mailbox_tools,
//   session_tools, board_tools: the tool handlers, by area.
// - projection: model-facing projections of responses.
// - federation: the federation status tool.
//
// Outside this module, on the same bridge: the source-root and
// named-root-release tools (delegation_mcp_source_root.rs,
// delegation_mcp_named_root_release.rs), the acceptance evaluation replay
// tool (acceptance/evaluation_replay.rs), domain mailbox participants
// (federation_mailbox_bridge.rs), long-call allowances
// (delegation_mcp_timeouts.rs) and the durability-pending and
// unknown-outcome renderings (delegation_mcp_durability_pending.rs,
// delegation_mcp_unknown_outcome.rs).

#[cfg(test)]
use crate::Mode;
#[cfg(test)]
use crate::acceptance::{
    TERMAL_EVALUATE_ACCEPTANCE_TOOL_NAME, TERMAL_READ_ACCEPTANCE_EVIDENCE_TOOL_NAME,
    TERMAL_SUBMIT_ACCEPTANCE_EVALUATION_TOOL_NAME,
};
#[cfg(test)]
use crate::coordination_instructions::TERMAL_MAILBOX_GUIDANCE;
#[cfg(test)]
use crate::delegation_mcp_durability_pending::TermalDurabilityPendingError;
#[cfg(test)]
use crate::delegation_mcp_timeouts::{
    DelegationLongCall, termal_delegation_outcome_is_unknown,
    termal_delegation_turn_delivery_budget,
};
#[cfg(test)]
use crate::wire::{Agent, DelegationWritePolicy};
#[cfg(test)]
use anyhow::{Context, Result, anyhow, bail};
#[cfg(test)]
use axum::http::StatusCode;
#[cfg(test)]
use serde_json::{Value, json};
#[cfg(test)]
use std::collections::{BTreeMap, HashSet};
#[cfg(all(test, target_os = "linux"))]
use std::fs;
#[cfg(test)]
use std::io::Write;
#[cfg(test)]
use std::time::Duration;

mod acceptance_tools;
mod agent_config;
mod arguments;
mod board_tools;
mod bridge;
mod caller;
mod capability;
mod compact_tools;
mod delegation_tools;
mod federation;
mod http;
mod mailbox_tools;
mod projection;
mod serve;
mod session_config;
mod session_tools;
mod spawn;
mod tool_list;
mod wait_tools;

// What the rest of termal uses from the child modules.
pub(crate) use self::agent_config::{
    TERMAL_AGENT_PROCESS_ENV_NAMES, TERMAL_DELEGATION_MCP_SERVER_NAME,
    TERMAL_OWNED_AGENT_PROCESS_ENV_NAMES, TERMAL_SESSION_ID_ENV, TERMAL_SESSION_ROLE_ENV,
    TermalDelegationMcpStdioConfig, default_termal_http_base_url,
    merge_owned_agent_shell_env_into_codex_config, normalize_termal_http_base_url,
    termal_agent_process_env_with_role,
};
pub(crate) use self::arguments::{optional_string, required_path_identifier};
pub(crate) use self::bridge::{TERMAL_DELEGATION_MCP_HTTP_TIMEOUT, TermalDelegationMcpBridge};
pub(crate) use self::caller::{
    CallerClassificationFailure, delegation_child_session_ids, is_root_peer_session,
};
pub(crate) use self::capability::{
    DelegationControlPlaneCapability, delegation_control_plane_capability_for_claude_tool_name,
    delegation_control_plane_capability_for_codex_elicitation,
};
pub(crate) use self::http::{
    TermalDelegationApiError, TermalDelegationResponseError, TermalDelegationTransportError,
};
pub(crate) use self::serve::{
    mcp_json_rpc_result, mcp_tool_text_result, parse_delegation_mcp_mode_args,
    run_delegation_mcp_bridge_with_options,
};
pub(crate) use self::tool_list::{
    TERMAL_SUBMIT_REVIEW_RESULT_QUALIFIED_TOOL_NAME, TERMAL_SUBMIT_REVIEW_RESULT_TOOL_NAME,
};
pub(crate) use self::wait_tools::TERMAL_DELEGATION_MCP_DEFAULT_WAIT_TIMEOUT_MS;

// The crate's tests (src/tests/) reach these items through the crate
// root; the module's own test tree (`use super::*`) through this scope.
#[cfg(test)]
pub(crate) use self::projection::compact_mcp_spawn_result;
#[cfg(test)]
pub(crate) use self::{
    agent_config::*, caller::*, compact_tools::*, http::*, mailbox_tools::*, serve::*, tool_list::*,
};
// Items only the module's own test tree names, pub(super) in their child.
#[cfg(test)]
use self::spawn::*;

#[cfg(test)]
#[path = "../delegation_mcp_tests.rs"]
pub(crate) mod delegation_mcp_tests;
