// Claude CLI argument construction + inbound message shape parsing.
//
// Two concerns share this file because they both sit at the Claude
// protocol boundary but are too small to deserve separate modules:
//
// **Outbound argv construction** (called from `spawn.rs`;
// `session/config.rs` also calls `claude_cli_model_arg`):
//
// - `claude_cli_model_arg` — picks the `--model <slug>` or passes
//   through None to let Claude choose
// - `push_claude_cli_common_args` — shared argv for the long-lived stdio
//   runtime
// - `push_claude_cli_permission_args` — maps our
//   `ClaudeApprovalMode` enum to the right `--permission-mode` flag,
//   adds the settings overlay of a read-only session and the `--effort`
//   flag
// - `claude_cli_persistent_args` — argv for a long-lived stdio session,
//   matching the Claude Code VS Code extension process contract
// - `claude_cli_mcp_config_args` — the host-written MCP configuration,
//   alone when the session may use no other MCP server
//
// **Inbound message parsing** (called from `frame_application.rs` when a
// frame carries the session metadata):
//
// - `claude_model_options` — parses the list of models Claude
//   reports it can switch between; feeds the UI's model picker
// - `claude_agent_commands` — parses the slash-command catalog
//   Claude exposes; feeds the UI's command palette
// - `normalize_claude_agent_command_description` — strips the origin
//   suffix of a description (`(bundled)`, `(project)`, `(user)`) and
//   returns the description with the source that suffix names, or with
//   the source of a native command when it has no such suffix
// - `claude_model_badges` — the Recommended, Effort, Adaptive and Fast
//   badges of a model entry
// - `parse_claude_effort_level` — string → `ClaudeEffortLevel`
//   enum mapping
//
// Parsing on the Claude side uses duck-typed `serde_json::Value`
// lookups (vs Codex's typed JSON-RPC structs) because the Claude
// CLI's message shape changes with CLI version and we want to
// degrade gracefully when new / unknown fields appear.

use crate::claude::read_only_git::read_only_git_environment;
use crate::session::dedupe_agent_commands;
use crate::wire::{
    AgentCommand, AgentCommandKind, ClaudeApprovalMode, ClaudeEffortLevel, SessionModelOption,
};
use serde_json::{Value, json};
use std::path::Path as FsPath;

/// Returns the Claude CLI model argument, or None to use Claude's own default selector.
pub(crate) fn claude_cli_model_arg(model: &str) -> Option<&str> {
    let model = model.trim();
    if model.is_empty() || model.eq_ignore_ascii_case("default") {
        return None;
    }
    Some(model)
}

fn push_claude_cli_common_args(args: &mut Vec<String>, model: &str) {
    if let Some(model) = claude_cli_model_arg(model) {
        args.extend(["--model".to_owned(), model.to_owned()]);
    }
    args.extend([
        // Claude Code 2.1.220 requires --print when stream-json is used as
        // stdin input. In that mode stdin remains open and continues to accept
        // prompts, so the process is still the persistent editor-style bridge.
        "--print".to_owned(),
        "--verbose".to_owned(),
        "--output-format".to_owned(),
        "stream-json".to_owned(),
        "--setting-sources".to_owned(),
        "user,project,local".to_owned(),
        "--no-chrome".to_owned(),
    ]);
}

fn push_claude_cli_permission_args(
    args: &mut Vec<String>,
    approval_mode: ClaudeApprovalMode,
    effort: ClaudeEffortLevel,
) {
    if let Some(permission_mode) = approval_mode.initial_cli_permission_mode() {
        args.extend(["--permission-mode".to_owned(), permission_mode.to_owned()]);
    }
    if approval_mode == ClaudeApprovalMode::ReadOnlyAutoApprove {
        // Claude evaluates ask before inherited allow rules. Route every tool
        // through our host checker, including newly added tools and MCP calls.
        // Sandboxed Bash and permission hooks otherwise provide earlier allow
        // paths; hooks can also mutate the checkout without a tool request.
        // This process-only overlay preserves project commands/instructions and
        // does not rewrite user/project settings. Managed policy remains upstream.
        args.extend([
            "--settings".to_owned(),
            json!({
                "permissions": { "ask": ["*"] },
                "sandbox": { "autoAllowBashIfSandboxed": false },
                "disableAllHooks": true,
                "env": read_only_git_environment(true),
            })
            .to_string(),
        ]);
    }
    if let Some(effort) = effort.as_cli_value() {
        args.extend(["--effort".to_owned(), effort.to_owned()]);
    }
}

// Keep this aligned with Claude Code's editor-style bridge mode: TermAl owns
// the long-lived stdin/stdout transport, Claude reads user/project/local
// settings like the VS Code extension, no Chrome helper is launched, and
// replayed user messages preserve transcript continuity when resuming.
pub(crate) fn claude_cli_persistent_args(
    model: &str,
    approval_mode: ClaudeApprovalMode,
    effort: ClaudeEffortLevel,
    resume_session_id: Option<&str>,
) -> Vec<String> {
    let mut args = Vec::new();
    push_claude_cli_common_args(&mut args, model);
    args.extend([
        "--input-format".to_owned(),
        "stream-json".to_owned(),
        // UserPromptSubmit and other hooks may have side effects before an API
        // overload is reported. Include their lifecycle frames so the retry
        // safety latch can observe them and fail closed. A live Claude Code
        // 2.1.220 capture on 2026-07-29 verified SessionStart hook lifecycle
        // frames precede init/status/user-echo and the assistant/result frames.
        "--include-hook-events".to_owned(),
        "--include-partial-messages".to_owned(),
        "--permission-prompt-tool".to_owned(),
        "stdio".to_owned(),
        "--replay-user-messages".to_owned(),
    ]);
    push_claude_cli_permission_args(&mut args, approval_mode, effort);
    if let Some(resume_session_id) = resume_session_id {
        args.extend(["--resume".to_owned(), resume_session_id.to_owned()]);
    }
    args
}

