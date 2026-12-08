// The spawn tool: `termal_spawn_session`, and resolving a single-line
// slash-command prompt to the agent command it names before the child is
// created. New file, split from delegation_mcp.rs.

use crate::delegation_mcp::arguments::{
    canonical_mcp_write_policy, insert_optional_string, optional_string,
    required_agent_command_name, required_string,
};
use crate::delegation_mcp::bridge::TermalDelegationMcpBridge;
use crate::delegation_mcp::http::TermalDelegationApiError;
use crate::delegation_mcp::projection::compact_mcp_spawn_result;
use crate::delegation_mcp::timeouts::{
    DelegationLongCall, termal_delegation_outcome_is_unknown, termal_delegation_unknown_outcome,
};
use crate::remote_ssh::encode_uri_component;
use anyhow::{Context, Result, bail};
use serde_json::Value;

impl TermalDelegationMcpBridge {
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

    pub(super) fn resolve_agent_command_for_spawn(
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

pub(super) struct McpSlashCommandPrompt {
    pub(super) command_name: String,
    pub(super) arguments: Option<String>,
    pub(super) note: Option<String>,
}

/// Parses the single-line slash-command shape supported by `termal_spawn_session`.
///
/// Example: `/review-code staged -- include tests` resolves to command
/// `review-code`, arguments `staged`, and note `include tests`.
pub(super) fn parse_mcp_slash_command_prompt(prompt: &str) -> Option<McpSlashCommandPrompt> {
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
pub(super) fn split_mcp_agent_command_tail(tail: &str) -> (Option<String>, Option<String>) {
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
