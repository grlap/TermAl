use crate::Mode;
use crate::acceptance_evaluation::{
    SubmitAcceptanceEvaluationRequest, compact_acceptance_evaluation_request_result,
};
use crate::acceptance_evaluation_api::{
    TERMAL_EVALUATE_ACCEPTANCE_TOOL_NAME, TERMAL_SUBMIT_ACCEPTANCE_EVALUATION_QUALIFIED_TOOL_NAME,
    TERMAL_SUBMIT_ACCEPTANCE_EVALUATION_TOOL_DESCRIPTION,
    TERMAL_SUBMIT_ACCEPTANCE_EVALUATION_TOOL_NAME, acceptance_evaluation_request_tool_definition,
    acceptance_evaluation_submit_tool_definition,
};
use crate::acceptance_evaluation_replay::acceptance_evaluation_replay_tool_definition;
use crate::acceptance_evidence_recovery::{
    ReadAcceptanceEvidenceRequest, TERMAL_READ_ACCEPTANCE_EVIDENCE_QUALIFIED_TOOL_NAME,
    TERMAL_READ_ACCEPTANCE_EVIDENCE_TOOL_DESCRIPTION, TERMAL_READ_ACCEPTANCE_EVIDENCE_TOOL_NAME,
    acceptance_evidence_read_tool_definition,
};
use crate::claude_read_only_git::merge_read_only_git_environment;
use crate::coordination_board::{COORDINATION_BOARD_MAX_KEY_BYTES, CoordinationBoardSetReceipt};
use crate::coordination_cli::coordination_cli_help;
use crate::coordination_instructions::TERMAL_MAILBOX_GUIDANCE;
use crate::delegation_mcp_durability_pending::{
    TermalDurabilityPendingError, mcp_json_rpc_durability_pending_error,
};
use crate::delegation_mcp_named_root_release::named_root_release_tool_definition;
use crate::delegation_mcp_source_root::source_root_tool_definition;
use crate::delegation_mcp_timeouts::DelegationLongCall;
use crate::delegation_mcp_timeouts::{
    termal_delegation_mcp_codex_tool_timeout_secs, termal_delegation_outcome_is_unknown,
    termal_delegation_turn_delivery_budget, termal_delegation_unknown_outcome,
    termal_delegation_wait_poll_sleep,
};
use crate::delegation_mcp_unknown_outcome::{
    mailbox_unknown_outcome_envelope, mcp_json_rpc_unknown_outcome_error,
};
use crate::delegation_review_results::DELEGATION_REVIEW_RESULT_SCHEMA_VERSION;
use crate::engram_mcp_config::{
    ENGRAM_AGENT_PROCESS_ENV_NAMES, ENGRAM_MCP_READ_TOOLS, ENGRAM_MCP_SERVER_NAME,
    ENGRAM_REQUIRED_AGENT_PROCESS_ENV_NAMES, session_is_acceptance_evaluator_child_locked,
    session_is_read_only_delegation_child_locked,
};
use crate::federation_mailbox_alias::FederationMailboxAlias;
use crate::federation_mailbox_bridge::{
    mailbox_peer_session_listing, mailbox_reference_handle,
    resolve_domain_mailbox_reference_with_basis,
};
use crate::federation_mailbox_participation::federation_directory_alias_available;
use crate::mailbox_test_request::{
    MailboxTestRequest, mailbox_test_request_input_schema, validate_mailbox_test_request,
};
use crate::mailboxes::{MailboxAppendReceipt, MailboxReadResponse, MailboxSummary};
use crate::output_encoding::OutputLimitResponse;
use crate::project_environment::{
    AppliedProjectEnvironment, project_environment_for_session_locked, project_environment_key,
};
use crate::queue_resume_all::RESUME_PAUSED_CALL_TIMEOUT;
use crate::remote_ssh::encode_uri_component;
use crate::runtime::session_stable_retry_delay;
#[cfg(test)]
use crate::runtime::session_stable_retry_jitter_percent;
use crate::session_runtime::RuntimeToken;
use crate::state::AppState;
use crate::test_run_remote_waits::remote_test_run_reference;
use crate::wire::{Agent, CodexApprovalPolicy, DelegationWritePolicy};
use crate::wire_messages::{McpElicitationRequestMode, McpElicitationRequestPayload};
use anyhow::{Context, Result, anyhow, bail};
use axum::http::StatusCode;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io::{self, BufRead, Write};
use std::path::Path as FsPath;
use std::sync::OnceLock;
use std::time::Duration;

pub(crate) const TERMAL_DELEGATION_MCP_SERVER_NAME: &str = "termal-delegation";
pub(crate) const TERMAL_DELEGATION_MCP_COMPACT_TOOLS_FLAG: &str = "--compact-tools";
const COMPACT_MCP_TOOL_DESCRIPTION_MAX_BYTES: usize = 260;
const COMPACT_MCP_SCHEMA_DESCRIPTION_MAX_BYTES: usize = 96;
pub(crate) const TERMAL_SESSION_ID_ENV: &str = "TERMAL_SESSION_ID";
pub(crate) const TERMAL_BASE_URL_ENV: &str = "TERMAL_BASE_URL";
pub(crate) const TERMAL_CLI_ENV: &str = "TERMAL_CLI";
/// Startup snapshot of the session's optional descriptive role injected into
/// newly spawned agent processes and Codex thread shell environments. Live
/// edits deliver a concise turn notice without restarting the runtime.
pub(crate) const TERMAL_SESSION_ROLE_ENV: &str = "TERMAL_SESSION_ROLE";
pub(crate) const TERMAL_AGENT_PROCESS_ENV_NAMES: [&str; 3] =
    [TERMAL_SESSION_ID_ENV, TERMAL_BASE_URL_ENV, TERMAL_CLI_ENV];
pub(crate) const TERMAL_OWNED_AGENT_PROCESS_ENV_NAMES: [&str; 4] = [
    TERMAL_SESSION_ID_ENV,
    TERMAL_BASE_URL_ENV,
    TERMAL_CLI_ENV,
    TERMAL_SESSION_ROLE_ENV,
];
pub(crate) const TERMAL_SUBMIT_REVIEW_RESULT_TOOL_NAME: &str = "termal_submit_review_result";
pub(crate) const TERMAL_SUBMIT_REVIEW_RESULT_QUALIFIED_TOOL_NAME: &str =
    "mcp__termal-delegation__termal_submit_review_result";
pub(crate) const TERMAL_SUBMIT_REVIEW_RESULT_TOOL_DESCRIPTION: &str = "Submit the current delegated review result through TermAl's strict, durable mailbox protocol. TermAl derives identity, parent routing, topic, and idempotency. The backend accepts only current reviewer children and validates the complete payload before storing it.";
const TERMAL_DELEGATION_MCP_PROTOCOL_VERSION: &str = "2024-11-05";
const TERMAL_DELEGATION_MCP_DEFAULT_WAIT_INTERVAL_MS: u64 = 1000;
pub(crate) const TERMAL_DELEGATION_MCP_DEFAULT_WAIT_TIMEOUT_MS: u64 = 300_000;
const TERMAL_DELEGATION_MCP_MAX_WAIT_TIMEOUT_MS: u64 = 1_800_000;
pub(crate) const TERMAL_DELEGATION_MCP_HTTP_TIMEOUT: Duration = Duration::from_secs(30);
/// Clause shape of the typed storage-busy rejection the backend emits before
/// a write transaction begins or after a failed SQLite commit that remains
/// rollback-safe. A message carries the structural no-commit guarantee only
/// when one of its `;`-separated clauses, trimmed, BOTH starts with `no ` and
/// ends with the suffix below — i.e. "no mailbox write was committed by this
/// operation, so retry the same request" or the board-store analog. Matching
/// the negation structurally (not just the instruction tail) keeps a
/// hypothetical positive phrasing like "a mailbox write was committed by
/// this operation, so retry the same request" from ever being classified
/// retryable; a machine-readable error code is the eventual replacement.
const TERMAL_DELEGATION_NO_COMMIT_CLAUSE_PREFIX: &str = "no ";
const TERMAL_DELEGATION_NO_COMMIT_CLAUSE_SUFFIX: &str =
    " write was committed by this operation, so retry the same request";
/// Pure reads use a distinct exact clause: their pre-transaction rejection
/// attempted no mutation at all. Keep this machine-matched and fail-closed
/// alongside the structural no-commit write clause until typed error codes
/// replace both prose contracts.
const TERMAL_DELEGATION_SAFE_READ_RETRY_CLAUSE: &str =
    "no mutation was attempted by this read operation, so retry the same request";
/// Duplicate mailbox append requests can arrive while the original durable
/// row is waiting for its notification outcome to finalize. Replaying the
/// same idempotency-keyed request is safe even though the append itself
/// already committed, so this needs its own exact clause rather than the
/// structurally false no-commit wording.
const TERMAL_DELEGATION_DURABLE_APPEND_RETRY_CLAUSE: &str =
    "the original mailbox append is durable and replaying the same idempotency key is safe";
/// Total attempts for an explicitly opted-in safe-replay rejection: one
/// initial try plus up to four replays. Base delays double from 200ms
/// (200/400/800/1600) and are
/// then dephased per session by deterministic jitter (see
/// `safe_replay_retry_jitter_percent`) so peers released by the same
/// saturation event do not re-collide in lockstep. The WHOLE helper honors a
/// single budget its caller supplies (one `request_timeout`, or a long call's
/// allowance such as `DelegationLongCall::MailboxSend`): each attempt's HTTP
/// timeout shrinks to the remaining budget, and no replay is attempted unless
/// the remaining budget can fund its delay plus
/// `TERMAL_DELEGATION_SAFE_REPLAY_MIN_REPLAY_BUDGET` of useful request time —
/// the caller then sees the last typed rejection rather than a
/// budget-starved transport error. A cumulative end-to-end deadline across a
/// whole multi-request operation remains future work.
const TERMAL_DELEGATION_SAFE_REPLAY_RETRY_ATTEMPTS: u32 = 5;
const TERMAL_DELEGATION_SAFE_REPLAY_RETRY_BASE_DELAY: Duration = Duration::from_millis(200);
const TERMAL_DELEGATION_SAFE_REPLAY_MIN_REPLAY_BUDGET: Duration = Duration::from_secs(2);

/// TermAl-owned delegation operations that are outside workspace mutation
/// policy. They remain narrowly authorized by the backend against the current
/// parent/child link; classifying one here never grants arbitrary mailbox or
/// MCP access.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DelegationControlPlaneCapability {
    SubmitReviewResult,
    SubmitAcceptanceEvaluation,
    ReadAcceptanceEvidence,
}

pub(crate) fn delegation_control_plane_capability_for_claude_tool_name(
    tool_name: &str,
) -> Option<DelegationControlPlaneCapability> {
    // A bare MCP tool name does not identify its server. Claude may have other
    // configured tools with the same leaf name, so granting control-plane
    // approval from that value alone would let an unrelated tool inherit the
    // mailbox exception. Codex uses the separate server-authenticated
    // elicitation classifier below. ACP reviewer mode is rejected at creation
    // because ACP v1 permission requests do not carry a portable,
    // authenticated MCP tool identity.
    match tool_name {
        TERMAL_SUBMIT_REVIEW_RESULT_QUALIFIED_TOOL_NAME => {
            Some(DelegationControlPlaneCapability::SubmitReviewResult)
        }
        TERMAL_SUBMIT_ACCEPTANCE_EVALUATION_QUALIFIED_TOOL_NAME => {
            Some(DelegationControlPlaneCapability::SubmitAcceptanceEvaluation)
        }
        TERMAL_READ_ACCEPTANCE_EVIDENCE_QUALIFIED_TOOL_NAME => {
            Some(DelegationControlPlaneCapability::ReadAcceptanceEvidence)
        }
        _ => None,
    }
}

pub(crate) fn delegation_control_plane_capability_for_codex_elicitation(
    request: &McpElicitationRequestPayload,
) -> Option<DelegationControlPlaneCapability> {
    if request.server_name != TERMAL_DELEGATION_MCP_SERVER_NAME {
        return None;
    }
    let McpElicitationRequestMode::Form {
        meta: Some(meta), ..
    } = &request.mode
    else {
        return None;
    };
    let metadata = meta.as_object()?;
    if metadata.get("codex_approval_kind").and_then(Value::as_str) == Some("mcp_tool_call")
        && metadata.get("tool_description").and_then(Value::as_str)
            == Some(TERMAL_SUBMIT_ACCEPTANCE_EVALUATION_TOOL_DESCRIPTION)
        && metadata.get("tool_params").is_some_and(|value| {
            serde_json::from_value::<SubmitAcceptanceEvaluationRequest>(value.clone())
                .is_ok_and(|request| request.validate_shape().is_ok())
        })
    {
        return Some(DelegationControlPlaneCapability::SubmitAcceptanceEvaluation);
    }
    if metadata.get("codex_approval_kind").and_then(Value::as_str) == Some("mcp_tool_call")
        && metadata.get("tool_description").and_then(Value::as_str)
            == Some(TERMAL_READ_ACCEPTANCE_EVIDENCE_TOOL_DESCRIPTION)
        && metadata.get("tool_params").is_some_and(|value| {
            serde_json::from_value::<ReadAcceptanceEvidenceRequest>(value.clone())
                .is_ok_and(|request| request.validate().is_ok())
        })
    {
        return Some(DelegationControlPlaneCapability::ReadAcceptanceEvidence);
    }
    (metadata.get("codex_approval_kind").and_then(Value::as_str) == Some("mcp_tool_call")
        && metadata.get("tool_description").and_then(Value::as_str)
            == Some(TERMAL_SUBMIT_REVIEW_RESULT_TOOL_DESCRIPTION)
        && metadata
            .get("tool_params")
            .and_then(|value| value.get("schemaVersion"))
            .and_then(Value::as_u64)
            == Some(u64::from(DELEGATION_REVIEW_RESULT_SCHEMA_VERSION)))
    .then_some(DelegationControlPlaneCapability::SubmitReviewResult)
}

pub(crate) fn parse_delegation_mcp_mode_args(args: impl Iterator<Item = String>) -> Result<Mode> {
    let mut parent_session_id: Option<String> = None;
    let mut base_url: Option<String> = None;
    let mut compact_tools = false;
    let mut args = args.peekable();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--parent-session-id" | "--base-url" => {
                let value = args
                    .next()
                    .with_context(|| format!("delegation-mcp requires a value after {arg}"))?;
                // Flags can request help even after a missing value. Bare
                // 'help' is still a valid consumed session id or URL value.
                if matches!(value.as_str(), "--help" | "-h") {
                    return Ok(Mode::CoordinationCli(coordination_cli_help()));
                }
                if arg == "--parent-session-id" {
                    parent_session_id = Some(value);
                } else {
                    base_url = Some(value);
                }
            }
            TERMAL_DELEGATION_MCP_COMPACT_TOOLS_FLAG => {
                compact_tools = true;
            }
            "--help" | "-h" | "help" => {
                return Ok(Mode::CoordinationCli(coordination_cli_help()));
            }
            other => bail!("unknown delegation-mcp argument `{other}`"),
        }
    }
    let parent_session_id = parent_session_id
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .context("delegation-mcp requires --parent-session-id <id>")?;
    Ok(Mode::DelegationMcp {
        parent_session_id,
        base_url,
        compact_tools,
    })
}

pub(crate) fn default_termal_http_base_url() -> String {
    if let Ok(value) = std::env::var(TERMAL_BASE_URL_ENV) {
        let value = value.trim();
        if !value.is_empty() {
            return value.trim_end_matches('/').to_owned();
        }
    }
    let port = std::env::var("TERMAL_PORT")
        .ok()
        .and_then(|value| value.parse::<u16>().ok())
        .unwrap_or(8787);
    format!("http://127.0.0.1:{port}")
}

pub(crate) fn normalize_termal_http_base_url(base_url: impl AsRef<str>) -> String {
    let base_url = base_url.as_ref().trim().trim_end_matches('/');
    if base_url.is_empty() {
        default_termal_http_base_url()
    } else {
        base_url.to_owned()
    }
}

fn termal_delegation_mcp_args_with_options(
    parent_session_id: &str,
    base_url: &str,
    compact_tools: bool,
) -> Vec<String> {
    let mut args = vec![
        "delegation-mcp".to_owned(),
        "--parent-session-id".to_owned(),
        parent_session_id.to_owned(),
        "--base-url".to_owned(),
        normalize_termal_http_base_url(base_url),
    ];
    if compact_tools {
        args.push(TERMAL_DELEGATION_MCP_COMPACT_TOOLS_FLAG.to_owned());
    }
    args
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct TermalDelegationMcpStdioConfig {
    pub(crate) command: String,
    pub(crate) args: Vec<String>,
    pub(crate) env: BTreeMap<String, String>,
}

#[derive(Debug, Serialize)]
struct TermalDelegationAcpEnvVariable<'a> {
    name: &'a str,
    value: &'a str,
}

#[derive(Debug, Serialize)]
struct TermalDelegationAcpMcpServer<'a> {
    name: &'a str,
    command: &'a str,
    args: &'a [String],
    env: Vec<TermalDelegationAcpEnvVariable<'a>>,
}

fn termal_delegation_mcp_stdio_config_with_command(
    command: &str,
    parent_session_id: &str,
    base_url: &str,
) -> TermalDelegationMcpStdioConfig {
    termal_delegation_mcp_stdio_config_with_options(command, parent_session_id, base_url, false)
}

fn termal_delegation_mcp_stdio_config_with_options(
    command: &str,
    parent_session_id: &str,
    base_url: &str,
    compact_tools: bool,
) -> TermalDelegationMcpStdioConfig {
    TermalDelegationMcpStdioConfig {
        command: command.to_owned(),
        args: termal_delegation_mcp_args_with_options(parent_session_id, base_url, compact_tools),
        env: BTreeMap::new(),
    }
}

pub(crate) fn termal_delegation_mcp_current_exe() -> Result<String> {
    let executable = std::env::current_exe()
        .context("failed to resolve TermAl executable for delegation MCP")?;
    // Preserve the ordinary path for clients that can outlive a host restart.
    // After a Linux install unlinks this image, /proc keeps it runnable only
    // while this host lives. Use its PID, not the executing client's "self".
    #[cfg(target_os = "linux")]
    if !executable.is_file() {
        return Ok(format!("/proc/{}/exe", std::process::id()));
    }
    Ok(executable.to_string_lossy().into_owned())
}

