// The agent taxonomy: `Agent` and the approval, sandbox, effort and mode
// enums of Codex, Claude, Cursor, OpenCode, Kimi and Gemini. Does not own
// the session settings request that carries them (sessions.rs) or agent
// readiness (state/readiness.rs). New file, split from wire.rs.

use crate::session_runtime::AcpAgent;
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

/// Defines the agent variants.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub(crate) enum Agent {
    Codex,
    Claude,
    Cursor,
    Gemini,
    OpenCode,
    Kimi,
}

impl Agent {
    /// Parses the CLI-arg iterator into an `Agent`. Accepts an
    /// `--agent <value>` pair or a standalone agent name; unknown
    /// arguments fail fast. Defaults to `Agent::Codex` if no arg
    /// is given.
    pub(crate) fn parse(args: impl Iterator<Item = String>) -> Result<Self> {
        let mut args = args;
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--agent" => {
                    let value = args.next().context("missing value after `--agent`")?;
                    return Self::from_str(&value);
                }
                "codex" => return Ok(Self::Codex),
                "claude" => return Ok(Self::Claude),
                "cursor" | "cursor-agent" => return Ok(Self::Cursor),
                "gemini" | "gemini-cli" => return Ok(Self::Gemini),
                "opencode" | "open-code" => return Ok(Self::OpenCode),
                "kimi" | "kimi-code" => return Ok(Self::Kimi),
                other => bail!("unknown argument `{other}`"),
            }
        }

        Ok(Self::Codex)
    }

    /// Builds the value from str.
    pub(crate) fn from_str(value: &str) -> Result<Self> {
        match value {
            "codex" => Ok(Self::Codex),
            "claude" => Ok(Self::Claude),
            "cursor" | "cursor-agent" => Ok(Self::Cursor),
            "gemini" | "gemini-cli" => Ok(Self::Gemini),
            "opencode" | "open-code" => Ok(Self::OpenCode),
            "kimi" | "kimi-code" => Ok(Self::Kimi),
            other => {
                bail!(
                    "unknown agent `{other}`; expected `codex`, `claude`, `cursor`, `gemini`, `opencode`, or `kimi`"
                )
            }
        }
    }

    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Codex => "Codex",
            Self::Claude => "Claude",
            Self::Cursor => "Cursor",
            Self::Gemini => "Gemini",
            Self::OpenCode => "OpenCode",
            Self::Kimi => "Kimi",
        }
    }

    pub(crate) fn avatar(self) -> &'static str {
        match self {
            Self::Codex => "CX",
            Self::Claude => "CL",
            Self::Cursor => "CR",
            Self::Gemini => "GM",
            Self::OpenCode => "OC",
            Self::Kimi => "KM",
        }
    }

    /// Returns the default model.
    pub(crate) fn default_model(self) -> &'static str {
        match self {
            Self::Codex => "gpt-5.4",
            Self::Claude => "default",
            Self::Cursor | Self::Gemini | Self::OpenCode | Self::Kimi => "auto",
        }
    }

    /// Returns whether Codex prompt settings.
    pub(crate) fn supports_codex_prompt_settings(self) -> bool {
        matches!(self, Self::Codex)
    }

    /// Returns whether Claude approval mode.
    pub(crate) fn supports_claude_approval_mode(self) -> bool {
        matches!(self, Self::Claude)
    }

    /// Returns whether cursor mode.
    pub(crate) fn supports_cursor_mode(self) -> bool {
        matches!(self, Self::Cursor)
    }

    /// Returns whether Gemini approval mode.
    pub(crate) fn supports_gemini_approval_mode(self) -> bool {
        matches!(self, Self::Gemini)
    }

    /// Returns whether dynamic OpenCode model/mode settings are supported.
    pub(crate) fn supports_opencode_settings(self) -> bool {
        matches!(self, Self::OpenCode)
    }

    /// Handles ACP runtime.
    pub(crate) fn acp_runtime(self) -> Option<AcpAgent> {
        match self {
            Self::Cursor => Some(AcpAgent::Cursor),
            Self::Gemini => Some(AcpAgent::Gemini),
            Self::OpenCode => Some(AcpAgent::OpenCode),
            Self::Kimi => Some(AcpAgent::Kimi),
            _ => None,
        }
    }

    /// Returns whether the adapter can authenticate the MCP tool that submits
    /// the authoritative result for a delegated reviewer. Kimi can: its ACP
    /// tool calls carry the server-qualified `mcp__<server>__<tool>` name and
    /// the host answers every permission request of a read-only Kimi child
    /// (docs/features/kimi-cli-integration.md, "Read-only delegation children").
    pub(crate) fn supports_structured_review_results(self) -> bool {
        matches!(self, Self::Codex | Self::Claude | Self::Kimi)
    }

    /// Returns whether the adapter may run an acceptance evaluator. Evaluators
    /// stay Claude or Codex; Kimi's read-only gate covers reviewers only.
    pub(crate) fn supports_acceptance_evaluations(self) -> bool {
        matches!(self, Self::Codex | Self::Claude)
    }
}

/// Tracks Codex thread state.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum CodexThreadState {
    Active,
    Archived,
}

