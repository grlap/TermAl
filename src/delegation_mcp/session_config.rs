// AppState's side of the server's configuration: the local base URL, and
// the Claude, ACP and Codex MCP configuration of a session or runtime,
// with the Engram server beside it, the seeded shared Codex thread
// configuration and the Codex per-tool approval entries that let a local
// Codex root under the Never approval policy call the mailbox and
// read-only coordination tools without approval. Does not own the
// per-command shapes (agent_config.rs). New file, split from delegation_mcp.rs.

use crate::claude_read_only_git::merge_read_only_git_environment;
use crate::delegation_mcp::agent_config::{
    TERMAL_AGENT_PROCESS_ENV_NAMES, TERMAL_DELEGATION_MCP_SERVER_NAME,
    TERMAL_OWNED_AGENT_PROCESS_ENV_NAMES, TermalDelegationMcpStdioConfig,
    default_termal_http_base_url, mcp_acp_server_from_stdio_config,
    merge_owned_agent_shell_env_into_codex_config, normalize_termal_http_base_url,
    termal_agent_process_env_with_command_and_role, termal_delegation_mcp_acp_servers_with_options,
    termal_delegation_mcp_claude_config_json_with_command,
    termal_delegation_mcp_codex_config_with_command, termal_delegation_mcp_current_exe,
};
use crate::engram_mcp_config::{
    ENGRAM_AGENT_PROCESS_ENV_NAMES, ENGRAM_MCP_READ_TOOLS, ENGRAM_MCP_SERVER_NAME,
    ENGRAM_REQUIRED_AGENT_PROCESS_ENV_NAMES, session_is_acceptance_evaluator_child_locked,
    session_is_read_only_delegation_child_locked,
};
use crate::project_environment::{
    AppliedProjectEnvironment, project_environment_for_session_locked, project_environment_key,
};
use crate::session_runtime::RuntimeToken;
use crate::state::AppState;
use crate::wire::{Agent, CodexApprovalPolicy};
use anyhow::{Context, Result, anyhow, bail};
use serde::Deserialize;
use serde_json::{Value, json};
use std::fs;
use std::path::Path as FsPath;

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