pub(crate) fn termal_agent_process_env_with_command(
    command: &str,
    session_id: &str,
    base_url: &str,
) -> BTreeMap<String, String> {
    termal_agent_process_env_with_command_and_role(command, session_id, base_url, None)
}

pub(crate) fn termal_agent_process_env_with_command_and_role(
    command: &str,
    session_id: &str,
    base_url: &str,
    session_role: Option<&str>,
) -> BTreeMap<String, String> {
    let mut env = BTreeMap::from([
        (TERMAL_SESSION_ID_ENV.to_owned(), session_id.to_owned()),
        (
            TERMAL_BASE_URL_ENV.to_owned(),
            normalize_termal_http_base_url(base_url),
        ),
        (TERMAL_CLI_ENV.to_owned(), command.to_owned()),
    ]);
    if let Some(role) = session_role
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        env.insert(TERMAL_SESSION_ROLE_ENV.to_owned(), role.to_owned());
    }
    env
}

#[cfg(all(test, target_os = "linux"))]
pub(crate) fn termal_agent_process_env(
    session_id: &str,
    base_url: &str,
) -> Result<BTreeMap<String, String>> {
    termal_agent_process_env_with_role(session_id, base_url, None)
}

pub(crate) fn termal_agent_process_env_with_role(
    session_id: &str,
    base_url: &str,
    session_role: Option<&str>,
) -> Result<BTreeMap<String, String>> {
    let command = termal_delegation_mcp_current_exe()?;
    Ok(termal_agent_process_env_with_command_and_role(
        &command,
        session_id,
        base_url,
        session_role,
    ))
}

pub(crate) fn termal_delegation_mcp_claude_config_json_with_command(
    command: &str,
    parent_session_id: &str,
    base_url: &str,
) -> String {
    json!({
        "mcpServers": {
            TERMAL_DELEGATION_MCP_SERVER_NAME: termal_delegation_mcp_stdio_config_with_command(
                command,
                parent_session_id,
                base_url,
            ),
        },
    })
    .to_string()
}

#[cfg(test)]
pub(crate) fn termal_delegation_mcp_acp_servers_with_command(
    command: &str,
    parent_session_id: &str,
    base_url: &str,
) -> Value {
    termal_delegation_mcp_acp_servers_with_options(command, parent_session_id, base_url, false)
}

pub(crate) fn termal_delegation_mcp_acp_servers_with_options(
    command: &str,
    parent_session_id: &str,
    base_url: &str,
    compact_tools: bool,
) -> Value {
    let server = termal_delegation_mcp_stdio_config_with_options(
        command,
        parent_session_id,
        base_url,
        compact_tools,
    );
    json!([termal_delegation_mcp_acp_server_from_stdio_config(&server)])
}

fn termal_delegation_mcp_acp_server_from_stdio_config(
    server: &TermalDelegationMcpStdioConfig,
) -> TermalDelegationAcpMcpServer<'_> {
    mcp_acp_server_from_stdio_config(TERMAL_DELEGATION_MCP_SERVER_NAME, server)
}

fn mcp_acp_server_from_stdio_config<'a>(
    name: &'a str,
    server: &'a TermalDelegationMcpStdioConfig,
) -> TermalDelegationAcpMcpServer<'a> {
    TermalDelegationAcpMcpServer {
        name,
        command: &server.command,
        args: &server.args,
        // ACP McpServer.env is an array of EnvVariable objects. Claude and
        // Codex use object maps for their native MCP configuration formats,
        // so this conversion must remain at the shared ACP boundary.
        env: server
            .env
            .iter()
            .map(|(name, value)| TermalDelegationAcpEnvVariable { name, value })
            .collect(),
    }
}

pub(crate) fn termal_delegation_mcp_codex_config_with_command(
    command: &str,
    parent_session_id: &str,
    base_url: &str,
) -> Value {
    let mut server = json!(termal_delegation_mcp_stdio_config_with_command(
        command,
        parent_session_id,
        base_url
    ));
    server["tool_timeout_sec"] = json!(termal_delegation_mcp_codex_tool_timeout_secs());
    server["startup_timeout_sec"] = json!(60);
    let termal_env = termal_agent_process_env_with_command(command, parent_session_id, base_url);
    json!({
        "mcp_servers": {
            TERMAL_DELEGATION_MCP_SERVER_NAME: server,
        },
        "shell_environment_policy": {
            "set": termal_env,
        },
    })
}

// Mailbox coordination is deliberately allowed alongside read-only queries.
// Work creation, lifecycle, tracker and authority-changing tools retain their
// approval behavior. This is applied only to the owned bridge for Never roots.
fn codex_never_root_coordination_tool_approvals() -> Value {
    Value::Object(
        [
            "termal_read_mailbox",
            "termal_read_mailbox_message",
            "termal_send_to_session",
            "termal_acknowledge_mailbox",
            "termal_list_mailboxes",
            "termal_list_sessions",
            "termal_get_session_status",
            "termal_get_session_result",
            "termal_list_delegations",
            "termal_board_get",
            "termal_board_list",
        ]
        .into_iter()
        .map(|tool| (tool.to_owned(), json!({ "approval_mode": "approve" })))
        .collect(),
    )
}

#[derive(Default, Deserialize)]
struct SeededCodexThreadConfig {
    #[serde(default)]
    mcp_servers: serde_json::Map<String, Value>,
    #[serde(default)]
    shell_environment_policy: Option<serde_json::Map<String, Value>>,
}

fn load_seeded_shared_codex_thread_config(codex_home: &FsPath) -> Result<SeededCodexThreadConfig> {
    let config_path = codex_home.join("config.toml");
    let encoded = fs::read_to_string(&config_path)
        .with_context(|| format!("failed to read `{}`", config_path.display()))?;
    toml_edit::de::from_str::<SeededCodexThreadConfig>(&encoded).map_err(|_| {
        anyhow!(
            "`{}` is not valid Codex TOML configuration",
            config_path.display()
        )
    })
}

impl AppState {
    pub(crate) fn set_local_http_base_url(&self, base_url: String) {
        *self
            .local_http_base_url
            .lock()
            .expect("local HTTP base URL mutex poisoned") =
            Some(normalize_termal_http_base_url(base_url));
    }

    pub(crate) fn local_http_base_url(&self) -> String {
        self.local_http_base_url
            .lock()
            .expect("local HTTP base URL mutex poisoned")
            .clone()
            .unwrap_or_else(default_termal_http_base_url)
    }

    #[allow(dead_code)]
    pub(crate) fn termal_delegation_mcp_claude_config_json(
        &self,
        parent_session_id: &str,
    ) -> Result<String> {
        let engram = self.engram_mcp_stdio_config_for_session(parent_session_id);
        self.termal_delegation_mcp_claude_config_json_with_engram(
            parent_session_id,
            engram.as_ref(),
        )
    }

    /// Composes Claude's MCP configuration from a caller-owned Engram
    /// descriptor. Runtime startup invokes this while it already owns the
    /// global state mutex, so this helper must not look up session state.
    pub(crate) fn termal_delegation_mcp_claude_config_json_with_engram(
        &self,
        parent_session_id: &str,
        engram: Option<&TermalDelegationMcpStdioConfig>,
    ) -> Result<String> {
        let command = termal_delegation_mcp_current_exe()?;
        let baseline = termal_delegation_mcp_claude_config_json_with_command(
            &command,
            parent_session_id,
            &self.local_http_base_url(),
        );
        let Some(engram) = engram else {
            return Ok(baseline);
        };
        let mut config: Value = serde_json::from_str(&baseline)
            .context("TermAl Claude delegation MCP baseline should be valid JSON")?;
        config
            .get_mut("mcpServers")
            .and_then(Value::as_object_mut)
            .context("TermAl Claude delegation MCP baseline should contain mcpServers")?
            .insert(
                ENGRAM_MCP_SERVER_NAME.to_owned(),
                serde_json::to_value(engram)
                    .context("Engram Claude MCP descriptor should serialize")?,
            );
        Ok(config.to_string())
    }

    #[allow(dead_code)]
    pub(crate) fn termal_delegation_mcp_acp_servers(
        &self,
        parent_session_id: &str,
    ) -> Result<Value> {
        self.termal_delegation_mcp_acp_servers_with_engram(
            parent_session_id,
            self.engram_mcp_stdio_config_for_session(parent_session_id),
        )
    }

    #[cfg(test)]
    pub(crate) fn termal_delegation_mcp_acp_servers_for_runtime(
        &self,
        parent_session_id: &str,
        runtime_token: &RuntimeToken,
    ) -> Result<Value> {
        let engram = self.engram_mcp_stdio_config_for_runtime(parent_session_id, runtime_token);
        self.termal_delegation_mcp_acp_servers_for_runtime_snapshot(
            parent_session_id,
            runtime_token,
            engram.as_ref(),
        )
    }

    pub(crate) fn termal_delegation_mcp_acp_servers_for_runtime_snapshot(
        &self,
        parent_session_id: &str,
        runtime_token: &RuntimeToken,
        engram: Option<&TermalDelegationMcpStdioConfig>,
    ) -> Result<Value> {
        if !self.session_matches_runtime_token(parent_session_id, runtime_token) {
            bail!("ACP runtime changed before its session setup completed");
        }
        self.termal_delegation_mcp_acp_servers_with_engram(parent_session_id, engram.cloned())
    }

    fn session_uses_compact_mcp_tools(&self, session_id: &str) -> bool {
        let inner = self.inner.lock().expect("state mutex poisoned");
        inner
            .find_session_index(session_id)
            .is_some_and(|index| inner.sessions[index].session.agent == Agent::Gemini)
    }

    fn termal_delegation_mcp_acp_servers_with_engram(
        &self,
        parent_session_id: &str,
        engram: Option<TermalDelegationMcpStdioConfig>,
    ) -> Result<Value> {
        let command = termal_delegation_mcp_current_exe()?;
        // Antigravity CLI (`agy acp`) enforces a session-wide eager MCP tool
        // schema budget across all attached servers and silently evicts the
        // largest tools first when exceeded. Compacting TermAl prose
        // descriptions for Gemini sessions keeps the full catalog within
        // budget alongside Engram while preserving every schema constraint.
        let compact_tools = self.session_uses_compact_mcp_tools(parent_session_id);
        let mut servers = termal_delegation_mcp_acp_servers_with_options(
            &command,
            parent_session_id,
            &self.local_http_base_url(),
            compact_tools,
        );
        let Some(engram) = engram else {
            return Ok(servers);
        };
        servers
            .as_array_mut()
            .context("TermAl ACP delegation MCP baseline should be an array")?
            .push(json!(mcp_acp_server_from_stdio_config(
                ENGRAM_MCP_SERVER_NAME,
                &engram,
            )));
        Ok(servers)
    }

    #[cfg(test)]
    pub(crate) fn termal_delegation_mcp_codex_config(
        &self,
        parent_session_id: &str,
    ) -> Result<Value> {
        self.termal_delegation_mcp_codex_config_with_engram(
            parent_session_id,
            self.engram_mcp_stdio_config_for_session(parent_session_id),
            None,
        )
    }

    #[cfg(test)]
    pub(crate) fn termal_delegation_mcp_codex_config_for_runtime(
        &self,
        parent_session_id: &str,
        runtime_token: &RuntimeToken,
    ) -> Result<Value> {
        self.termal_delegation_mcp_codex_config_with_engram(
            parent_session_id,
            self.engram_mcp_stdio_config_for_runtime(parent_session_id, runtime_token),
            None,
        )
    }

    pub(crate) fn termal_delegation_mcp_codex_config_for_shared_runtime(
        &self,
        parent_session_id: &str,
        runtime_token: &RuntimeToken,
        codex_home: &FsPath,
        approval_policy: CodexApprovalPolicy,
    ) -> Result<(Value, bool)> {
        let engram = self.engram_mcp_stdio_config_for_runtime(parent_session_id, runtime_token);
        let engram_enabled = engram.is_some();
        let mut config = self.termal_delegation_mcp_codex_config_with_engram(
            parent_session_id,
            engram,
            Some(codex_home),
        )?;
        let never_root = approval_policy == CodexApprovalPolicy::Never && {
            let inner = self.inner.lock().expect("state mutex poisoned");
            inner
                .find_session_index(parent_session_id)
                .is_some_and(|index| {
                    let record = &inner.sessions[index];
                    record.is_local_session()
                        && record.session.agent == Agent::Codex
                        && !Self::engram_session_has_child_binding_shape_locked(
                            &inner,
                            parent_session_id,
                        )
                })
        };
        if never_root {
            // The merger has replaced a same-name seed with our executable,
            // args and environment. Never attach these approvals to user code.
            config["mcp_servers"][TERMAL_DELEGATION_MCP_SERVER_NAME]["tools"] =
                codex_never_root_coordination_tool_approvals();
        }
        let (applied, read_only_child) = {
            let mut inner = self.inner.lock().expect("state mutex poisoned");
            // A queued setup can outlive Stop or session removal. Keep the
            // runtime fence without turning this stale prompt into a fatal
            // shared-writer error; StartTurn handles the stale continuation.
            let Some(index) = inner.find_session_index(parent_session_id) else {
                return Ok((config, engram_enabled));
            };
            if !inner.sessions[index]
                .runtime
                .matches_runtime_token(runtime_token)
            {
                return Ok((config, engram_enabled));
            }
            let read_only_child =
                session_is_read_only_delegation_child_locked(&inner, parent_session_id);
            let values = project_environment_for_session_locked(&inner, parent_session_id);
            let mut applied = AppliedProjectEnvironment { values };
            {
                // A resumed thread must not retain an explicitly set value
                // removed since its previous runtime selection.
                for name in inner.sessions[index].project_environment.values.0.keys() {
                    applied
                        .values
                        .0
                        .entry(project_environment_key(name))
                        .or_default();
                }
                inner.sessions[index].project_environment = applied.clone();
            }
            (applied, read_only_child)
        };
        let names: Vec<_> = applied.values.0.keys().map(String::as_str).collect();
        merge_owned_agent_shell_env_into_codex_config(
            &mut config,
            &applied.values.0,
            &names,
            &[],
            "Project",
        )?;
        merge_read_only_git_environment(read_only_child, &mut config)?;
        Ok((config, engram_enabled))
    }

    fn session_is_acceptance_evaluator_child(&self, session_id: &str) -> bool {
        let inner = self.inner.lock().expect("state mutex poisoned");
        session_is_acceptance_evaluator_child_locked(&inner, session_id)
    }

    pub(crate) fn termal_delegation_mcp_codex_config_with_engram(
        &self,
        parent_session_id: &str,
        engram: Option<TermalDelegationMcpStdioConfig>,
        codex_home: Option<&FsPath>,
    ) -> Result<Value> {
        let command = termal_delegation_mcp_current_exe()?;
        let base_url = self.local_http_base_url();
        let seeded_config = match codex_home.map(load_seeded_shared_codex_thread_config) {
            Some(Ok(config)) => config,
            Some(Err(err)) => {
                eprintln!(
                    "codex thread config warning> {err:#}; using TermAl-owned configuration only"
                );
                SeededCodexThreadConfig::default()
            }
            None => SeededCodexThreadConfig::default(),
        };
        let SeededCodexThreadConfig {
            mcp_servers: mut servers,
            shell_environment_policy,
        } = seeded_config;
        // A Codex child runs with approval policy `never` and puts no tool
        // call to the host, so for an acceptance evaluator only the absence
        // of a server keeps the tracker's tools from it. The user's servers
        // may include the tracker's under any name; an evaluator gets the
        // TermAl-owned servers alone, and no tracker descriptor even if a
        // caller passes one. This withholds the tracker's MCP tools; the
        // tracker's CLI in the child's shell is held by Codex's read-only
        // sandbox, which an evaluator runs in (`shared_codex_profile.rs`).
        let acceptance_evaluator = self.session_is_acceptance_evaluator_child(parent_session_id);
        let (read_only_child, session_role) = {
            let inner = self.inner.lock().expect("state mutex poisoned");
            let read_only_child =
                session_is_read_only_delegation_child_locked(&inner, parent_session_id);
            let session_role = (!acceptance_evaluator)
                .then(|| inner.find_session_index(parent_session_id))
                .flatten()
                .map(|index| &inner.sessions[index])
                .filter(|record| {
                    record.is_local_session()
                        && !record.hidden
                        && record.session.parent_delegation_id.is_none()
                })
                .and_then(|record| record.session.role.clone());
            (read_only_child, session_role)
        };
        let termal_env = termal_agent_process_env_with_command_and_role(
            &command,
            parent_session_id,
            &base_url,
            session_role.as_deref(),
        );
        let engram = if acceptance_evaluator {
            servers.clear();
            None
        } else {
            engram
        };

        // Thread-level `config.mcp_servers` replaces Codex's whole configured
        // table. Begin with the user table copied into the shared CODEX_HOME,
        // then overlay TermAl-owned names so a seeded collision cannot redirect
        // delegation or Engram traffic to an arbitrary process.
        let termal_config =
            termal_delegation_mcp_codex_config_with_command(&command, parent_session_id, &base_url);
        let termal_servers = termal_config
            .get("mcp_servers")
            .and_then(Value::as_object)
            .context("TermAl Codex delegation MCP baseline should contain mcp_servers")?;
        servers.extend(termal_servers.clone());
        let mut config = json!({ "mcp_servers": servers });
        if let Some(policy) = shell_environment_policy {
            config
                .as_object_mut()
                .context("TermAl Codex config should be an object")?
                .insert("shell_environment_policy".to_owned(), Value::Object(policy));
        }
        merge_owned_agent_shell_env_into_codex_config(
            &mut config,
            &termal_env,
            &TERMAL_OWNED_AGENT_PROCESS_ENV_NAMES,
            &TERMAL_AGENT_PROCESS_ENV_NAMES,
            "TermAl",
        )?;
        if let Some(engram) = engram {
            let mut tracker = serde_json::to_value(&engram)
                .context("Engram Codex MCP descriptor should serialize")?;
            if read_only_child {
                // Approval is per tool, not per argument. The tracker must
                // enforce peek-only next and memories without a generation.
                // Never approve these tools against an unrestricted server.
                tracker["args"]
                    .as_array_mut()
                    .context("Engram MCP args should be an array")?
                    .push(json!("--read-only"));
                let words = ENGRAM_MCP_READ_TOOLS
                    .iter()
                    .map(|(word, _)| *word)
                    .collect::<Vec<_>>();
                tracker["enabled_tools"] = json!(words);
                tracker["tools"] = Value::Object(
                    words
                        .into_iter()
                        .map(|word| (word.to_owned(), json!({ "approval_mode": "approve" })))
                        .collect(),
                );
            }
            config
                .get_mut("mcp_servers")
                .and_then(Value::as_object_mut)
                .context("TermAl Codex delegation MCP config should contain mcp_servers")?
                .insert(ENGRAM_MCP_SERVER_NAME.to_owned(), tracker);
            merge_owned_agent_shell_env_into_codex_config(
                &mut config,
                &engram.env,
                &ENGRAM_AGENT_PROCESS_ENV_NAMES,
                &ENGRAM_REQUIRED_AGENT_PROCESS_ENV_NAMES,
                "Engram MCP descriptor",
            )?;
        }

        merge_read_only_git_environment(read_only_child, &mut config)?;
        Ok(config)
    }
}