/// Defines the Codex approval policy variants.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum CodexApprovalPolicy {
    Untrusted,
    OnFailure,
    OnRequest,
    /// Host policy, independent of native Codex approval prompting. Routine
    /// tool approvals are automatic; genuine input remains interactive.
    AutoApprove,
    Never,
}

impl CodexApprovalPolicy {
    /// Returns the cli value representation.
    pub(crate) fn as_cli_value(self) -> &'static str {
        match self {
            Self::Untrusted => "untrusted",
            Self::OnFailure => "on-failure",
            Self::OnRequest => "on-request",
            // AutoApprove is a TermAl policy. Full access keeps native asks
            // for host answers. The app-server request builder selects a native
            // granular policy when the current command has a restricted cap.
            Self::AutoApprove => "on-request",
            Self::Never => "never",
        }
    }
}

/// Enumerates Codex sandbox modes.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum CodexSandboxMode {
    ReadOnly,
    WorkspaceWrite,
    DangerFullAccess,
}

impl CodexSandboxMode {
    /// Returns the cli value representation.
    pub(crate) fn as_cli_value(self) -> &'static str {
        match self {
            Self::ReadOnly => "read-only",
            Self::WorkspaceWrite => "workspace-write",
            Self::DangerFullAccess => "danger-full-access",
        }
    }
}

/// Defines the Codex reasoning effort variants.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum CodexReasoningEffort {
    None,
    Minimal,
    Low,
    Medium,
    High,
    #[serde(rename = "xhigh")]
    XHigh,
    Max,
    Ultra,
}

impl CodexReasoningEffort {
    /// Returns the API value representation.
    pub(crate) fn as_api_value(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Minimal => "minimal",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::XHigh => "xhigh",
            Self::Max => "max",
            Self::Ultra => "ultra",
        }
    }
}

/// Enumerates Claude approval modes.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum ClaudeApprovalMode {
    Ask,
    AutoApprove,
    Plan,
    ReadOnlyAutoApprove,
}

/// Defines the Claude effort level variants.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum ClaudeEffortLevel {
    Default,
    Low,
    Medium,
    High,
    #[serde(rename = "xhigh")]
    XHigh,
    Max,
}

impl ClaudeEffortLevel {
    /// Returns the cli value representation.
    pub(crate) fn as_cli_value(self) -> Option<&'static str> {
        match self {
            Self::Default => None,
            Self::Low => Some("low"),
            Self::Medium => Some("medium"),
            Self::High => Some("high"),
            Self::XHigh => Some("xhigh"),
            Self::Max => Some("max"),
        }
    }
}

impl ClaudeApprovalMode {
    /// Returns the `--permission-mode` flag value to pass to the
    /// Claude CLI at spawn time, or `None` to let the CLI choose its
    /// default. Read-only delegates explicitly select default so inherited
    /// acceptEdits/bypass/auto modes cannot replace host permission admission.
    /// Auto-approve selects default too, the mode a runtime switch selects,
    /// so an inherited mode such as dontAsk cannot refuse a tool before the
    /// CLI asks TermAl, which grants it. Ask keeps the user's own mode.
    pub(crate) fn initial_cli_permission_mode(self) -> Option<&'static str> {
        match self {
            Self::Plan => Some("plan"),
            Self::ReadOnlyAutoApprove | Self::AutoApprove => Some("default"),
            Self::Ask => None,
        }
    }

    /// Returns the `permission_mode` value sent over the Claude
    /// session's NDJSON control channel when the user flips modes
    /// at runtime (vs. at launch). Differs from
    /// `initial_cli_permission_mode` because the runtime channel
    /// uses the string "default" in place of `None`.
    pub(crate) fn session_cli_permission_mode(self) -> &'static str {
        match self {
            Self::Plan => "plan",
            Self::Ask | Self::AutoApprove | Self::ReadOnlyAutoApprove => "default",
        }
    }
}

/// Enumerates cursor modes.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum CursorMode {
    Agent,
    Plan,
    Ask,
}

impl CursorMode {
    /// Returns the ACP value representation.
    pub(crate) fn as_acp_value(self) -> &'static str {
        match self {
            Self::Agent => "agent",
            Self::Plan => "plan",
            Self::Ask => "ask",
        }
    }
}

/// TermAl-owned OpenCode permission policy, independent of dynamic ACP modes.
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum OpenCodeApprovalMode {
    #[default]
    Ask,
    AutoApprove,
}

/// TermAl-owned Kimi permission policy: the same `ask` / `auto-approve` wire
/// values as OpenCode's, and the same meaning. Independent of `KimiMode`,
/// which is Kimi's own setting (docs/features/kimi-cli-integration.md).
pub(crate) type KimiApprovalMode = OpenCodeApprovalMode;

/// Kimi's own mode, set before every prompt and acknowledged by Kimi.
/// `default` asks before commands and edits; `plan` plans only; in `yolo`
/// and `auto` Kimi decides for itself and rarely or never asks TermAl.
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum KimiMode {
    #[default]
    Default,
    Plan,
    Yolo,
    Auto,
}

impl KimiMode {
    /// The value Kimi's `mode` config option uses.
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::Plan => "plan",
            Self::Yolo => "yolo",
            Self::Auto => "auto",
        }
    }
}

/// Enumerates Gemini approval modes.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum GeminiApprovalMode {
    Default,
    AutoEdit,
    Yolo,
    Plan,
}