/// Points Claude at the host-written MCP configuration. Claude also loads
/// servers from the user, project and local settings it reads; with
/// `host_servers_only` it loads the host's servers alone, so a server the
/// user's configuration names cannot reach a session that must have none.
/// The strict flag goes first because `--mcp-config` takes a list.
pub(crate) fn claude_cli_mcp_config_args(
    config_path: &FsPath,
    host_servers_only: bool,
) -> Vec<std::ffi::OsString> {
    let mut args = Vec::new();
    if host_servers_only {
        args.push("--strict-mcp-config".into());
    }
    args.push("--mcp-config".into());
    args.push(config_path.as_os_str().to_owned());
    args
}

/// Handles Claude model options.
pub(crate) fn claude_model_options(message: &Value) -> Option<Vec<SessionModelOption>> {
    let models = message.pointer("/response/response/models")?.as_array()?;
    Some(
        models
            .iter()
            .filter_map(|entry| {
                let value = entry
                    .get("value")
                    .or_else(|| entry.get("model"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|value| !value.is_empty())?
                    .to_owned();
                let label = entry
                    .get("displayName")
                    .or_else(|| entry.get("label"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|label| !label.is_empty())
                    .unwrap_or(&value)
                    .to_owned();
                let description = entry
                    .get("description")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|description| !description.is_empty())
                    .map(str::to_owned);
                Some(SessionModelOption {
                    label,
                    value,
                    description,
                    badges: claude_model_badges(entry),
                    supported_claude_effort_levels: entry
                        .get("supportedEffortLevels")
                        .and_then(Value::as_array)
                        .map(|levels| {
                            levels
                                .iter()
                                .filter_map(Value::as_str)
                                .filter_map(parse_claude_effort_level)
                                .collect::<Vec<_>>()
                        })
                        .unwrap_or_default(),
                    default_reasoning_effort: None,
                    supported_reasoning_efforts: Vec::new(),
                    service_tiers: Vec::new(),
                })
            })
            .collect(),
    )
}

/// Handles Claude agent commands.
pub(crate) fn claude_agent_commands(message: &Value) -> Option<Vec<AgentCommand>> {
    let commands = message.pointer("/response/response/commands")?.as_array()?;
    let parsed = commands
        .iter()
        .filter_map(|entry| {
            let name = entry
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())?
                .to_owned();
            let raw_description = entry
                .get("description")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            let (description, source) = normalize_claude_agent_command_description(raw_description);
            let argument_hint = entry
                .get("argumentHint")
                .or_else(|| entry.get("argument_hint"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_owned);
            Some(AgentCommand {
                kind: AgentCommandKind::NativeSlash,
                name: name.clone(),
                description,
                content: format!("/{name}"),
                source,
                argument_hint,
                resolver_frontmatter: None,
                resolver_frontmatter_trusted: false,
            })
        })
        .collect::<Vec<_>>();
    if parsed.is_empty() {
        return None;
    }
    Some(dedupe_agent_commands(parsed))
}

/// Normalizes Claude agent command description.
fn normalize_claude_agent_command_description(raw: &str) -> (String, String) {
    let trimmed = raw.trim();
    for (suffix, source) in [
        ("(bundled)", "Claude bundled command"),
        ("(project)", "Claude project command"),
        ("(user)", "Claude user command"),
    ] {
        if let Some(stripped) = trimmed.strip_suffix(suffix) {
            return (stripped.trim().to_owned(), source.to_owned());
        }
    }
    (trimmed.to_owned(), "Claude native command".to_owned())
}

/// Handles Claude model badges.
fn claude_model_badges(entry: &Value) -> Vec<String> {
    let mut badges = Vec::new();
    let display_name = entry
        .get("displayName")
        .and_then(Value::as_str)
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    if entry.get("value").and_then(Value::as_str) == Some("default")
        || display_name.contains("recommended")
    {
        badges.push("Recommended".to_owned());
    }
    if entry
        .get("supportsEffort")
        .and_then(Value::as_bool)
        .unwrap_or(false)
        || entry
            .get("supportedEffortLevels")
            .and_then(Value::as_array)
            .is_some_and(|levels| !levels.is_empty())
    {
        badges.push("Effort".to_owned());
    }
    if entry
        .get("supportsAdaptiveThinking")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        badges.push("Adaptive".to_owned());
    }
    if entry
        .get("supportsFastMode")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        badges.push("Fast".to_owned());
    }
    badges
}

/// Parses Claude effort level.
pub(crate) fn parse_claude_effort_level(value: &str) -> Option<ClaudeEffortLevel> {
    match value.trim() {
        "default" => Some(ClaudeEffortLevel::Default),
        "low" => Some(ClaudeEffortLevel::Low),
        "medium" => Some(ClaudeEffortLevel::Medium),
        "high" => Some(ClaudeEffortLevel::High),
        "xhigh" => Some(ClaudeEffortLevel::XHigh),
        "max" => Some(ClaudeEffortLevel::Max),
        _ => None,
    }
}