/// Codex uses one app-server for many TermAl sessions, so process-global
/// identity would attribute every shell to whichever session spawned the
/// server. A thread-scoped shell policy gives each start/resume request the
/// required TermAl identity and any present Engram identity while retaining
/// unrelated policy entries a future config composer may add.
pub(crate) fn merge_owned_agent_shell_env_into_codex_config(
    config: &mut Value,
    source_env: &BTreeMap<String, String>,
    owned_names: &[&str],
    required_names: &[&str],
    source_label: &str,
) -> Result<()> {
    for name in required_names {
        if !source_env.contains_key(*name) {
            bail!("{source_label} is missing required agent environment `{name}`");
        }
    }
    let config = config
        .as_object_mut()
        .context("TermAl Codex config should be an object")?;
    let policy = config
        .entry("shell_environment_policy")
        .or_insert_with(|| json!({}));
    let policy = policy
        .as_object_mut()
        .context("Codex shell_environment_policy should be an object")?;
    if let Some(include_only) = policy.get_mut("include_only") {
        let include_only = include_only
            .as_array_mut()
            .context("Codex shell_environment_policy.include_only should be an array")?;
        if !include_only.is_empty() {
            for name in owned_names {
                if !source_env.contains_key(*name) {
                    continue;
                }
                if !include_only
                    .iter()
                    .any(|entry| entry.as_str().is_some_and(|entry| entry == *name))
                {
                    include_only.push(Value::String((*name).to_owned()));
                }
            }
        }
    }
    let explicit = policy.entry("set").or_insert_with(|| json!({}));
    let explicit = explicit
        .as_object_mut()
        .context("Codex shell_environment_policy.set should be an object")?;
    remove_owned_agent_shell_env_collisions(explicit, owned_names, cfg!(windows));
    for name in owned_names {
        if let Some(value) = source_env.get(*name) {
            explicit.insert((*name).to_owned(), Value::String(value.clone()));
        }
    }
    Ok(())
}

pub(crate) fn remove_owned_agent_shell_env_collisions(
    explicit: &mut serde_json::Map<String, Value>,
    owned_names: &[&str],
    case_insensitive: bool,
) {
    explicit.retain(|existing, _| {
        !owned_names.iter().any(|owned| {
            if case_insensitive {
                existing.eq_ignore_ascii_case(owned)
            } else {
                existing == *owned
            }
        })
    });
}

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
    caller_requires_structured_review_result: OnceLock<bool>,
    /// Same snapshot again: only an evaluator child sees the submission tool.
    caller_allows_acceptance_evaluation: OnceLock<bool>,
    // Sleep hook for explicit safe-replay retries. Production uses
    // `std::thread::sleep`; tests inject a recording no-op so retry cadence is
    // asserted without real waiting (no-flaky-tests law: no timing
    // assumptions, no wall-clock dependence).
    safe_replay_retry_sleeper: fn(Duration),
    /// What a call that delivers a turn inline may spend beyond an ordinary
    /// request (`termal_delegation_turn_delivery_budget`); tests may inject
    /// a smaller one so a withheld response does not hold them for it.
    pub(crate) turn_delivery_budget: Duration,
    /// When enabled (Gemini ACP sessions), compacts verbose prose descriptions
    /// in `tools/list` while keeping every tool name, role filter, and JSON
    /// Schema structural constraint unchanged.
    compact_tools: bool,
}

/// Root-versus-child classification of the session a bridge serves. The
/// reviewer-only capability derived alongside it stays in the bridge cache;
/// callers outside the MCP gate only need the root/child answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CallerClassification {
    pub(crate) is_delegation_child: bool,
}

/// Why a caller could not be classified. Neither variant is cached.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum CallerClassificationFailure {
    /// `/api/state` could not be fetched or decoded (detail is the transport
    /// or response error text).
    BackendUnavailable(String),
    /// The state snapshot has no session with the serving id yet.
    SessionNotVisible,
}

pub(crate) fn delegation_child_session_ids(state: &Value) -> HashSet<&str> {
    state
        .get("delegations")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|delegation| delegation.get("childSessionId").and_then(Value::as_str))
        .filter(|session_id| !session_id.trim().is_empty())
        .collect()
}

pub(crate) fn delegation_child_requires_structured_review_result(
    state: &Value,
    child_session_id: &str,
) -> bool {
    state
        .get("delegations")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .any(|delegation| {
            delegation.get("childSessionId").and_then(Value::as_str) == Some(child_session_id)
                && delegation.get("mode").and_then(Value::as_str) == Some("reviewer")
                && delegation
                    .get("reviewResultRequired")
                    .and_then(Value::as_bool)
                    == Some(true)
        })
}

