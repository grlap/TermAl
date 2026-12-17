// What an agent process is given to reach this server: the server's name
// and compact-tools flag, the TermAl environment variable names and
// values, the default base URL, the path of the executable to launch,
// the stdio, Claude, ACP and Codex MCP configuration for a command, and
// merging owned agent environment into a Codex configuration's shell
// policy. Does not own which session gets which configuration
// (session_config.rs). New file, split from delegation_mcp.rs.

use crate::delegation_mcp::timeouts::termal_delegation_mcp_codex_tool_timeout_secs;
use anyhow::{Context, Result, bail};
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::BTreeMap;

pub(crate) const TERMAL_DELEGATION_MCP_SERVER_NAME: &str = "termal-delegation";
pub(crate) const TERMAL_DELEGATION_MCP_COMPACT_TOOLS_FLAG: &str = "--compact-tools";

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
/// Per-command Codex launch identity injected by Codex itself for each tool
/// call. Scrubbed when spawning agent processes so a TermAl server started
/// from an outer Codex shell cannot leak stale Codex launch identity into
/// non-Codex agent sessions or nested Codex app-servers.
pub(crate) const CODEX_TOOL_LAUNCH_ENV_NAMES: [&str; 2] = ["CODEX_THREAD_ID", "CODEX_TOOL_CALL_ID"];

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
pub(super) struct TermalDelegationAcpMcpServer<'a> {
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

pub(super) fn termal_delegation_mcp_acp_server_from_stdio_config(
    server: &TermalDelegationMcpStdioConfig,
) -> TermalDelegationAcpMcpServer<'_> {
    mcp_acp_server_from_stdio_config(TERMAL_DELEGATION_MCP_SERVER_NAME, server)
}

pub(super) fn mcp_acp_server_from_stdio_config<'a>(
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