pub(crate) fn is_root_peer_session(session: &Value, delegation_child_ids: &HashSet<&str>) -> bool {
    session
        .get("parentDelegationId")
        .map_or(true, Value::is_null)
        && session
            .get("id")
            .and_then(Value::as_str)
            .map_or(true, |session_id| {
                !delegation_child_ids.contains(session_id)
            })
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
    fn with_safe_replay_retry_sleeper(mut self, sleeper: fn(Duration)) -> Self {
        self.safe_replay_retry_sleeper = sleeper;
        self
    }

    pub(crate) fn handle_message(&self, message: Value) -> Result<Option<Value>> {
        if let Some(batch) = message.as_array() {
            let mut responses = Vec::new();
            for item in batch {
                if let Some(response) = self.handle_single_message(item.clone())? {
                    responses.push(response);
                }
            }
            return Ok((!responses.is_empty()).then_some(Value::Array(responses)));
        }
        self.handle_single_message(message)
    }

    fn handle_single_message(&self, message: Value) -> Result<Option<Value>> {
        let id = message.get("id").cloned();
        let Some(id_for_response) = id.clone() else {
            if message.get("method").and_then(Value::as_str) == Some("notifications/initialized") {
                return Ok(None);
            }
            return Ok(None);
        };
        let method = match message.get("method").and_then(Value::as_str) {
            Some(method) => method,
            None => {
                return Ok(Some(mcp_json_rpc_error(
                    id_for_response,
                    -32600,
                    "Invalid request",
                )));
            }
        };
        let params = message.get("params").cloned().unwrap_or_else(|| json!({}));
        let result = match method {
            "initialize" => Ok(mcp_initialize_result()),
            "ping" => Ok(json!({})),
            "tools/list" => Ok(self.tools_list_for_caller()),
            "tools/call" => self.handle_tool_call(params),
            "notifications/initialized" => return Ok(None),
            _ => {
                return Ok(Some(mcp_json_rpc_error(
                    id_for_response,
                    -32601,
                    &format!("method `{method}` is not supported"),
                )));
            }
        };
        Ok(Some(match result {
            Ok(result) => mcp_json_rpc_result(id_for_response, result),
            Err(err) if err.downcast_ref::<TermalDurabilityPendingError>().is_some() => {
                mcp_json_rpc_durability_pending_error(
                    id_for_response,
                    err.downcast_ref::<TermalDurabilityPendingError>().unwrap(),
                )
            }
            Err(err) => {
                if let Some(failure) = err
                    .downcast_ref::<TermalDelegationApiError>()
                    .and_then(|error| error.output_limit)
                {
                    let envelope = failure.envelope();
                    let mut result = mcp_tool_text_result(&envelope, true);
                    result["structuredContent"] = envelope;
                    mcp_json_rpc_result(id_for_response, result)
                } else if let Some(envelope) = mailbox_unknown_outcome_envelope(&err) {
                    mcp_json_rpc_unknown_outcome_error(id_for_response, envelope)
                } else {
                    mcp_json_rpc_tool_error(id_for_response, err.to_string())
                }
            }
        }))
    }

    pub(crate) fn handle_tool_call(&self, params: Value) -> Result<Value> {
        let name = required_string(params.get("name"), "tool name")?;
        let arguments = params
            .get("arguments")
            .cloned()
            .unwrap_or_else(|| json!({}));
        // Peer/coordination tools (messaging, enumerating arbitrary sessions,
        // the project coordination board) are root-session only. A delegation
        // child (e.g. a read-only reviewer chewing on untrusted code) must not
        // reach them, so reject here as well as hiding them from tools/list.
        // Board scoping and every write authorization are also enforced by
        // the backend.
        if tool_requires_root_session(&name) || tool_requires_delegation_child(&name) {
            let caller_is_child = self.caller_is_delegation_child();
            if tool_requires_root_session(&name) && caller_is_child {
                bail!(
                    "`{name}` is not available to delegation-child sessions; peer and \
                     coordination tools are restricted to root sessions"
                );
            }
            if tool_requires_delegation_child(&name)
                && (!caller_is_child || !self.caller_requires_structured_review_result())
            {
                bail!(
                    "`{name}` is available only to a reviewer child that requires a structured result"
                );
            }
        }
        if matches!(
            name.as_str(),
            TERMAL_SUBMIT_ACCEPTANCE_EVALUATION_TOOL_NAME
                | TERMAL_READ_ACCEPTANCE_EVIDENCE_TOOL_NAME
        ) && !self.caller_allows_acceptance_evaluation()
        {
            bail!("`{name}` is available only to an acceptance evaluator child");
        }
        let result = match name.as_str() {
            "termal_spawn_session" => self.tool_spawn_session(arguments),
            "termal_list_delegations" => self.tool_list_delegations(arguments),
            "termal_get_session_status" => self.tool_get_session_status(arguments),
            "termal_get_session_result" => self.tool_get_session_result(arguments),
            "termal_cancel_session" => self.tool_cancel_session(arguments),
            "termal_resume_session" => self.tool_resume_session(arguments),
            "termal_followup_session" => self.tool_followup_session(arguments),
            "termal_submit_review_result" => self.tool_submit_review_result(arguments),
            "termal_evaluate_acceptance" => self.tool_evaluate_acceptance(arguments),
            "termal_replay_acceptance_evaluation" => {
                self.tool_replay_acceptance_evaluation(arguments)
            }
            "termal_submit_acceptance_evaluation" => {
                self.tool_submit_acceptance_evaluation(arguments)
            }
            "termal_read_acceptance_evidence" => self.tool_read_acceptance_evidence(arguments),
            "termal_send_to_session" => self.tool_send_to_session(arguments),
            "termal_list_sessions" => self.tool_list_sessions(arguments),
            "termal_federation_status" => self.tool_federation_status(arguments),
            "termal_list_mailboxes" => self.tool_list_mailboxes(arguments),
            "termal_read_mailbox" => self.tool_read_mailbox(arguments),
            "termal_read_mailbox_message" => self.tool_read_mailbox_message(arguments),
            "termal_acknowledge_mailbox" => self.tool_acknowledge_mailbox(arguments),
            "termal_board_list" => self.tool_board_list(arguments),
            "termal_board_get" => self.tool_board_get(arguments),
            "termal_board_set" => self.tool_board_set(arguments),
            "termal_wait_delegations" => self.tool_wait_delegations(arguments),
            "termal_resume_after_delegations" => self.tool_resume_after_delegations(arguments),
            "termal_resume_after_test_runs" => self.tool_resume_after_test_runs(arguments),
            "termal_name_source_root" => self.tool_name_source_root(arguments),
            "termal_release_named_root" => self.tool_release_named_root(arguments),
            other => Err(anyhow!("unknown TermAl delegation MCP tool `{other}`")),
        }?;
        Ok(mcp_tool_text_result(&result, false))
    }

    pub(crate) fn tool_spawn_session(&self, arguments: Value) -> Result<Value> {
        let include_session = match arguments.get("includeSession") {
            None => false,
            Some(Value::Bool(value)) => *value,
            Some(_) => bail!("includeSession must be a boolean"),
        };
        let prompt = required_string(arguments.get("prompt"), "prompt")?;
        let cwd = optional_string(arguments.get("cwd"));
        let resolved_prompt =
            self.resolve_spawn_prompt_if_agent_command(&prompt, cwd.as_deref())?;
        let mut body = serde_json::Map::new();
        body.insert("prompt".to_owned(), Value::String(resolved_prompt.prompt));
        if !insert_optional_string(&mut body, "title", arguments.get("title")) {
            if let Some(title) = resolved_prompt.title {
                body.insert("title".to_owned(), Value::String(title));
            }
        }
        if let Some(cwd) = cwd {
            body.insert("cwd".to_owned(), Value::String(cwd));
        }
        insert_optional_string(&mut body, "agent", arguments.get("agent"));
        insert_optional_string(&mut body, "model", arguments.get("model"));
        body.insert(
            "mode".to_owned(),
            optional_string(arguments.get("mode"))
                .or(resolved_prompt.mode)
                .map(Value::String)
                .unwrap_or_else(|| Value::String("reviewer".to_owned())),
        );
        let write_policy = arguments
            .get("writePolicy")
            .cloned()
            .or(resolved_prompt.write_policy);
        body.insert(
            "writePolicy".to_owned(),
            canonical_mcp_write_policy(write_policy)?,
        );
        // Single attempt: a spawn creates a child. The server binds the parent
        // and the child and delivers the child's first turn before it answers.
        let path = format!("/api/sessions/{}/delegations", self.serving_session_id);
        self.post_long_call(DelegationLongCall::Spawn, &path, &Value::Object(body))
            .map(|response| {
                if include_session {
                    response
                } else {
                    compact_mcp_spawn_result(response)
                }
            })
            .map_err(|err| {
                if termal_delegation_outcome_is_unknown(&err) {
                    let message = format!(
                        "the spawn's outcome is unknown: the child may already exist. Call \
                         termal_list_delegations before spawning again: {err}"
                    );
                    return termal_delegation_unknown_outcome(&err, message);
                }
                err
            })
    }

    fn tool_list_delegations(&self, _arguments: Value) -> Result<Value> {
        self.get_json(&format!(
            "/api/sessions/{}/delegations",
            self.serving_session_id
        ))
    }

    pub(crate) fn tool_evaluate_acceptance(&self, arguments: Value) -> Result<Value> {
        let mut body = serde_json::Map::new();
        body.insert(
            "workRef".to_owned(),
            Value::String(required_string(arguments.get("workRef"), "workRef")?),
        );
        insert_optional_string(&mut body, "agent", arguments.get("agent"));
        insert_optional_string(&mut body, "model", arguments.get("model"));
        if let Some(dispositions) = arguments.get("retiredCheckDispositions") {
            body.insert("retiredCheckDispositions".to_owned(), dispositions.clone());
        }
        if let Some(disposition) = arguments.get("rejectedCheckDisposition") {
            body.insert("rejectedCheckDisposition".to_owned(), disposition.clone());
        }
        if let Some(evidence) = arguments.get("criterionEvidence") {
            body.insert("criterionEvidence".to_owned(), evidence.clone());
        }
        insert_optional_string(
            &mut body,
            "reuseDelegationId",
            arguments.get("reuseDelegationId"),
        );
        let path = format!(
            "/api/sessions/{}/acceptance-evaluations",
            self.serving_session_id
        );
        // Single attempt: the host refuses a second active evaluator, but a
        // replay after the first one finished would still spawn another.
        self.post_long_call(
            DelegationLongCall::EvaluationRequest,
            &path,
            &Value::Object(body),
        )
        .map(|response| compact_acceptance_evaluation_request_result(&response))
        .map_err(|err| {
            if termal_delegation_outcome_is_unknown(&err) {
                let message = format!(
                    "the acceptance evaluation request outcome is unknown: an evaluator may \
                     already be running. Call termal_list_delegations before asking again: {err}"
                );
                return termal_delegation_unknown_outcome(&err, message);
            }
            err
        })
    }

    fn tool_read_acceptance_evidence(&self, arguments: Value) -> Result<Value> {
        let path = format!(
            "/api/sessions/{}/acceptance-evidence",
            self.serving_session_id
        );
        // The host's logical read key coalesces retries; this bridge never
        // substitutes another key or restarts the evidence scan.
        self.post_long_call(DelegationLongCall::EvidenceRead, &path, &arguments)
    }

    pub(crate) fn tool_submit_acceptance_evaluation(&self, arguments: Value) -> Result<Value> {
        let path = format!(
            "/api/sessions/{}/acceptance-evaluation",
            self.serving_session_id
        );
        // Single attempt: the tracker's attempt key, not this bridge, makes
        // the evaluator's own resend safe.
        self.post_long_call(DelegationLongCall::EvaluationSubmit, &path, &arguments)
            .map_err(|err| {
                if termal_delegation_outcome_is_unknown(&err) {
                    let message = format!(
                        "the submission's outcome is unknown: the tracker may hold it. Submit exactly \
                         the same verdicts again; the tracker replays them: {err}"
                    );
                    return termal_delegation_unknown_outcome(&err, message);
                }
                err
            })
    }

    fn resolve_spawn_prompt_if_agent_command(
        &self,
        prompt: &str,
        cwd: Option<&str>,
    ) -> Result<McpSpawnPrompt> {
        let Some(parsed) = parse_mcp_slash_command_prompt(prompt) else {
            return Ok(McpSpawnPrompt::literal(prompt));
        };
        let command_name =
            required_agent_command_name(Some(&Value::String(parsed.command_name.clone())))?;
        let resolved =
            match self.try_resolve_agent_command_for_spawn(&command_name, &parsed, cwd)? {
                Some(resolved) => resolved,
                None if cwd.is_none() => return Ok(McpSpawnPrompt::literal(prompt)),
                None => {
                    if self
                        .try_resolve_agent_command_for_spawn(&command_name, &parsed, None)?
                        .is_some()
                    {
                        bail!(
                            "agent command `{command_name}` was not found in requested cwd `{}`",
                            cwd.unwrap_or_default()
                        );
                    }
                    return Ok(McpSpawnPrompt::literal(prompt));
                }
            };
        let prompt = resolved
            .get("expandedPrompt")
            .or_else(|| resolved.get("visiblePrompt"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .with_context(|| {
                format!("agent command `{command_name}` resolved without prompt content")
            })?
            .to_owned();
        let title = resolved
            .pointer("/delegation/title")
            .or_else(|| resolved.get("title"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned);
        let mode = resolved
            .pointer("/delegation/mode")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned);
        let write_policy = resolved.pointer("/delegation/writePolicy").cloned();
        Ok(McpSpawnPrompt {
            prompt,
            title,
            mode,
            write_policy,
        })
    }

    fn try_resolve_agent_command_for_spawn(
        &self,
        command_name: &str,
        parsed: &McpSlashCommandPrompt,
        cwd: Option<&str>,
    ) -> Result<Option<Value>> {
        match self.resolve_agent_command_for_spawn(command_name, parsed, cwd) {
            Ok(resolved) => Ok(Some(resolved)),
            Err(err)
                if err
                    .downcast_ref::<TermalDelegationApiError>()
                    .is_some_and(TermalDelegationApiError::is_agent_command_not_found) =>
            {
                Ok(None)
            }
            Err(err) => Err(err),
        }
    }

    fn resolve_agent_command_for_spawn(
        &self,
        command_name: &str,
        parsed: &McpSlashCommandPrompt,
        cwd: Option<&str>,
    ) -> Result<Value> {
        let mut body = serde_json::Map::new();
        if let Some(arguments) = parsed.arguments.as_deref() {
            body.insert("arguments".to_owned(), Value::String(arguments.to_owned()));
        }
        if let Some(note) = parsed.note.as_deref() {
            body.insert("note".to_owned(), Value::String(note.to_owned()));
        }
        if let Some(cwd) = cwd {
            body.insert("cwd".to_owned(), Value::String(cwd.to_owned()));
        }
        body.insert("intent".to_owned(), Value::String("delegate".to_owned()));
        self.post_json(
            &format!(
                "/api/sessions/{}/agent-commands/{}/resolve",
                self.serving_session_id,
                encode_uri_component(command_name)
            ),
            &Value::Object(body),
        )
    }

    fn tool_get_session_status(&self, arguments: Value) -> Result<Value> {
        let delegation_id =
            required_path_identifier(arguments.get("delegationId"), "delegationId")?;
        self.get_json(&format!(
            "/api/sessions/{}/delegations/{}",
            self.serving_session_id, delegation_id
        ))
    }

    fn tool_get_session_result(&self, arguments: Value) -> Result<Value> {
        let delegation_id =
            required_path_identifier(arguments.get("delegationId"), "delegationId")?;
        let attempt = arguments
            .get("submissionAttempt")
            .map(|value| required_u64(Some(value), "submissionAttempt"))
            .transpose()?;
        if attempt.is_some_and(|attempt| attempt == 0 || attempt > u32::MAX as u64) {
            bail!("submissionAttempt must be a positive 32-bit integer");
        }
        let result_id = arguments
            .get("resultId")
            .map(|value| required_path_identifier(Some(value), "resultId"))
            .transpose()?;
        if result_id.is_some() && attempt.is_none() {
            bail!("resultId requires submissionAttempt");
        }
        let selection = format!(
            "{}{}",
            attempt
                .map(|a| format!("&submissionAttempt={a}"))
                .unwrap_or_default(),
            result_id
                .map(|id| format!("&resultId={}", encode_uri_component(&id)))
                .unwrap_or_default()
        );
        let output_offset = arguments
            .get("outputOffset")
            .map(|value| required_u64(Some(value), "outputOffset"))
            .transpose()?;
        let output_limit = arguments
            .get("outputLimit")
            .map(|value| required_u64(Some(value), "outputLimit"))
            .transpose()?;
        if output_offset.is_some() || output_limit.is_some() {
            let offset = output_offset.unwrap_or(0);
            let limit = output_limit.unwrap_or(4 * 1024);
            return self.get_json(&format!(
                "/api/sessions/{}/delegations/{}/result/output?offsetBytes={offset}&limitBytes={limit}{selection}",
                self.serving_session_id, delegation_id
            ));
        }
        let query = if selection.is_empty() {
            String::new()
        } else {
            format!("?{}", selection.trim_start_matches('&'))
        };
        self.get_json(&format!(
            "/api/sessions/{}/delegations/{}/result{query}",
            self.serving_session_id, delegation_id
        ))
    }

    fn tool_cancel_session(&self, arguments: Value) -> Result<Value> {
        let delegation_id =
            required_path_identifier(arguments.get("delegationId"), "delegationId")?;
        self.post_json(
            &format!(
                "/api/sessions/{}/delegations/{}/cancel",
                self.serving_session_id, delegation_id
            ),
            &json!({}),
        )
    }

    fn tool_resume_session(&self, arguments: Value) -> Result<Value> {
        let delegation_id =
            required_path_identifier(arguments.get("delegationId"), "delegationId")?;
        // Single attempt: a resume starts a fresh admission of the retained
        // prompt; the backend refuses a hold that does not offer it.
        self.post_json(
            &format!(
                "/api/sessions/{}/delegations/{}/resume",
                self.serving_session_id, delegation_id
            ),
            &json!({}),
        )
    }

    fn tool_followup_session(&self, arguments: Value) -> Result<Value> {
        let delegation_id =
            required_path_identifier(arguments.get("delegationId"), "delegationId")?;
        let message = required_string(arguments.get("message"), "message")?;
        let path = format!(
            "/api/sessions/{}/delegations/{}/followup",
            self.serving_session_id, delegation_id
        );
        self.decode_response_within(
            "POST",
            &path,
            self.allowance(DelegationLongCall::Followup),
            self.followup_request(&path, &json!({ "message": message }))
                .send(),
        )
    }

    pub(crate) fn followup_request(
        &self,
        path: &str,
        body: &Value,
    ) -> reqwest::blocking::RequestBuilder {
        // Single attempt: this operation re-arms a delegation and is NOT safe
        // to replay blindly. Allow all serial recovery waits before the normal
        // HTTP allowance for admission/persistence. Contended recovery fails
        // fast instead of waiting for another caller's resume lock.
        self.client
            .post(self.url(path))
            .timeout(self.allowance(DelegationLongCall::Followup))
            .json(body)
    }

    fn tool_submit_review_result(&self, arguments: Value) -> Result<Value> {
        self.post_json_with_safe_replay(
            &format!(
                "/api/sessions/{}/delegation-review-result",
                self.serving_session_id
            ),
            &arguments,
        )
    }

    pub(crate) fn tool_send_to_session(&self, arguments: Value) -> Result<Value> {
        // Keep both id and name forms within the same conservative identifier grammar.
        // A session NAME containing `/`, `\`, `?`, `#` or `%` is rejected here rather than
        // resolved; callers target such a session by its id (termal_list_sessions shows it).
        let session_ref = required_path_identifier(arguments.get("sessionId"), "sessionId")?;
        let message = required_string(arguments.get("message"), "message")?;
        let idempotency_key = required_string(arguments.get("idempotencyKey"), "idempotencyKey")?;
        if idempotency_key.len() > 256 {
            bail!("idempotencyKey exceeds 256 bytes");
        }
        // Decode before discovery or delivery. A typed request is never silently
        // downgraded to an ordinary message, including explicit null input.
        let test_request = arguments
            .get("testRequest")
            .map(|value| {
                let request: MailboxTestRequest =
                    serde_json::from_value(value.clone()).context("invalid testRequest")?;
                validate_mailbox_test_request(&request)
                    .map_err(|err| anyhow::anyhow!(err.message))?;
                Ok::<_, anyhow::Error>(request)
            })
            .transpose()?;
        // Agents routinely pass a session NAME here ("LegalCodex") rather than a TermAl id,
        // so resolve a name to its id before delivering. A value that already looks like a
        // TermAl id ("session-…") is used directly.
        let session_id = self.resolve_session_reference(&session_ref)?;
        let mut body = serde_json::Map::new();
        body.insert(
            "targetSessionId".to_owned(),
            Value::String(session_id.clone()),
        );
        body.insert("message".to_owned(), Value::String(message));
        body.insert("idempotencyKey".to_owned(), Value::String(idempotency_key));
        if let Some(test_request) = test_request {
            body.insert(
                "testRequest".to_owned(),
                serde_json::to_value(test_request)?,
            );
        }
        insert_optional_string(&mut body, "topic", arguments.get("topic"));
        insert_optional_string(&mut body, "stateStamp", arguments.get("stateStamp"));
        if let Some(class) = optional_string(arguments.get("class")) {
            body.insert("class".to_owned(), Value::String(class));
        }
        let path = format!("/api/sessions/{}/mailboxes/send", self.serving_session_id);
        let response = self
            .post_json_with_safe_replay_within(
                &path,
                &Value::Object(body),
                self.allowance(DelegationLongCall::MailboxSend),
            )
            .map_err(mailbox_send_bridge_error)?;
        let receipt =
            serde_json::from_value::<MailboxAppendReceipt>(response).map_err(|source| {
                mailbox_send_bridge_error(
                    TermalDelegationResponseError {
                        method: "POST",
                        path: path.clone(),
                        message: format!("mailbox send response shape was invalid: {source}"),
                    }
                    .into(),
                )
            })?;
        // The host's receipt carries its line (`receiptNote`), passed on as is.
        // An older host sends none, and its exact read has no current status
        // for a line to point to, so none is made up here.
        let mut response = serde_json::to_value(receipt)
            .context("failed to encode validated mailbox send receipt")?;
        let object = response
            .as_object_mut()
            .expect("serialized mailbox receipt should be an object");
        object.insert("sessionId".to_owned(), Value::String(session_id));
        object.insert("resolvedFrom".to_owned(), Value::String(session_ref));
        Ok(response)
    }

    pub(crate) fn tool_list_mailboxes(&self, _arguments: Value) -> Result<Value> {
        let mailboxes = self.get_json_with_safe_replay(&format!(
            "/api/sessions/{}/mailboxes?includeRelayAvailability=true",
            self.serving_session_id
        ))?;
        // Older hosts return the legacy array; new hosts explicitly separate
        // unavailable remote homes without inventing unread counts/history.
        if mailboxes.is_array() {
            Ok(json!({ "mailboxes": mailboxes }))
        } else {
            Ok(mailboxes)
        }
    }

    fn tool_board_list(&self, arguments: Value) -> Result<Value> {
        let mut query_pairs = Vec::new();
        if let Some(after_key) = arguments.get("afterKey") {
            let after_key = required_board_key_shaped(Some(after_key), "afterKey")?;
            query_pairs.push(format!("afterKey={after_key}"));
        }
        for field in ["limit", "snapshotGeneration", "knownGeneration"] {
            if let Some(value) = arguments.get(field) {
                let value = required_u64(Some(value), field)?;
                query_pairs.push(format!("{field}={value}"));
            }
        }
        let query = if query_pairs.is_empty() {
            String::new()
        } else {
            format!("?{}", query_pairs.join("&"))
        };
        self.get_json_with_safe_replay(&format!(
            "/api/sessions/{}/board{query}",
            self.serving_session_id
        ))
    }

    fn tool_board_get(&self, arguments: Value) -> Result<Value> {
        let key = required_board_key_shaped(arguments.get("key"), "key")?;
        self.get_json_with_safe_replay(&format!(
            "/api/sessions/{}/board/keys/{key}",
            self.serving_session_id
        ))
    }

    fn tool_board_set(&self, arguments: Value) -> Result<Value> {
        let key = required_board_key_shaped(arguments.get("key"), "key")?;
        let expected_revision =
            required_u64(arguments.get("expectedRevision"), "expectedRevision")?;
        let idempotency_key = required_string(arguments.get("idempotencyKey"), "idempotencyKey")?;
        let state_stamp = optional_nonempty_string(arguments.get("stateStamp"), "stateStamp")?;
        let correlation = BoardSetCorrelation {
            key: key.clone(),
            expected_revision,
            author_session_id: self.serving_session_id.clone(),
            value: arguments.get("value").cloned(),
            delete: arguments
                .get("delete")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            state_stamp: state_stamp.clone(),
        };
        let mut body = serde_json::Map::new();
        body.insert("key".to_owned(), Value::String(key));
        body.insert("expectedRevision".to_owned(), json!(expected_revision));
        body.insert("idempotencyKey".to_owned(), Value::String(idempotency_key));
        // The value/delete discriminator is forwarded verbatim; the backend
        // owns the mutual-exclusion rule and the store owns all content
        // validation, so their error messages surface unaltered.
        if let Some(value) = arguments.get("value") {
            body.insert("value".to_owned(), value.clone());
        }
        if let Some(delete) = arguments.get("delete") {
            body.insert("delete".to_owned(), delete.clone());
        }
        if let Some(state_stamp) = state_stamp {
            body.insert("stateStamp".to_owned(), Value::String(state_stamp));
        }
        let response = self
            .post_json_with_safe_replay(
                &format!("/api/sessions/{}/board/set", self.serving_session_id),
                &Value::Object(body),
            )
            .map_err(board_set_bridge_error)?;
        // Validate the receipt shape AND correlate it with the request: a
        // structurally valid 2xx for the wrong key/intent proves nothing
        // about the requested mutation, so a mismatch is treated exactly
        // like a malformed body — outcome unknown, retry same key (review,
        // mailbox #236-3).
        let path = format!("/api/sessions/{}/board/set", self.serving_session_id);
        let receipt =
            serde_json::from_value::<CoordinationBoardSetReceipt>(response).map_err(|source| {
                board_set_bridge_error(
                    TermalDelegationResponseError {
                        method: "POST",
                        path: path.clone(),
                        message: format!("failed to decode coordination board receipt: {source}"),
                    }
                    .into(),
                )
            })?;
        if let Err(mismatch) = correlate_board_receipt(&receipt, &correlation) {
            return Err(board_set_bridge_error(
                TermalDelegationResponseError {
                    method: "POST",
                    path,
                    message: format!(
                        "coordination board receipt does not correlate with the request ({mismatch})"
                    ),
                }
                .into(),
            ));
        }
        serde_json::to_value(&receipt).context("failed to re-encode coordination board receipt")
    }

    pub(crate) fn tool_read_mailbox(&self, arguments: Value) -> Result<Value> {
        let mailbox_id = required_path_identifier(arguments.get("mailboxId"), "mailboxId")?;
        let after_sequence = arguments
            .get("afterSequence")
            .map(|value| required_u64(Some(value), "afterSequence"))
            .transpose()?;
        let limit = arguments
            .get("limit")
            .map(|value| required_u64(Some(value), "limit"))
            .transpose()?
            .unwrap_or(50);
        // Transport-owned: model arguments cannot turn an agent read into UI preview.
        let mut body = json!({ "limit": limit, "issueReceipt": true });
        if let Some(read_key) = arguments.get("readKey") {
            body["readKey"] = json!(required_string(Some(read_key), "readKey")?);
        }
        if let Some(after_sequence) = after_sequence {
            body["afterSequence"] = json!(after_sequence);
        }
        let response = self.post_json_with_safe_replay(
            &format!(
                "/api/sessions/{}/mailboxes/{}/read",
                self.serving_session_id, mailbox_id
            ),
            &body,
        )?;
        let range: MailboxReadResponse =
            serde_json::from_value(response).context("mailbox read response shape was invalid")?;
        let mut result = json!({
            "mailboxId": mailbox_id,
            "messages": mcp_mailbox_messages(&range.messages, range.reader_session_id.as_deref().unwrap_or(&self.serving_session_id))?,
            "afterSequence": range.after_sequence,
            "processedThrough": range.processed_through,
            "receipt": range.receipt,
            "hasMore": range.has_more,
            "nextAfterSequence": range.next_after_sequence
        });
        if let Some(state) = range.receipt_state {
            result["receiptState"] = json!(state);
        }
        if let Some(key) = range.read_key {
            result["readKey"] = json!(key);
        }
        if let Some(id) = range.page_id {
            result["pageId"] = json!(id);
        }
        if let Some(generation) = range.cursor_generation {
            result["cursorGeneration"] = json!(generation);
        }
        Ok(result)
    }

    pub(crate) fn tool_read_mailbox_message(&self, arguments: Value) -> Result<Value> {
        let message_id = required_path_identifier(arguments.get("messageId"), "messageId")?;
        self.get_json_with_safe_replay(&format!(
            "/api/sessions/{}/mailbox-messages/{}",
            self.serving_session_id, message_id
        ))
    }

    pub(crate) fn tool_acknowledge_mailbox(&self, arguments: Value) -> Result<Value> {
        let mailbox_id = required_path_identifier(arguments.get("mailboxId"), "mailboxId")?;
        let no_continuation = arguments
            .get("noContinuation")
            .map(|value| {
                value
                    .as_bool()
                    .ok_or_else(|| anyhow!("noContinuation must be a boolean"))
            })
            .transpose()?
            .unwrap_or(false);
        if no_continuation && arguments.get("receipt").is_none() {
            bail!("noContinuation requires a receipt acknowledgement");
        }
        let mut body = if arguments.get("receipt").is_some() {
            if arguments.get("expectedProcessedThrough").is_some()
                || arguments.get("processedThrough").is_some()
            {
                bail!("Supply receipt OR both expectedProcessedThrough and processedThrough");
            }
            json!({"receipt": required_path_identifier(arguments.get("receipt"), "receipt")?})
        } else {
            let expected_processed_through = required_u64(
                arguments.get("expectedProcessedThrough"),
                "expectedProcessedThrough",
            )?;
            let processed_through =
                required_u64(arguments.get("processedThrough"), "processedThrough")?;
            json!({"expectedProcessedThrough": expected_processed_through, "processedThrough": processed_through})
        };
        if no_continuation {
            body["noContinuation"] = json!(true);
        }
        let path = format!(
            "/api/sessions/{}/mailboxes/{}/acknowledge",
            self.serving_session_id, mailbox_id
        );
        let response = self
            .post_json_with_safe_replay(&path, &body)
            .map_err(mailbox_acknowledgement_bridge_error)?;
        let summary = serde_json::from_value::<MailboxSummary>(response).map_err(|source| {
            mailbox_acknowledgement_bridge_error(
                TermalDelegationResponseError {
                    method: "POST",
                    path,
                    message: format!(
                        "mailbox acknowledgement response shape was invalid: {source}"
                    ),
                }
                .into(),
            )
        })?;
        serde_json::to_value(summary).context("failed to encode validated mailbox summary")
    }

    /// Resolves a peer session reference (an id or a name) to a VALIDATED target id.
    ///
    /// `mailbox-reference-` is reserved for typed federation mailbox handles and
    /// resolves with fresh proof before sending the canonical participant id.
    /// Other values prefixed `session-` are TermAl ids; remaining values are names matched
    /// case-insensitively via /api/state, across ALL projects (peer sessions frequently live
    /// in different projects). This is why a bare name — and the external Codex thread uuid
    /// shown in the UI — 404 without it. Ambiguous names and no match both return a guiding
    /// error.
    ///
    /// Exact ids skip target discovery through `/api/state`. The peer-tool gate performs one
    /// fail-safe caller-eligibility lookup and caches that immutable classification for the
    /// bridge lifetime, so sustained exact-id traffic does not serialize full state per
    /// message. The sender id remains path-validated by bridge construction, the target id is
    /// sent only as JSON. The backend validates native peers, or proves an explicit remote
    /// host/native locator through authenticated relay; hidden/child/missing targets are refused.
    /// Names still require
    /// the live root-session inventory for case-insensitive and ambiguity-aware resolution.
    pub(crate) fn resolve_session_reference(&self, reference: &str) -> Result<String> {
        if let Some(handle) = mailbox_reference_handle(reference)? {
            let value = self.get_json(&format!(
                "/api/sessions/{}/mailbox-references/{handle}/resolve",
                self.serving_session_id,
            ))?;
            let participant = value["participantId"]
                .as_str()
                .filter(|id| id.starts_with("domain-session-"))
                .ok_or_else(|| anyhow!("invalid mailbox reference resolution"))?;
            if value["id"].as_str() != Some(handle.as_str())
                || value["kind"] != "federationMailboxReference"
            {
                bail!("mailbox reference resolution identity mismatch");
            }
            return Ok(participant.to_owned());
        }
        if reference.starts_with("domain-session-") || reference.starts_with("relay-principal-") {
            return Ok(reference.to_owned());
        }
        if reference.starts_with("session-") {
            if reference == self.serving_session_id {
                bail!(
                    "`{reference}` is this session — termal_send_to_session delivers to a PEER \
                     session, not to yourself"
                );
            }
            return Ok(reference.to_owned());
        }

        // Keep the explicit native locator for backend relay admission. Turning
        // it into a domain principal would change delivery and wake ownership.
        if matches!(
            FederationMailboxAlias::parse(reference, None),
            Ok(FederationMailboxAlias::HostNative { .. })
        ) {
            return Ok(reference.to_owned());
        }
        let state = self.get_json("/api/state")?;
        if let Some((participants, unavailable, basis)) =
            self.domain_mailbox_participants_with_basis(&state, true)?
        {
            if !federation_directory_alias_available(reference, &unavailable, basis.as_ref()) {
                bail!(
                    "mailbox alias inventory is unavailable; use a known exact participant id or an explicit host: target on an available host"
                );
            }
            let target = resolve_domain_mailbox_reference_with_basis(
                &participants,
                reference,
                &self.serving_session_id,
                basis.as_ref(),
            )?;
            // A friendly display name must not silently select domain mail,
            // whose wake authority differs from the native session's mailbox.
            // Explicit domain aliases and ids keep their existing meaning.
            if target.starts_with("domain-session-")
                && !reference.starts_with("name:")
                && !reference.starts_with("host:")
            {
                let row = participants
                    .iter()
                    .find(|row| row["sessionId"] == target)
                    .ok_or_else(|| anyhow!("resolved mailbox participant is missing"))?;
                // Discovery already selects the usable native spelling for
                // this caller's role, or a domain id for sibling satellites.
                let native = row["name"].as_str().unwrap_or("");
                if native.starts_with("session-")
                    || matches!(
                        FederationMailboxAlias::parse(native, None),
                        Ok(FederationMailboxAlias::HostNative { .. })
                    )
                {
                    bail!(
                        "display-name send refused before saving; use exact native target `{native}`, or the exact domain principal id for intentional domain delivery"
                    );
                }
                bail!(
                    "display-name send refused before saving; no native route is listed for this peer from this host. For intentional domain delivery use exact principal `{target}`; domain delivery does not guarantee a native wake"
                );
            }
            return Ok(target);
        }
        let delegation_child_ids = delegation_child_session_ids(&state);
        let sessions = state
            .get("sessions")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or_default();
        let mut matches = sessions
            .iter()
            // Root sessions only — use both the direct parent link and the
            // durable delegation inventory so a stale/missing denormalized
            // link cannot turn a child into a peer target.
            .filter(|session| is_root_peer_session(session, &delegation_child_ids))
            .filter(|session| {
                session
                    .get("name")
                    .and_then(Value::as_str)
                    .is_some_and(|name| name.eq_ignore_ascii_case(reference))
            })
            .filter_map(|session| {
                let id = session.get("id").and_then(Value::as_str)?.to_owned();
                let project = session
                    .get("projectId")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                Some((id, project))
            })
            .collect::<Vec<_>>();
        match matches.len() {
            0 => bail!(
                "no root session has id or name `{reference}` — call termal_list_sessions to see \
                 the available sessions and their ids"
            ),
            1 => {
                let id = matches.remove(0).0;
                if id == self.serving_session_id {
                    bail!(
                        "`{reference}` is this session — termal_send_to_session delivers to a PEER \
                         session, not to yourself"
                    );
                }
                Ok(id)
            }
            _ => {
                let listed = matches
                    .iter()
                    .map(|(id, project)| format!("{id} (project {project})"))
                    .collect::<Vec<_>>()
                    .join(", ");
                bail!(
                    "session name `{reference}` is ambiguous — matches {listed}; pass the exact sessionId"
                )
            }
        }
    }

    /// The operator's resume-paused action, or with `dry_run` its listing.
    /// Single-attempt: a real run resumes queues, so it is never replayed.
    /// It waits for the host's run budget, not the ordinary request timeout,
    /// so the per-session outcomes reach the operator.
    pub(crate) fn resume_paused_queues(&self, dry_run: bool) -> Result<Value> {
        let path = "/api/queues/resume-paused";
        let timeout = RESUME_PAUSED_CALL_TIMEOUT.max(self.request_timeout);
        self.decode_response_within(
            "POST",
            path,
            timeout,
            self.client
                .post(self.url(path))
                .timeout(timeout)
                .json(&json!({ "dryRun": dry_run }))
                .send(),
        )
    }

    pub(crate) fn tool_list_sessions(&self, _arguments: Value) -> Result<Value> {
        // Peer discovery: resolve a session by name to its id for termal_send_to_session.
        // /api/state is metadata-only (no transcripts), so this is a cheap summary read.
        let state = self.get_json("/api/state")?;
        if let Some((participants, unavailable)) = self.domain_mailbox_participants(&state)? {
            return Ok(json!({"sessions":participants,"unavailableHosts":unavailable}));
        }
        let listed = mailbox_peer_session_listing(&state, false);
        Ok(json!({ "sessions": listed }))
    }

    fn tool_resume_after_delegations(&self, arguments: Value) -> Result<Value> {
        let delegation_ids =
            required_path_identifier_array(arguments.get("delegationIds"), "delegationIds")?;
        let mut body = serde_json::Map::new();
        body.insert(
            "delegationIds".to_owned(),
            Value::Array(delegation_ids.into_iter().map(Value::String).collect()),
        );
        if let Some(mode) = optional_string(arguments.get("mode")) {
            body.insert("mode".to_owned(), Value::String(mode));
        }
        insert_optional_string(&mut body, "title", arguments.get("title"));
        self.post_json(
            &format!("/api/sessions/{}/delegation-waits", self.serving_session_id),
            &Value::Object(body),
        )
    }

    /// A sibling of `termal_resume_after_delegations`, not an extension of it
    /// (docs/features/test-runs.md, run waits): a wait never mixes
    /// delegations and runs.
    fn tool_resume_after_test_runs(&self, arguments: Value) -> Result<Value> {
        let array = arguments
            .get("runIds")
            .and_then(Value::as_array)
            .context("runIds must be an array")?;
        let run_ids = array
            .iter()
            .map(|value| {
                let reference = required_string(Some(value), "runIds")?;
                if remote_test_run_reference(&reference)
                    .map_err(|error| anyhow!(error.message))?
                    .is_some()
                {
                    Ok(reference)
                } else {
                    required_path_identifier(Some(value), "runIds")
                }
            })
            .collect::<Result<Vec<_>>>()?;
        let mut body = serde_json::Map::new();
        body.insert(
            "runIds".to_owned(),
            Value::Array(run_ids.into_iter().map(Value::String).collect()),
        );
        if let Some(mode) = optional_string(arguments.get("mode")) {
            body.insert("mode".to_owned(), Value::String(mode));
        }
        insert_optional_string(&mut body, "title", arguments.get("title"));
        self.post_json(
            &format!("/api/sessions/{}/test-run-waits", self.serving_session_id),
            &Value::Object(body),
        )
    }

    fn tool_wait_delegations(&self, arguments: Value) -> Result<Value> {
        let delegation_ids =
            required_path_identifier_array(arguments.get("delegationIds"), "delegationIds")?;
        let mode = optional_string(arguments.get("mode")).unwrap_or_else(|| "all".to_owned());
        let mode = match mode.as_str() {
            "all" | "any" => mode,
            other => bail!("mode must be `all` or `any`, got `{other}`"),
        };
        let poll_interval_ms = optional_u64(arguments.get("pollIntervalMs"))
            .unwrap_or(TERMAL_DELEGATION_MCP_DEFAULT_WAIT_INTERVAL_MS)
            .clamp(100, 30_000);
        let timeout_ms = optional_u64(arguments.get("timeoutMs"))
            .unwrap_or(TERMAL_DELEGATION_MCP_DEFAULT_WAIT_TIMEOUT_MS)
            .min(TERMAL_DELEGATION_MCP_MAX_WAIT_TIMEOUT_MS);
        let deadline = std::time::Instant::now() + Duration::from_millis(timeout_ms);
        loop {
            let mut statuses = Vec::new();
            for id in &delegation_ids {
                statuses.push(self.get_json(&format!(
                    "/api/sessions/{}/delegations/{}",
                    self.serving_session_id, id
                ))?);
            }
            let terminal_count = statuses
                .iter()
                .filter(|status| {
                    delegation_status_from_response(status)
                        .is_some_and(is_terminal_delegation_status)
                })
                .count();
            // A held child needs the caller now; it ends the wait without
            // counting as terminal, and it has no result to fetch.
            let held_ids = delegation_ids
                .iter()
                .zip(&statuses)
                .filter(|(_, status)| delegation_status_from_response(status) == Some("held"))
                .map(|(id, _)| id.clone())
                .collect::<Vec<_>>();
            let attention_count = terminal_count + held_ids.len();
            let satisfied = if mode == "any" {
                attention_count > 0
            } else {
                attention_count == delegation_ids.len()
            };
            if satisfied {
                let mut results = Vec::new();
                for id in &delegation_ids {
                    if held_ids.contains(id) {
                        continue;
                    }
                    match self.get_json(&format!(
                        "/api/sessions/{}/delegations/{}/result",
                        self.serving_session_id, id
                    )) {
                        Ok(result) => results.push(json!({
                            "delegationId": id,
                            "result": result,
                        })),
                        Err(err) => results.push(json!({
                            "delegationId": id,
                            "error": err.to_string(),
                        })),
                    }
                }
                return Ok(json!({
                    "mode": mode,
                    "timedOut": false,
                    "waitOutcome": if held_ids.is_empty() { "completed" } else { "attentionRequired" },
                    "held": held_ids,
                    "statuses": statuses,
                    "results": results,
                }));
            }
            if std::time::Instant::now() >= deadline {
                return Ok(json!({
                    "mode": mode,
                    "timedOut": true,
                    "statuses": statuses,
                    "results": [],
                }));
            }
            // Never past the deadline: the next round answers timedOut then.
            std::thread::sleep(termal_delegation_wait_poll_sleep(
                Duration::from_millis(poll_interval_ms),
                deadline,
                std::time::Instant::now(),
            ));
        }
    }

    /// Whether the session this bridge serves is a delegation CHILD (a spawned reviewer /
    /// explorer / worker) rather than a root session. Peer tools are root-only, so a child
    /// must not enumerate or message arbitrary sessions. Root classification is
    /// conjunctive: both the session's parent marker and the durable delegation-child index
    /// must be clear. A repair can therefore restore a missing marker only after the index
    /// already classified that session as a child; a root grant cannot precede that repair.
    /// Fail SAFE: if the backend can't be reached or the caller can't be found, treat it as
    /// a child (deny peer tools).
    pub(crate) fn caller_is_delegation_child(&self) -> bool {
        self.caller_classification()
            .map_or(true, |classification| classification.is_delegation_child)
    }

    /// Resolves the serving session's classification from `/api/state`, caching
    /// a successful answer for the bridge lifetime. Failures are returned, not
    /// cached, so a transient backend outage or a state snapshot that does not
    /// yet show the caller can be retried on a later call. The MCP gate maps
    /// every failure to "child" (fail closed); the coordination CLI reports the
    /// exact reason instead.
    pub(crate) fn caller_classification(
        &self,
    ) -> std::result::Result<CallerClassification, CallerClassificationFailure> {
        if let Some(is_child) = self.caller_is_delegation_child.get() {
            return Ok(CallerClassification {
                is_delegation_child: *is_child,
            });
        }
        let state = match self.get_json("/api/state") {
            Ok(state) => state,
            Err(err) => {
                return Err(CallerClassificationFailure::BackendUnavailable(format!(
                    "{err:#}"
                )));
            }
        };
        let delegation_child_ids = delegation_child_session_ids(&state);
        // A snapshot without a sessions array is an unusable response from
        // the backend, not evidence about the caller.
        let Some(sessions) = state.get("sessions").and_then(Value::as_array) else {
            return Err(CallerClassificationFailure::BackendUnavailable(
                "the state snapshot has no `sessions` array".to_owned(),
            ));
        };
        // State delivery can briefly lag the caller's runtime startup, so an
        // absent caller is reported for this call only, never cached as a
        // lifetime denial.
        let Some(session) = sessions.iter().find(|session| {
            session.get("id").and_then(Value::as_str) == Some(self.serving_session_id.as_str())
        }) else {
            return Err(CallerClassificationFailure::SessionNotVisible);
        };
        let is_child = !is_root_peer_session(session, &delegation_child_ids);
        let requires_structured_review_result = is_child
            && delegation_child_requires_structured_review_result(&state, &self.serving_session_id);
        let allows_acceptance_evaluation = is_child
            && state
                .get("delegations")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .any(|d| {
                    d.get("childSessionId").and_then(Value::as_str)
                        == Some(self.serving_session_id.as_str())
                        && d.get("mode").and_then(Value::as_str) == Some("evaluator")
                        && d.get("acceptanceEvaluationAllowed")
                            .and_then(Value::as_bool)
                            == Some(true)
                });
        let _ = self
            .caller_allows_acceptance_evaluation
            .set(allows_acceptance_evaluation);
        let _ = self.caller_is_delegation_child.set(is_child);
        let _ = self
            .caller_requires_structured_review_result
            .set(requires_structured_review_result);
        Ok(CallerClassification {
            is_delegation_child: is_child,
        })
    }

    fn caller_requires_structured_review_result(&self) -> bool {
        let _ = self.caller_is_delegation_child();
        self.caller_requires_structured_review_result
            .get()
            .copied()
            .unwrap_or(false)
    }

    fn caller_allows_acceptance_evaluation(&self) -> bool {
        let _ = self.caller_is_delegation_child();
        self.caller_allows_acceptance_evaluation
            .get()
            .copied()
            .unwrap_or(false)
    }

    /// The advertised tool list for this bridge's caller. Root sessions do not
    /// see child-only submission tools; delegation children do not see peer or
    /// board tools.
    fn tools_list_for_caller(&self) -> Value {
        let mut result = mcp_tools_list_result();
        let caller_is_child = self.caller_is_delegation_child();
        if let Some(tools) = result.get_mut("tools").and_then(Value::as_array_mut) {
            tools.retain(|tool| {
                let Some(name) = tool.get("name").and_then(Value::as_str) else {
                    return true;
                };
                if matches!(
                    name,
                    TERMAL_SUBMIT_ACCEPTANCE_EVALUATION_TOOL_NAME
                        | TERMAL_READ_ACCEPTANCE_EVIDENCE_TOOL_NAME
                ) {
                    return caller_is_child && self.caller_allows_acceptance_evaluation();
                }
                if caller_is_child {
                    !tool_requires_root_session(name)
                        && (!tool_requires_delegation_child(name)
                            || self.caller_requires_structured_review_result())
                } else {
                    !tool_requires_delegation_child(name)
                }
            });
        }
        if self.compact_tools {
            compact_mcp_tools_list(&mut result);
        }
        result
    }

    pub(crate) fn get_json(&self, path: &str) -> Result<Value> {
        self.decode_response(
            "GET",
            path,
            self.client
                .get(self.url(path))
                .timeout(self.request_timeout)
                .send(),
        )
    }

    fn post_json(&self, path: &str, body: &Value) -> Result<Value> {
        self.decode_response(
            "POST",
            path,
            self.client
                .post(self.url(path))
                .timeout(self.request_timeout)
                .json(body)
                .send(),
        )
    }

    /// Explicit retry opt-in for operations whose callers have proved replay
    /// safe: pure reads, CAS acknowledgements/board writes, and
    /// idempotency-keyed mailbox appends. Generic bridge GET/POST helpers are
    /// deliberately single-attempt so future endpoints cannot inherit replay
    /// merely by returning matching prose.
    pub(crate) fn get_json_with_safe_replay(&self, path: &str) -> Result<Value> {
        self.request_json_with_safe_replay_retry("GET", path, self.request_timeout, |remaining| {
            self.client.get(self.url(path)).timeout(remaining).send()
        })
    }

    fn post_json_with_safe_replay(&self, path: &str, body: &Value) -> Result<Value> {
        self.post_json_with_safe_replay_within(path, body, self.request_timeout)
    }

    /// Replays a request while the backend answers with a typed safe-replay
    /// storage-busy rejection (see the clause constants above for why replay
    /// is provably safe). The closure rebuilds the request from scratch on every
    /// attempt — with a per-attempt HTTP timeout shrunk to the remaining
    /// overall budget — so GET and POST share one bounded policy and the
    /// whole helper can never exceed its `budget` of wall time (one
    /// `request_timeout`, or a longer allowance such as
    /// `DelegationLongCall::MailboxSend`; apart from scheduler overhead, the jittered
    /// sleeps burn down the same deadline). Anything else — transport failures, other
    /// statuses, even other 503s — returns on the first attempt untouched:
    /// without a recognized write or read safety clause there is no
    /// structural guarantee that replay is safe, and blind replay would be
    /// wrong.
    pub(crate) fn request_json_with_safe_replay_retry(
        &self,
        method: &'static str,
        path: &str,
        budget: Duration,
        send: impl Fn(Duration) -> std::result::Result<reqwest::blocking::Response, reqwest::Error>,
    ) -> Result<Value> {
        let deadline = std::time::Instant::now() + budget;
        let mut completed_attempts = 0u32;
        loop {
            completed_attempts += 1;
            let remaining = deadline
                .saturating_duration_since(std::time::Instant::now())
                .max(Duration::from_millis(1));
            // A transport error names the whole budget, not what this attempt
            // had left of it.
            let result = self.decode_response_within(method, path, budget, send(remaining));
            let retry = completed_attempts < TERMAL_DELEGATION_SAFE_REPLAY_RETRY_ATTEMPTS
                && result
                    .as_ref()
                    .err()
                    .is_some_and(error_is_safe_replay_service_unavailable);
            if !retry {
                return result;
            }
            let delay = safe_replay_retry_delay(&self.serving_session_id, completed_attempts);
            // Only sleep-and-replay when the remaining budget can fund the
            // delay AND leave a minimally useful request window; otherwise
            // surface the last typed rejection now. The comparison is
            // one-sided on purpose: elapsed time can only turn a would-be
            // replay into an immediate return, never the reverse, which keeps
            // short-budget behavior deterministic under arbitrary scheduling
            // stalls.
            let budget_left = deadline.saturating_duration_since(std::time::Instant::now());
            if budget_left <= delay + TERMAL_DELEGATION_SAFE_REPLAY_MIN_REPLAY_BUDGET {
                return result;
            }
            (self.safe_replay_retry_sleeper)(delay);
        }
    }

    pub(crate) fn url(&self, path: &str) -> String {
        format!("{}{}", self.base_url, path)
    }

    fn decode_response(
        &self,
        method: &'static str,
        path: &str,
        response: std::result::Result<reqwest::blocking::Response, reqwest::Error>,
    ) -> Result<Value> {
        self.decode_response_within(method, path, self.request_timeout, response)
    }
}

pub(crate) fn mailbox_send_bridge_error(err: anyhow::Error) -> anyhow::Error {
    if termal_delegation_outcome_is_unknown(&err) {
        let message = format!(
            "mailbox send receipt was not received; the append outcome is unknown. Retry with the \
             same idempotencyKey to recover the original receipt safely: {err}"
        );
        return termal_delegation_unknown_outcome(&err, message);
    }
    err
}

/// Request-side snapshot used to correlate a board set receipt with the
/// intent that produced it (review, mailbox #236-3).
struct BoardSetCorrelation {
    key: String,
    expected_revision: u64,
    author_session_id: String,
    value: Option<Value>,
    delete: bool,
    state_stamp: Option<String>,
}

/// A receipt confirms the requested mutation only when every request-visible
/// field lines up. Duplicate replays still correlate: the durable original
/// was the identical request. Returns the first mismatch as text.
fn correlate_board_receipt(
    receipt: &CoordinationBoardSetReceipt,
    correlation: &BoardSetCorrelation,
) -> std::result::Result<(), String> {
    if receipt.key != correlation.key {
        return Err(format!(
            "receipt key `{}` != requested `{}`",
            receipt.key, correlation.key
        ));
    }
    if receipt.author_session_id != correlation.author_session_id {
        return Err(format!(
            "receipt author `{}` != caller `{}`",
            receipt.author_session_id, correlation.author_session_id
        ));
    }
    if receipt.prior_revision != correlation.expected_revision {
        return Err(format!(
            "receipt priorRevision {} != expectedRevision {}",
            receipt.prior_revision, correlation.expected_revision
        ));
    }
    // The 2xx body is untrusted input: checked_add keeps a hostile
    // priorRevision of u64::MAX a correlation mismatch instead of a
    // debug-build overflow panic (review, mailbox #239).
    if receipt
        .prior_revision
        .checked_add(1)
        .is_none_or(|successor| receipt.revision != successor)
    {
        return Err(format!(
            "receipt revision {} is not priorRevision {} + 1",
            receipt.revision, receipt.prior_revision
        ));
    }
    if receipt.deleted != correlation.delete {
        return Err(format!(
            "receipt deleted={} != requested delete={}",
            receipt.deleted, correlation.delete
        ));
    }
    if correlation.delete {
        // A tombstone receipt must carry the structurally null value; a
        // deleted:true receipt with a non-null value is not OUR delete
        // (review, mailbox #239).
        if receipt.value != Value::Null {
            return Err("receipt claims deletion but carries a non-null value".to_owned());
        }
    } else {
        let requested_value = correlation.value.as_ref().cloned().unwrap_or(Value::Null);
        if receipt.value != requested_value {
            return Err("receipt value differs from the requested value".to_owned());
        }
    }
    if receipt.state_stamp != correlation.state_stamp {
        return Err(format!(
            "receipt stateStamp {:?} != requested {:?}",
            receipt.state_stamp, correlation.state_stamp
        ));
    }
    Ok(())
}

/// Board mutations mirror mailbox sends' unknown-outcome discipline: when
/// transport fails or a 2xx body cannot be decoded, the write may or may not
/// have committed, so the caller must retry the EXACT same intent with the
/// SAME idempotencyKey — a committed original then replays as
/// `duplicate: true`, an uncommitted one applies fresh. Typed non-2xx API
/// errors (400/404/409/503) pass through unchanged: their outcome is known.
fn board_set_bridge_error(err: anyhow::Error) -> anyhow::Error {
    if termal_delegation_outcome_is_unknown(&err) {
        return anyhow!(
            "board update receipt was not received; the write outcome is unknown. Retry the \
             exact same request with the SAME idempotencyKey: a committed write replays as \
             duplicate=true, an uncommitted one applies cleanly: {err}"
        );
    }
    err
}

/// An acknowledgement whose outcome is unknown keeps the host's status when
/// the host itself reported it, so the MCP client gets the typed result.
fn mailbox_acknowledgement_bridge_error(err: anyhow::Error) -> anyhow::Error {
    if termal_delegation_outcome_is_unknown(&err) {
        let message = format!(
            "mailbox acknowledgement response was not received; the cursor outcome is unknown. \
             For receipt acknowledgement, retry the same receipt unchanged. \
             Legacy numeric clients: call termal_read_mailbox with afterSequence omitted, \
             reconcile unread bodies, then use read.processedThrough as expectedProcessedThrough: {err}"
        );
        return termal_delegation_unknown_outcome(&err, message);
    }
    err
}

#[derive(Debug)]
pub(crate) struct TermalDelegationResponseError {
    pub(crate) method: &'static str,
    pub(crate) path: String,
    pub(crate) message: String,
}

impl std::fmt::Display for TermalDelegationResponseError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "TermAl delegation API {} {} returned an unusable successful response: {}",
            self.method, self.path, self.message
        )
    }
}

impl std::error::Error for TermalDelegationResponseError {}

#[derive(Debug)]
pub(crate) struct TermalDelegationTransportError {
    pub(crate) method: &'static str,
    pub(crate) path: String,
    pub(crate) phase: &'static str,
    pub(crate) timeout: Duration,
    pub(crate) source: reqwest::Error,
}

impl std::fmt::Display for TermalDelegationTransportError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let classification = if self.source.is_timeout() {
            format!("timed out after {:?}", self.timeout)
        } else if self.source.is_connect() {
            "could not connect".to_owned()
        } else {
            "transport failed".to_owned()
        };
        write!(
            formatter,
            "TermAl delegation API {} {} {} while {}: {}",
            self.method, self.path, classification, self.phase, self.source
        )
    }
}

impl std::error::Error for TermalDelegationTransportError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.source)
    }
}

#[derive(Debug)]
pub(crate) struct TermalDelegationApiError {
    pub(crate) status: StatusCode,
    pub(crate) message: String,
    pub(crate) output_limit: Option<OutputLimitResponse>,
}

impl TermalDelegationApiError {
    fn is_agent_command_not_found(&self) -> bool {
        self.status == StatusCode::NOT_FOUND && self.message == "agent command not found"
    }
}

/// True only for a typed safe-replay rejection whose body contains an exact
/// read/durable-append clause or a structural no-commit write clause. This
/// classifier is consulted only by explicit safe-replay call sites; generic
/// bridge requests remain single-attempt regardless of response prose.
pub(crate) fn error_is_safe_replay_service_unavailable(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<TermalDelegationApiError>()
        .is_some_and(|api_error| {
            api_error.status == StatusCode::SERVICE_UNAVAILABLE
                && message_carries_safe_replay_clause(&api_error.message)
        })
}

pub(crate) fn message_carries_safe_replay_clause(message: &str) -> bool {
    message.split(';').any(|clause| {
        let clause = clause.trim();
        clause == TERMAL_DELEGATION_SAFE_READ_RETRY_CLAUSE
            || clause == TERMAL_DELEGATION_DURABLE_APPEND_RETRY_CLAUSE
            || (clause.starts_with(TERMAL_DELEGATION_NO_COMMIT_CLAUSE_PREFIX)
                && clause.ends_with(TERMAL_DELEGATION_NO_COMMIT_CLAUSE_SUFFIX))
    })
}

/// Deterministic, session-stable jitter percentage in `75..=125`. Peers
/// released by the same saturation event dephase because their session ids
/// hash to different schedules, while any single bridge's schedule is exact
/// and test-assertable — no randomness, no clock reads (FNV-1a over the
/// session id and attempt number).
#[cfg(test)]
fn safe_replay_retry_jitter_percent(session_id: &str, completed_attempts: u32) -> u32 {
    session_stable_retry_jitter_percent(session_id, completed_attempts)
}

/// Backoff after the Nth failed attempt: base 200ms doubling per failure
/// (200/400/800/1600 across the four replays permitted by
/// `TERMAL_DELEGATION_SAFE_REPLAY_RETRY_ATTEMPTS`), scaled by the session's
/// deterministic jitter percentage.
fn safe_replay_retry_delay(session_id: &str, completed_attempts: u32) -> Duration {
    session_stable_retry_delay(
        TERMAL_DELEGATION_SAFE_REPLAY_RETRY_BASE_DELAY,
        session_id,
        completed_attempts,
    )
}

impl std::fmt::Display for TermalDelegationApiError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "TermAl delegation API returned {}: {}",
            self.status, self.message
        )
    }
}

impl std::error::Error for TermalDelegationApiError {}

pub(crate) fn run_delegation_mcp_bridge_with_options(
    serving_session_id: String,
    base_url: String,
    compact_tools: bool,
) -> Result<()> {
    let bridge = TermalDelegationMcpBridge::new(serving_session_id, base_url)?
        .with_compact_tools(compact_tools);
    let stdin = io::stdin();
    let mut stdout = io::stdout();
    for line in stdin.lock().lines() {
        let line = line.context("failed to read MCP stdin")?;
        let line = line.trim_start_matches('\u{feff}');
        if line.trim().is_empty() {
            continue;
        }
        let message: Value = serde_json::from_str(&line)
            .with_context(|| format!("failed to parse MCP JSON-RPC message: {line}"))?;
        if let Some(response) = bridge.handle_message(message)? {
            serde_json::to_writer(&mut stdout, &response)
                .context("failed to write MCP response JSON")?;
            stdout
                .write_all(b"\n")
                .context("failed to write MCP response newline")?;
            stdout.flush().context("failed to flush MCP response")?;
        }
    }
    Ok(())
}

fn mcp_initialize_result() -> Value {
    json!({
        "protocolVersion": TERMAL_DELEGATION_MCP_PROTOCOL_VERSION,
        "capabilities": {
            "tools": {},
        },
        "serverInfo": {
            "name": TERMAL_DELEGATION_MCP_SERVER_NAME,
            "version": env!("CARGO_PKG_VERSION"),
        },
    })
}

/// Transport-safety shape check for board keys crossing the bridge into URL
/// paths and query strings: ASCII lowercase alphanumerics plus `.`/`_`/`-`,
/// bounded by the store's shared byte limit. Deliberately LOOSER than the
/// store's segment grammar — the store remains the single validation
/// authority for structure; this only guarantees the characters cannot alter
/// the request's path or query framing (no `/`, `%`, `&`, `?`, `#`,
/// whitespace are possible). Exact `.` and `..` are rejected because URL
/// clients normalize those path segments before sending the request.
fn required_board_key_shaped(value: Option<&Value>, field: &str) -> Result<String> {
    let key = required_string(value, field)?;
    if matches!(key.as_str(), "." | "..")
        || key.len() > COORDINATION_BOARD_MAX_KEY_BYTES
        || !key.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'.' | b'_' | b'-')
        })
    {
        return Err(anyhow!(
            "{field} must be 1-{} bytes of lowercase alphanumerics, `.`, `_`, or `-`, and must \
             not be `.` or `..`",
            COORDINATION_BOARD_MAX_KEY_BYTES
        ));
    }
    Ok(key)
}

/// Peer and board tools operate on arbitrary root-session coordination state,
/// so they are restricted to root callers and hidden from / rejected for
/// delegation children. So is the run wait: the backend accepts it from root
/// sessions only (test_run_waits.rs).
fn tool_requires_root_session(name: &str) -> bool {
    matches!(
        name,
        "termal_send_to_session"
            | "termal_list_sessions"
            | "termal_federation_status"
            | "termal_list_mailboxes"
            | "termal_read_mailbox"
            | "termal_read_mailbox_message"
            | "termal_acknowledge_mailbox"
            | "termal_board_list"
            | "termal_board_get"
            | "termal_board_set"
            | "termal_resume_after_test_runs"
            | "termal_name_source_root"
            | "termal_release_named_root"
            | "termal_replay_acceptance_evaluation"
    )
}

fn tool_requires_delegation_child(name: &str) -> bool {
    name == TERMAL_SUBMIT_REVIEW_RESULT_TOOL_NAME
}

fn delegation_write_policy_input_schema() -> Value {
    // Moonshot's schema canonicalizer preserves anyOf and enum. The required,
    // distinct kind values make the alternatives mutually exclusive.
    json!({
        "description": "Worker mode requires isolatedWorktree and starts from committed base (default HEAD), without copying parent dirt. Other modes retain their existing workspace behavior. sharedWorktree is deferred. OpenCode rejects readOnly.",
        "anyOf": [
            {
                "type": "object",
                "required": ["kind"],
                "additionalProperties": false,
                "properties": {
                    "kind": { "type": "string", "enum": ["readOnly"] }
                }
            },
            {
                "type": "object",
                "required": ["kind", "ownedPaths"],
                "additionalProperties": false,
                "properties": {
                    "kind": { "type": "string", "enum": ["sharedWorktree"] },
                    "ownedPaths": {
                        "type": "array",
                        "minItems": 1,
                        "items": { "type": "string" }
                    }
                }
            },
            {
                "type": "object",
                "required": ["kind", "ownedPaths"],
                "additionalProperties": false,
                "properties": {
                    "kind": { "type": "string", "enum": ["isolatedWorktree"] },
                    "ownedPaths": {
                        "type": "array",
                        "minItems": 1,
                        "description": "For Workers these are advisory task/review hints, not enforced path ownership or containment.",
                        "items": { "type": "string" }
                    },
                    "worktreePath": { "type": ["string", "null"] },
                    "base": {
                        "type": ["string", "null"],
                        "description": "Worker-only Git ref or commit, default HEAD. Resolved once to an unambiguous commit stored as baseRevision."
                    }
                }
            }
        ]
    })
}

pub(crate) fn mcp_tools_list_result() -> Value {
    let write_policy_input_schema = delegation_write_policy_input_schema();
    let mut result = json!({
        "tools": [
            {
                "name": "termal_spawn_session",
                "description": "Create a TermAl child delegation under the current parent session. Returns compact metadata, delegationId and childSessionId by default; includeSession:true opts into the full response. Single-line prompts matching a known slash command are resolved before spawning. Mode defaults to reviewer when omitted, and reviewer mode supports only Claude, Codex or Kimi. Cursor and Gemini callers should pass explorer instead. OpenCode callers should pass explorer or worker together with isolatedWorktree because OpenCode does not support writePolicy readOnly.",
                "inputSchema": {
                    "type": "object",
                    "required": ["prompt"],
                    "properties": {
                        "prompt": {
                            "type": "string",
                            "description": "Task prompt. Single-line known slash commands are resolved with delegation intent before spawning."
                        },
                        "title": { "type": "string" },
                        "cwd": {
                            "type": "string",
                            "description": "Working directory for the spawned session. For single-line known slash-command prompts, cwd also scopes command resolution."
                        },
                        "agent": {
                            "type": "string",
                            "enum": ["Codex", "Claude", "Cursor", "Gemini", "OpenCode", "Kimi"],
                            "description": "Reviewer mode requires Claude, Codex or Kimi. Use explorer for Cursor or Gemini; use explorer or worker with isolatedWorktree for OpenCode."
                        },
                        "model": { "type": "string" },
                        "mode": {
                            "type": "string",
                            "enum": ["reviewer", "explorer", "worker"],
                            "description": "Defaults to reviewer when omitted. Reviewer mode requires Claude, Codex or Kimi; other ACP agents should pass explorer for inspection. Worker mode requires isolatedWorktree and starts a writable child at writePolicy.base (default HEAD); workspace separation is not containment."
                        },
                        "writePolicy": write_policy_input_schema,
                        "includeSession": {
                            "type": "boolean",
                            "default": false,
                            "description": "Return the full session and delegation response, including prompt copies. By default only compact metadata, ids and a short preview are returned."
                        }
                    }
                }
            },
            {
                "name": "termal_list_delegations",
                "description": "List compact metadata for every delegation owned by the current parent session. Use this to recover exact delegationId and childSessionId values after a spawn result or conversation context was truncated; the recovered ids can be passed directly to status, result, cancel, follow-up, wait, or resume tools. Same-title delegations remain separate. Takes no arguments.",
                "inputSchema": {
                    "type": "object",
                    "properties": {}
                }
            },
            {
                "name": "termal_get_session_status",
                "description": "Get a parent-scoped TermAl delegation status.",
                "inputSchema": {
                    "type": "object",
                    "required": ["delegationId"],
                    "properties": { "delegationId": { "type": "string" } }
                }
            },
            {
                "name": "termal_get_session_result",
                "description": "Get the current parent-scoped delegation result by default, or an immutable retained reviewer result with submissionAttempt. Worker results include the host-recorded base/worktree and child-reported handoff/test Notes; command statuses and child claims are not host-recorded verification. An actual native root of the original review project can read an exact submissionAttempt plus resultId as itself, without a parent grant or outage detection. This exact read is pure and nonexclusive; children, hidden/removed sessions, proxies and foreign-project roots gain no access. Legacy records without a provable original project return project_basis_missing. For authoritative untruncated child output, use outputOffset/outputLimit (256-8192 bytes), pinning the same submissionAttempt/resultId on every page. Worker workerOutputUnavailable:true means attribution is unavailable: output pages return only the summary with summaryFallback:true; inspect the child transcript separately, not this output route, for unattributed retained prose. Explorer/Worker originalOutputUnavailable:true means the original child transcript is unavailable on the host (for example, after child deletion), so output pages can return only the summary fallback with summaryFallback:true. Pending, missing, invalid and superseded states stay explicit; original results do not certify later inputs. This grants no child control, submission, gate credit or landing authority. Export each attempt to distinct immutable artifacts before follow-up.",
                "inputSchema": {
                    "type": "object",
                    "required": ["delegationId"],
                    "properties": {
                        "delegationId": { "type": "string" },
                        "submissionAttempt": {
                            "type": "integer", "minimum": 1, "maximum": u32::MAX,
                            "description": "Explicit retained reviewer submission attempt; omitted selects the current attempt."
                        },
                        "resultId": {
                            "type": "string",
                            "description": "Pin the immutable result identity returned with submissionAttempt; prevents mixed output pages."
                        },
                        "outputOffset": {
                            "type": "integer",
                            "minimum": 0,
                            "description": "Byte offset for an untruncated output page. Supplying this switches the tool from the compact packet to paged full output."
                        },
                        "outputLimit": {
                            "type": "integer",
                            "minimum": 256,
                            "maximum": 8192,
                            "description": "Maximum UTF-8 bytes in this full-output page (default 4096)."
                        }
                    }
                }
            },
            {
                "name": "termal_cancel_session",
                "description": "Cancel a parent-scoped TermAl delegation.",
                "inputSchema": {
                    "type": "object",
                    "required": ["delegationId"],
                    "properties": { "delegationId": { "type": "string" } }
                }
            },
            {
                "name": "termal_wait_delegations",
                "description": format!(
                    "Synchronously poll parent-scoped delegations until any/all are terminal or held, or timeout. A held child ends the wait with waitOutcome attentionRequired; it has not completed and has no result. A Codex caller is cut off after {} seconds, the delegation server's tool timeout, which covers the default wait on one delegation; a longer call gets Codex's error instead of the wait's answer, while the wait still runs here and holds this server's later calls, which Codex may cut while they wait though they still run: ask for a shorter timeoutMs, or schedule termal_resume_after_delegations instead of a long wait.",
                    termal_delegation_mcp_codex_tool_timeout_secs()
                ),
                "inputSchema": {
                    "type": "object",
                    "required": ["delegationIds"],
                    "properties": {
                        "delegationIds": { "type": "array", "items": { "type": "string" } },
                        "mode": { "type": "string", "enum": ["all", "any"] },
                        "pollIntervalMs": { "type": "integer" },
                        "timeoutMs": { "type": "integer" }
                    }
                }
            },
            {
                "name": "termal_resume_after_delegations",
                "description": "Schedule a durable TermAl backend resume wait for parent-scoped delegations. It wakes the parent once when all (mode all) or one (mode any) of them are terminal or held. A held child is reported with waitOutcome attentionRequired, its reason and supported actions; it has not completed, and a new wait is needed for its result after resuming it.",
                "inputSchema": {
                    "type": "object",
                    "required": ["delegationIds"],
                    "properties": {
                        "delegationIds": { "type": "array", "items": { "type": "string" } },
                        "mode": { "type": "string", "enum": ["all", "any"] },
                        "title": { "type": "string" }
                    }
                }
            },
            {
                "name": "termal_followup_session",
                "description": "Resume a COMPLETED parent-scoped TermAl delegation with a follow-up message. Fails if the delegation is still running (wait via termal_resume_after_delegations first) or if its child session was removed.",
                "inputSchema": {
                    "type": "object",
                    "required": ["delegationId", "message"],
                    "properties": {
                        "delegationId": { "type": "string" },
                        "message": { "type": "string" }
                    }
                }
            },
            {
                "name": TERMAL_SUBMIT_REVIEW_RESULT_TOOL_NAME,
                "description": TERMAL_SUBMIT_REVIEW_RESULT_TOOL_DESCRIPTION,
                "annotations": {
                    "title": "Submit delegated review result",
                    "readOnlyHint": false,
                    "destructiveHint": false,
                    "idempotentHint": true,
                    "openWorldHint": false
                },
                "inputSchema": {
                    "type": "object",
                    "additionalProperties": false,
                    "required": ["schemaVersion", "status", "summary", "findings", "commandsRun", "filesInspected", "notes", "suggestedTrackerUpdates"],
                    "properties": {
                        "schemaVersion": { "type": "integer", "const": 1 },
                        "status": { "type": "string", "enum": ["completed", "failed"] },
                        "summary": { "type": "string", "minLength": 1 },
                        "findings": {
                            "type": "array",
                            "items": {
                                "type": "object",
                                "additionalProperties": false,
                                "required": ["severity", "message"],
                                "properties": {
                                    "severity": { "type": "string", "enum": ["Critical", "High", "Medium", "Low", "Note"] },
                                    "file": { "type": "string" },
                                    "line": { "type": "integer", "minimum": 1 },
                                    "message": { "type": "string", "minLength": 1 }
                                }
                            }
                        },
                        "commandsRun": {
                            "type": "array",
                            "items": {
                                "type": "object",
                                "additionalProperties": false,
                                "required": ["command", "status"],
                                "properties": {
                                    "command": { "type": "string", "minLength": 1 },
                                    "status": { "type": "string", "enum": ["success", "error"] }
                                }
                            }
                        },
                        "filesInspected": { "type": "array", "items": { "type": "string", "minLength": 1 } },
                        "notes": { "type": "array", "items": { "type": "string", "minLength": 1 } },
                        "suggestedTrackerUpdates": { "type": "array", "items": { "type": "string", "minLength": 1 } }
                    }
                }
            },
            {
                "name": "termal_send_to_session",
                "description": "Durably append a routine message to the neutral mailbox shared with another root-level TermAl session, then best-effort wake that peer with metadata only. `sessionId` accepts an exact principal id or a listed session name. In domain mode, unprefixed display names are refused before saving with the listed native target when available, otherwise an explicit domain-only remedy that does not promise a native wake. Explicit domain aliases use name:<literal> or host:<host label or UUID>::<local name>; the list returns a usable native spelling or canonical domain id. On a satellite, local rows use bare ids, its configured central uses host:UUID::native-session-id, and other hosts use canonical domain ids. For ordinary remote native delivery, use host:<host UUID>::<native session-id> from the listed name: the backend proves that exact native root over the qualified pair and uses its existing native mailbox relay. Ordinary native mail and wakes use the enrolled, non-revoked, non-quarantined authenticated pair; they need no verification report or activation and grant no executor placement. Bare session ids are local-only; a UI proxy cannot initiate a remote send. Canonical domain principal ids keep domain routing and its separate wake-authority contract. Bare known-host-qualified forms are refused. Prefer an exact id for sustained traffic because names require peer discovery. `idempotencyKey` is required and sender-scoped: retrying the same intent returns the original message and dispatch outcome with duplicate=true; reusing it for different content conflicts. If transport fails before a receipt arrives, the append outcome is unknown: retry the exact same intent and key. Receipt `notificationDisposition` is the wake status AT SEND TIME and never changes; it is not current status. A receipt means the message is saved for the recipient, not delivered or read; `durableButNotWoken` means only that the wake was unconfirmed when sent, so do not resend on the receipt alone. `receiptNote` says this in one plain line naming the current-status read: termal_read_mailbox_message with this receipt's exact returned messageId. `senderProcessedThrough` is the sender's resulting durable cursor snapshot; `senderCursorAdvanced` says whether this append advanced it. A fresh send advances only over its own message when the cursor already sat immediately before it, never skipping unread inbound messages. A duplicate returns the current cursor snapshot and senderCursorAdvanced=false. Legacy numeric clients may use that snapshot for CAS; receipt acknowledgements keep the read receipt unchanged. The durable body is fetched through termal_read_mailbox. FIRE-AND-FORGET — there is no reply to await.",
                "inputSchema": {
                    "type": "object",
                    "required": ["sessionId", "message", "idempotencyKey"],
                    "properties": {
                        "sessionId": { "type": "string", "description": "Exact TermAl/domain principal id, listed session name, or typed federation mailbox-reference handle. In domain mode, unprefixed display names are refused before saving with the listed native target when available, otherwise an explicit domain-only remedy that does not promise a native wake. Explicit domain aliases use name:<literal> or host:<host label or UUID>::<local name>; host:<host UUID>::<native session-id> selects the exact remote native root through the authenticated native relay, with no display-name fallback or per-session manual join. Use the listed form for its documented native or domain delivery; bare session ids always select local roots. Canonical domain ids retain domain delivery. Bare known-host-qualified names are refused. Prefer the exact sessionId for automation. The mailbox-reference- prefix is reserved for handles, which require fresh resolution and never grant executor access." },
                        "message": { "type": "string" },
                        "idempotencyKey": { "type": "string", "maxLength": 256 },
                        "topic": { "type": "string" },
                        "stateStamp": { "type": "string" },
                        "testRequest": mailbox_test_request_input_schema(),
                        "class": {
                            "type": "string",
                            "enum": ["routine"],
                            "description": "Foundation mailboxes support routine delivery only. STOP/urgent delivery is intentionally inactive."
                        }
                    }
                }
            },
            {
                "name": "termal_list_sessions",
                "description": "List root-level sessions for termal_send_to_session. For ordinary remote native delivery, use the returned host:<host UUID>::<native session-id> name; sessionId retains the canonical domain principal for domain operations. In domain mode, name is a bare local native id, a usable host:<host UUID>::<native session-id> target, or an exact canonical domain id. If a satellite cannot reach its authenticated central directory, only local native roots are listed: name is the bare id and localName preserves the friendly label; global aliases remain unavailable. hostId and localSessionId are the exact host/native components; localName and hostName preserve friendly names. role reports the optional descriptive session role (local or federated) when set, or null when unset. agent, status, workdir, preview and projectId come from an exact existing session summary; unavailable or ambiguous metadata is null. These fields describe the summary and grant no routing or wake authority. The send backend proves exact native pairs over the qualified host link; they never fall back to names or require a manual session binding. Ordinary native mail and wakes require the enrolled authenticated pair, without a verification report or activation; execution authority stays separate. Explicit name:<literal> selects a literal domain name; bare known-host-qualified spellings are refused. Outside domain mode, name remains the local session display name. Excludes delegation-child sessions. Takes no arguments.",
                "inputSchema": {
                    "type": "object",
                    "properties": {}
                }
            },
            {
                "name": "termal_list_mailboxes",
                "description": "List durable neutral mailboxes for discovery, including participants, latest sequence, and this session's unread count. Takes no arguments. Listing is not required before reading a known mailbox id: call termal_read_mailbox with afterSequence omitted, process the bodies, then acknowledge using the returned cursor snapshot.",
                "inputSchema": {
                    "type": "object",
                    "properties": {}
                }
            },
            {
                "name": "termal_read_mailbox",
                "description": "Read a FIFO page without acknowledging it. Omit afterSequence to start at the durable cursor. Returns messages (including own sends): incoming bodies in full, own sends as headers with bodyOmitted:true; fetch an omitted body by id using termal_read_mailbox_message. Own headers still belong to the receipt page and must be processed before acknowledgement. Returns receipt, hasMore, nextAfterSequence and cursor metadata. Save receipt and acknowledge it unchanged only after processing the entire page, even if you send a reply meanwhile. Empty pages have no receipt. Process/ack pages in order; explicit afterSequence may replay history but cannot authorize skipping earlier visible messages. The server records issuance, not proof of reading or understanding. Legacy numeric clients remain supported with issuance validation; pre-upgrade reads may need repeating. A reply appended after reading is outside that receipt: acknowledge the original page, then read/process/acknowledge the next page including your reply. Numeric ACK through that unissued reply returns 409. The bridge sets issueReceipt itself; UI previews and old bridge binaries without that flag do not issue pages. Upgrade/restart an old bridge or use the current CLI; repeating its preview cannot repair missing issuance. A domain receiptPending page is readable but receipt=null grants no ACK or noContinuation authority. Repeat the identical read to resolve its bridge-owned key; readKeyExpired requires a fresh logical read.",
                "inputSchema": {
                    "type": "object",
                    "required": ["mailboxId"],
                    "properties": {
                        "mailboxId": { "type": "string" },
                        "afterSequence": { "type": "integer", "minimum": 0 },
                        "limit": { "type": "integer", "minimum": 1, "maximum": 200 }
                    }
                }
            },
            {
                "name": "termal_read_mailbox_message",
                "description": "Fetch one exact durable mailbox message by receipt messageId, with its CURRENT status as of the read, unlike the send receipt's `notificationDisposition`, which is the wake status AT SEND TIME. `currentStatus` is observed at `observedAt` by the mailbox's home: `notificationState` (the stored wake state), `recipientAcknowledged` (the recipient's own cursor has reached this message; the sender's never counts), and a plain-language `summary` that opens \"As of <observedAt>:\". For native relay, `relayProgress` separately reports home-confirmed queue admission and a timestamped target observation: recorded queue admission, recorded provider handoff, current queue membership, observed session holds and supported recovery. Target progress can be explicitly unavailable while the authoritative home read succeeds. Queue admission is not provider delivery; a recorded handoff is not completed work. An acknowledgement is the recipient's protocol acknowledgement, not proof the content was acted on, and a message can be acknowledged without any wake. When a remote mailbox home cannot answer, the call fails with `current status unavailable`, which says nothing about delivery; no stale state is substituted. The caller must be a current participant. This exact lookup issues no page receipt, moves no cursor and wakes nobody; range-read before acknowledging.",
                "inputSchema": {
                    "type": "object",
                    "required": ["messageId"],
                    "properties": {
                        "messageId": { "type": "string" }
                    }
                }
            },
            {
                "name": "termal_acknowledge_mailbox",
                "description": "After processing an entire read page, acknowledge with mailboxId and its unchanged receipt. Do not also send numeric boundaries. Receipts are participant/mailbox-bound, durable and safe to retry, even if sending or another acknowledgement advanced the cursor. A later page cannot skip an earlier unacknowledged visible page. On a gap, read from the current cursor and process that page first. Legacy expectedProcessedThrough/processedThrough remains a forward-only compare-and-swap, but every newly acknowledged visible message must have recorded issuance; on rejection, re-read. Neither path proves comprehension. ACK alone never suppresses a queued wake. For standalone local mailboxes, a full same-later-active-turn read and receipt ACK through its boundary, with no unread mail, is independent host coverage. Optional noContinuation:true on a local receipt ACK explicitly declares that all work through that exact mailbox receipt boundary is handled; use only after required replies and with no next-turn work owed. Later messages re-arm the wake. Numeric ACK cannot carry the declaration. For native relay and central-domain mailboxes, acknowledge the unchanged receipt without noContinuation and keep the owed continuation. Successful standalone declarations are durably audited, while coverage evidence is process-local and is lost on restart; retained, durability-held, Stopped or paused work stays protected.",
                "inputSchema": {
                    "type": "object",
                    "required": ["mailboxId"],
                    "properties": {
                        "mailboxId": { "type": "string" },
                        "receipt": { "type": "string", "minLength": 1 },
                        "noContinuation": { "type": "boolean", "default": false },
                        "expectedProcessedThrough": { "type": "integer", "minimum": 0 },
                        "processedThrough": { "type": "integer", "minimum": 0 }
                    }
                }
            },
            {
                "name": "termal_board_list",
                "description": "List this project's coordination board: small versioned JSON facts (LEVEL state — durable truth peers read at their own pace), the complement of mailbox messages (EDGE events that wake sessions). Board writes never wake anyone. Response carries the scope `generation` (bumps on every successful write); pass it back as `knownGeneration` on a later first-page call for a cheap unchanged short-circuit, or as `snapshotGeneration` with `afterKey` to continue pagination (a mutation between pages returns 409 — restart). Entries are sorted by key; deleted keys never appear.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "afterKey": { "type": "string" },
                        "limit": { "type": "integer", "minimum": 1, "maximum": 200 },
                        "snapshotGeneration": { "type": "integer", "minimum": 0 },
                        "knownGeneration": { "type": "integer", "minimum": 0 }
                    }
                }
            },
            {
                "name": "termal_board_get",
                "description": "Fetch one coordination board key's current head: value, per-key `revision` (CAS token for termal_board_set), `updatedAtGeneration` (scope generation when this key was last written), current whole-scope `scopeGeneration`, author, and `stateStamp`. Pass only `scopeGeneration` as knownGeneration for a later first-page list probe. Deleted or never-created keys return 404; a 404/409 `detail` may include the tombstone's revision, which is the deliberate-restore CAS token.",
                "inputSchema": {
                    "type": "object",
                    "required": ["key"],
                    "properties": {
                        "key": { "type": "string" }
                    }
                }
            },
            {
                "name": "termal_board_set",
                "description": "Create, update, or delete one coordination board key with compare-and-swap. `expectedRevision` 0 = create-only (key must never have existed; a tombstoned key 409s with its revision in `detail` — re-set AT that revision to consciously restore). Otherwise pass the exact current revision from get/list. Provide `value` (any JSON <=4KiB canonical, `null` is a real value) to set, or `delete: true` with NO value to delete (deletes need expectedRevision >= 1). `idempotencyKey` is required and author-scoped: retrying the same intent returns the original receipt with `duplicate: true`; reusing it for different content 409s. Writes NEVER wake peers — send a mailbox message if the change needs someone's attention now. Keys: 1-8 dotted segments, lowercase alphanumeric start, `_`/`-` allowed after (e.g. `activity.rust-suite`).",
                "inputSchema": {
                    "type": "object",
                    "required": ["key", "expectedRevision", "idempotencyKey"],
                    "properties": {
                        "key": { "type": "string" },
                        "value": {},
                        "delete": { "type": "boolean" },
                        "expectedRevision": { "type": "integer", "minimum": 0 },
                        "idempotencyKey": { "type": "string" },
                        "stateStamp": { "type": "string" }
                    }
                }
            }
        ]
    });
    // Spliced in rather than written above: that literal already sits at the
    // `json!` recursion limit, and these definitions belong to their module.
    insert_mcp_tool_after(
        &mut result,
        "termal_list_sessions",
        federation_status_tool_definition(),
    );
    insert_mcp_tool_after(
        &mut result,
        "termal_followup_session",
        acceptance_evaluation_request_tool_definition(),
    );
    insert_mcp_tool_after(
        &mut result,
        TERMAL_EVALUATE_ACCEPTANCE_TOOL_NAME,
        acceptance_evaluation_replay_tool_definition(),
    );
    insert_mcp_tool_after(
        &mut result,
        "termal_cancel_session",
        json!({
            "name": "termal_resume_session",
            "description": "Resume a HELD parent-scoped TermAl delegation: retry its retained prompt through a fresh admission. Allowed only when the delegation's hold lists the resume action; a hold whose delivery is unknown or that was stopped offers only cancel. The answer reports the delegation afterwards (queued while admitting, running, or held again).",
            "inputSchema": {
                "type": "object",
                "required": ["delegationId"],
                "properties": { "delegationId": { "type": "string" } }
            }
        }),
    );
    insert_mcp_tool_after(
        &mut result,
        TERMAL_SUBMIT_REVIEW_RESULT_TOOL_NAME,
        acceptance_evaluation_submit_tool_definition(),
    );
    insert_mcp_tool_after(
        &mut result,
        TERMAL_SUBMIT_ACCEPTANCE_EVALUATION_TOOL_NAME,
        acceptance_evidence_read_tool_definition(),
    );
    insert_mcp_tool_after(
        &mut result,
        "termal_resume_after_delegations",
        test_run_wait_tool_definition(),
    );
    insert_mcp_tool_after(
        &mut result,
        "termal_resume_after_test_runs",
        source_root_tool_definition(),
    );
    insert_mcp_tool_after(
        &mut result,
        "termal_name_source_root",
        named_root_release_tool_definition(),
    );
    // Keep one bootstrap body in tools/list; the other mailbox entry points
    // point to the read tool while retaining their tool-specific contracts.
    for tool in result["tools"]
        .as_array_mut()
        .expect("static MCP tools array")
    {
        if matches!(
            tool["name"].as_str(),
            Some(
                "termal_read_mailbox"
                    | "termal_send_to_session"
                    | "termal_list_mailboxes"
                    | "termal_acknowledge_mailbox"
            )
        ) {
            let protocol = if tool["name"] == "termal_read_mailbox" {
                TERMAL_MAILBOX_GUIDANCE
            } else {
                "Protocol: see termal_read_mailbox description"
            };
            tool["description"] = json!(format!(
                "{}\n\n{protocol}",
                tool["description"]
                    .as_str()
                    .expect("static tool description")
            ));
        }
    }
    result
}

/// `termal_resume_after_test_runs` (docs/features/test-runs.md, run waits).
fn test_run_wait_tool_definition() -> Value {
    json!({
        "name": "termal_resume_after_test_runs",
        "description": "Schedule a durable TermAl backend resume wait for test-launcher runs in this session's project (1 to 16 references, from RUN or STARTED). Bare run ids are local; host:<origin host UUID>::<native run id> observes an explicitly remote run through the authenticated native relay and matching validated logical project scope. Remote paths are never indexed locally. Missing or Unknown native facts remain pending; observed remote results grant no verification credit. Keep --notify END mail as the older-host/delivery fallback. End your turn after registration; TermAl resumes this session once when the wait settles. Local index lag uses one forced rescan.",
        "inputSchema": {
            "type": "object",
            "required": ["runIds"],
            "properties": {
                "runIds": { "type": "array", "items": { "type": "string" } },
                "mode": { "type": "string", "enum": ["all", "any"] },
                "title": { "type": "string" }
            }
        }
    })
}

fn insert_mcp_tool_after(result: &mut Value, after_name: &str, tool: Value) {
    let tools = result["tools"]
        .as_array_mut()
        .expect("static MCP tools array");
    let index = tools
        .iter()
        .position(|candidate| candidate["name"] == after_name)
        .expect("static MCP tool anchor");
    tools.insert(index + 1, tool);
}

fn compact_tool_summary(name: &str) -> Option<&'static str> {
    match name {
        "termal_send_to_session" => Some(
            "Append a routine message to a peer root session mailbox and best-effort wake it. Pass sessionId (exact id or host:<UUID>::<native id>) and stable idempotencyKey (retry identical intent/key). Fire-and-forget; read status via termal_read_mailbox_message.",
        ),
        TERMAL_EVALUATE_ACCEPTANCE_TOOL_NAME => Some(
            "Request Engram acceptance evaluation for workRef. Optional reuseDelegationId, agent (Claude/Codex), and model (requires agent). Wait via termal_resume_after_delegations if a delegationId is returned; otherwise follow the returned brief.",
        ),
        "termal_read_mailbox" => Some(
            "Read a FIFO mailbox page without acknowledging; omit afterSequence to start at the durable cursor. Process bodies in order (own sends have bodyOmitted:true), then acknowledge the unchanged receipt via termal_acknowledge_mailbox.",
        ),
        "termal_acknowledge_mailbox" => Some(
            "Acknowledge a processed mailbox page with mailboxId and its unchanged receipt (do not mix numeric fields). Optional noContinuation:true on standalone local receipt ACK declares all work through that boundary is handled.",
        ),
        "termal_list_sessions" => Some(
            "List root-level sessions for termal_send_to_session (excludes delegation children). Use returned host:<host UUID>::<native session-id> for ordinary remote native mail, or bare local ids; role reports descriptive session role.",
        ),
        "termal_read_mailbox_message" => Some(
            "Fetch one durable mailbox message by exact receipt messageId with its current home-observed delivery/wake status and recipient acknowledgement state. Does not issue a receipt, move cursors, or wake peers.",
        ),
        "termal_get_session_result" => Some(
            "Get a parent-scoped delegation result (originalOutputUnavailable:true means summary fallback only), or a retained reviewer result via submissionAttempt and resultId. Pass outputOffset/outputLimit (256-8192 bytes) for untruncated output.",
        ),
        "termal_spawn_session" => Some(
            "Create a TermAl child delegation under this parent session. Mode defaults to reviewer (Claude/Codex/Kimi only); use explorer for Cursor/Gemini, or explorer/worker with isolatedWorktree for OpenCode.",
        ),
        "termal_name_source_root" => Some(
            "Name the git worktree source root for an Engram work item you hold a live claim on (effective from next turn; omit path to clear). Name before first edit; evaluate while the worktree exists.",
        ),
        "termal_release_named_root" => Some(
            "Release one of your own retained named source roots no longer bound by a live claim, specifying work, generation, and audit reason.",
        ),
        "termal_board_set" => Some(
            "Create, update, or delete one coordination board key using CAS expectedRevision (0=create) and author-scoped idempotencyKey. Pass JSON value (<=4KiB) or delete:true. Never wakes peers.",
        ),
        "termal_board_list" => Some(
            "List this project's coordination board entries (versioned JSON facts; writes never wake peers). Pass knownGeneration for unchanged short-circuit or snapshotGeneration with afterKey to paginate.",
        ),
        "termal_wait_delegations" => Some(
            "Synchronously poll parent-scoped delegations until any/all are terminal or held, or timeout. Prefer termal_resume_after_delegations for long waits.",
        ),
        "termal_resume_after_test_runs" => Some(
            "Schedule a durable backend resume wait for 1-16 test-launcher runIds (bare local or host:<UUID>::<runId> remote). End turn after registering; TermAl resumes once settled.",
        ),
        TERMAL_SUBMIT_ACCEPTANCE_EVALUATION_TOOL_NAME => Some(
            "Record this evaluator's acceptance verdicts in Engram (one per criterion by number). Pass must cite evidence from the brief; echo attemptKey when supplied.",
        ),
        TERMAL_SUBMIT_REVIEW_RESULT_TOOL_NAME => Some(
            "Submit this reviewer delegation's structured review result with schemaVersion 1, status, summary, findings, commandsRun, filesInspected, notes, and suggestedTrackerUpdates.",
        ),
        _ => None,
    }
}

fn compact_description_text(text: &str, max_bytes: usize) -> String {
    let normalized = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if normalized.len() <= max_bytes {
        return normalized;
    }
    if max_bytes <= 3 {
        let mut end = max_bytes.min(normalized.len());
        while end > 0 && !normalized.is_char_boundary(end) {
            end -= 1;
        }
        return normalized[..end].to_owned();
    }
    let mut sentence_cut = None;
    for (idx, ch) in normalized.char_indices() {
        let end = idx + ch.len_utf8();
        if end > max_bytes {
            break;
        }
        if matches!(ch, '.' | '!' | '?')
            && normalized[end..]
                .chars()
                .next()
                .is_none_or(char::is_whitespace)
        {
            sentence_cut = Some(end);
        }
    }
    if let Some(end) = sentence_cut {
        if end * 2 >= max_bytes {
            return normalized[..end].to_owned();
        }
    }
    let limit = max_bytes - 3;
    let mut end = limit.min(normalized.len());
    while end > 0 && !normalized.is_char_boundary(end) {
        end -= 1;
    }
    let prefix = &normalized[..end];
    let cut = prefix
        .rfind(char::is_whitespace)
        .filter(|pos| *pos * 2 >= limit)
        .unwrap_or(end);
    format!("{}...", normalized[..cut].trim_end())
}

fn compact_schema_descriptions(schema: &mut Value, max_bytes: usize) {
    match schema {
        Value::Object(map) => {
            if let Some(Value::String(description)) = map.get_mut("description") {
                *description = compact_description_text(description, max_bytes);
            }
            for (key, value) in map.iter_mut() {
                if key == "properties" {
                    if let Value::Object(properties) = value {
                        for prop_schema in properties.values_mut() {
                            compact_schema_descriptions(prop_schema, max_bytes);
                        }
                    }
                } else if !matches!(
                    key.as_str(),
                    "description" | "default" | "const" | "enum" | "examples"
                ) {
                    compact_schema_descriptions(value, max_bytes);
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                compact_schema_descriptions(item, max_bytes);
            }
        }
        _ => {}
    }
}

pub(crate) fn compact_mcp_tools_list(result: &mut Value) {
    let Some(tools) = result.get_mut("tools").and_then(Value::as_array_mut) else {
        return;
    };
    for tool in tools {
        let name = tool.get("name").and_then(Value::as_str).map(str::to_owned);
        if let Some(Value::String(description)) = tool.get_mut("description") {
            let source = name
                .as_deref()
                .and_then(compact_tool_summary)
                .unwrap_or(description.as_str());
            *description = compact_description_text(source, COMPACT_MCP_TOOL_DESCRIPTION_MAX_BYTES);
        }
        if let Some(schema) = tool.get_mut("inputSchema") {
            compact_schema_descriptions(schema, COMPACT_MCP_SCHEMA_DESCRIPTION_MAX_BYTES);
        }
    }
}

pub(crate) fn mcp_json_rpc_result(id: Value, result: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result,
    })
}

fn mcp_json_rpc_error(id: Value, code: i64, message: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message,
        },
    })
}

fn mcp_json_rpc_tool_error(id: Value, message: String) -> Value {
    mcp_json_rpc_result(
        id,
        json!({
            "content": [{ "type": "text", "text": message }],
            "isError": true,
        }),
    )
}

pub(crate) fn mcp_tool_text_result(value: &Value, is_error: bool) -> Value {
    let text = serde_json::to_string_pretty(value).unwrap_or_else(|_| value.to_string());
    json!({
        "content": [{ "type": "text", "text": text }],
        "isError": is_error,
    })
}

fn required_string(value: Option<&Value>, label: &str) -> Result<String> {
    optional_string(value)
        .filter(|value| !value.is_empty())
        .with_context(|| format!("{label} is required"))
}

fn required_u64(value: Option<&Value>, label: &str) -> Result<u64> {
    value
        .and_then(Value::as_u64)
        .with_context(|| format!("{label} must be a non-negative integer"))
}

fn optional_nonempty_string(value: Option<&Value>, label: &str) -> Result<Option<String>> {
    let Some(value) = value else {
        return Ok(None);
    };
    let value = value
        .as_str()
        .with_context(|| format!("{label} must be a non-empty string"))?;
    if value.trim().is_empty() {
        bail!("{label} must be a non-empty string");
    }
    // Preserve the exact caller value. The board store includes stateStamp in
    // its idempotency request hash, so trimming here would make an MCP retry
    // disagree with the equivalent raw-HTTP request.
    Ok(Some(value.to_owned()))
}

pub(crate) fn required_path_identifier(value: Option<&Value>, label: &str) -> Result<String> {
    let value = required_string(value, label)?;
    if value
        .chars()
        .any(|ch| ch == '/' || ch == '?' || ch == '#' || ch == '%' || ch == '\\' || ch.is_control())
    {
        bail!("{label} must not contain /, \\, ?, #, %, or control characters");
    }
    if value == "." || value == ".." {
        bail!("{label} must not be . or ..");
    }
    Ok(value)
}

fn required_agent_command_name(value: Option<&Value>) -> Result<String> {
    let value = required_string(value, "command")?;
    if value
        .chars()
        .any(|ch| ch == '/' || ch == '?' || ch == '#' || ch == '\\' || ch.is_control())
    {
        bail!("command must not contain /, \\, ?, #, or control characters");
    }
    if value == "." || value == ".." {
        bail!("command must not be . or ..");
    }
    Ok(value)
}

pub(crate) fn optional_string(value: Option<&Value>) -> Option<String> {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

fn insert_optional_string(
    object: &mut serde_json::Map<String, Value>,
    key: &str,
    value: Option<&Value>,
) -> bool {
    if let Some(value) = optional_string(value) {
        object.insert(key.to_owned(), Value::String(value));
        true
    } else {
        false
    }
}

struct McpSpawnPrompt {
    prompt: String,
    title: Option<String>,
    mode: Option<String>,
    write_policy: Option<Value>,
}

impl McpSpawnPrompt {
    fn literal(prompt: &str) -> Self {
        Self {
            prompt: prompt.to_owned(),
            title: None,
            mode: None,
            write_policy: None,
        }
    }
}

struct McpSlashCommandPrompt {
    command_name: String,
    arguments: Option<String>,
    note: Option<String>,
}

/// Parses the single-line slash-command shape supported by `termal_spawn_session`.
///
/// Example: `/review-code staged -- include tests` resolves to command
/// `review-code`, arguments `staged`, and note `include tests`.
fn parse_mcp_slash_command_prompt(prompt: &str) -> Option<McpSlashCommandPrompt> {
    let prompt = prompt.trim_end();
    if prompt.contains('\n') || prompt.contains('\r') {
        return None;
    }
    let rest = prompt.strip_prefix('/')?;
    if rest.is_empty() {
        return None;
    }
    let mut parts = rest.splitn(2, char::is_whitespace);
    let command_name = parts.next()?;
    if command_name.is_empty() || command_name.contains('/') {
        return None;
    }
    let (arguments, note) = split_mcp_agent_command_tail(parts.next().unwrap_or_default());
    Some(McpSlashCommandPrompt {
        command_name: command_name.to_owned(),
        arguments,
        note,
    })
}

/// Splits slash-command tail text using the same `--` note separator as the UI.
/// Backtick-delimited examples are literal: only a run of the same width closes
/// them. An unfinished example keeps the remaining tail literal as well.
fn split_mcp_agent_command_tail(tail: &str) -> (Option<String>, Option<String>) {
    let trimmed = tail.trim();
    if trimmed.is_empty() {
        return (None, None);
    }
    let bytes = trimmed.as_bytes();
    let mut index = 0;
    let mut backtick_width = None;
    while index + 1 < bytes.len() {
        if bytes[index] == b'`' {
            let start = index;
            while index < bytes.len() && bytes[index] == b'`' {
                index += 1;
            }
            let width = index - start;
            match backtick_width {
                None => backtick_width = Some(width),
                Some(open_width) if open_width == width => backtick_width = None,
                _ => {}
            }
            continue;
        }
        if backtick_width.is_none()
            && bytes[index] == b'-'
            && bytes[index + 1] == b'-'
            && (index == 0 || bytes[index - 1].is_ascii_whitespace())
            && (index + 2 == bytes.len() || bytes[index + 2].is_ascii_whitespace())
        {
            let arguments = trimmed[..index].trim();
            let note = trimmed[index + 2..].trim();
            return (
                (!arguments.is_empty()).then(|| arguments.to_owned()),
                (!note.is_empty()).then(|| note.to_owned()),
            );
        }
        index += 1;
    }
    (Some(trimmed.to_owned()), None)
}

fn required_path_identifier_array(value: Option<&Value>, label: &str) -> Result<Vec<String>> {
    let array = value
        .and_then(Value::as_array)
        .with_context(|| format!("{label} must be an array"))?;
    let mut values = Vec::new();
    for item in array {
        values.push(required_path_identifier(Some(item), label)?);
    }
    if values.is_empty() {
        bail!("{label} must not be empty");
    }
    Ok(values)
}

fn optional_u64(value: Option<&Value>) -> Option<u64> {
    value.and_then(Value::as_u64)
}

fn canonical_mcp_write_policy(value: Option<Value>) -> Result<Value> {
    let value = value.unwrap_or_else(|| json!({ "kind": "readOnly" }));
    let policy: DelegationWritePolicy = serde_json::from_value(value)
        .context("writePolicy must use the canonical tagged object shape")?;
    serde_json::to_value(policy).context("failed to encode canonical writePolicy")
}

fn delegation_status_from_response(value: &Value) -> Option<&str> {
    value.pointer("/delegation/status").and_then(Value::as_str)
}

fn is_terminal_delegation_status(status: &str) -> bool {
    matches!(status, "completed" | "failed" | "canceled")
}

#[cfg(test)]
#[path = "delegation_mcp_tests.rs"]
pub(crate) mod delegation_mcp_tests;

#[path = "delegation_mcp_projection.rs"]
mod delegation_mcp_projection;
pub(crate) use delegation_mcp_projection::*;
#[path = "delegation_mcp_federation.rs"]
mod delegation_mcp_federation;
use delegation_mcp_federation::*;
