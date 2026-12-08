// The prompt a delegation child starts with and its prompt settings: the
// task, the write policy's instructions, the reviewer's result protocol,
// the per-agent notes and the Codex sandbox mode of the write policy.
// Does not own the acceptance evaluator's brief or the worker's handoff
// prompt (delegation_worker_handoff.rs). New file, split from
// delegations.rs.

use crate::delegation_worker::configure_worker_prompt_settings;
use crate::delegation_worker_handoff::worker_handoff_prompt;
use crate::delegations::DELEGATED_CHILD_SESSION_MARKER;
use crate::state::SessionRecord;
use crate::wire::{
    Agent, ClaudeApprovalMode, CodexApprovalPolicy, CodexSandboxMode, CursorMode, DelegationMode,
    DelegationRecord, DelegationWritePolicy, GeminiApprovalMode, KimiApprovalMode, KimiMode,
};

const DELEGATION_REVIEW_RESULT_PROTOCOL_INSTRUCTIONS: &str = r#"
TermAl reviewer result protocol (TERMAL_STRUCTURED_REVIEW_RESULT_V1):
- This protocol is injected by TermAl and takes precedence over conflicting result-delivery instructions in the task.
- After completing the review, call `termal_submit_review_result` exactly once before returning the human-readable final answer.
- The tool is TermAl control plane, not a workspace mutation. `writePolicy: readOnly` does not prohibit it.
- The tool call is the authoritative result. Human-readable Markdown is retained only as full output and is never parsed as the compact result.
- Submit every required array even when it is empty. Use `status: completed` after a completed review and `status: failed` only when the review could not be completed.
- Finding severity must be exactly `Critical`, `High`, `Medium`, `Low`, or `Note`. Omit `file` and `line` only when no meaningful source location exists.
- Command status must be exactly `success` or `error`.
- If you reviewed a real change set and found no issues, submit a completed result with an explanatory summary and an empty findings array.
- If there is no change set or no supplied input to review, submit status failed with the reason; do not report a clean completed review.
- Read-only startup recovery required by project instructions is allowed. Do not mutate the tracker or query it to reconcile review findings; the parent owns that work. Do not include tracker identifiers in review findings.
- If submission validation fails, correct the payload and retry. Do not replace the tool call with prose or a JSON code block.

Required tool payload:
{"schemaVersion":1,"status":"completed","summary":"Concise overall assessment.","findings":[{"severity":"Medium","file":"path/to/file","line":1,"message":"Complete finding with impact and fix direction."}],"commandsRun":[{"command":"git status --short","status":"success"}],"filesInspected":["path/to/file"],"notes":[],"suggestedTrackerUpdates":[]}
"#;

pub(crate) fn build_delegation_prompt(record: &DelegationRecord) -> String {
    build_delegation_prompt_on(record, cfg!(windows))
}

/// [`build_delegation_prompt`] for a host that runs on Windows when `windows`
/// is set. Only `build_delegation_prompt` passes the real platform, so tests
/// reach both the Windows and the other branch on any host.
pub(crate) fn build_delegation_prompt_on(record: &DelegationRecord, windows: bool) -> String {
    let write_policy = delegation_prompt_write_policy(&record.write_policy);
    // Keep the leading marker, `DelegationRecord::id`, and child-session line in
    // lockstep with startup repair in `state/inner_methods.rs`.
    let mut prompt = format!(
        "{} `{}`.\n\
\n\
Mode: {:?}\n\
Parent session: `{}`\n\
Child session: `{}`\n\
Working directory: `{}`\n\
{}\n\
Other sessions may be active in the same workspace. Do not revert unrelated changes.\n\
\n\
Tooling constraints:\n\
- Do not use browser, Chrome DevTools, or other external MCP tools unless the task explicitly asks for them.\n\
- If required local file or terminal access is unavailable, do not wait for interactive approval. Return a failed `## Result` packet explaining the missing tool.\n\
- If an approval, input, or MCP prompt blocks progress, report it in the `## Result` packet instead of leaving the delegation pending.\n\
\n\
Task:\n{}\n\
\n\
Final answer requirements:\n\
- Start with `## Result`.\n\
- Include `Status: completed` or `Status: failed`.\n\
- Include a concise `Summary:` section.\n\
- Include `Findings:`, `Commands Run:`, and `Files Inspected:` sections, using `- None` when empty.",
        DELEGATED_CHILD_SESSION_MARKER,
        record.id,
        record.mode,
        record.parent_session_id,
        record.child_session_id,
        record.cwd,
        write_policy,
        record.prompt,
    );
    if record.mode == DelegationMode::Worker {
        prompt.push_str("\n\n");
        prompt.push_str(&worker_handoff_prompt(record));
    }
    if windows
        && record.agent == Agent::Codex
        && !matches!(record.write_policy, DelegationWritePolicy::ReadOnly)
    {
        prompt.push_str("\n\n");
        prompt.push_str(WINDOWS_CODEX_WRITABLE_SHELL);
    }
    if record.mode == DelegationMode::Reviewer {
        prompt.push_str("\n\n");
        prompt.push_str(DELEGATION_REVIEW_RESULT_PROTOCOL_INSTRUCTIONS.trim());
    }
    if record.agent == Agent::Kimi && matches!(record.write_policy, DelegationWritePolicy::ReadOnly)
    {
        prompt.push_str(KIMI_READ_ONLY_CHILD_INSTRUCTIONS);
        prompt.push_str(if record.mode == DelegationMode::Reviewer {
            KIMI_READ_ONLY_REVIEWER_REFUSALS
        } else {
            KIMI_READ_ONLY_EXPLORER_REFUSALS
        });
    }
    if windows
        && record.agent == Agent::Codex
        && matches!(record.write_policy, DelegationWritePolicy::ReadOnly)
    {
        prompt.push_str("\n\n");
        prompt.push_str(WINDOWS_CODEX_READ_ONLY_SOURCE_READS);
    }
    prompt
}

/// Every writable Codex child uses the same Windows shell profile, regardless
/// of its delegation mode. Its brief covers both parser and file-encoding
/// differences without changing the child's write policy.
const WINDOWS_CODEX_WRITABLE_SHELL: &str = "Windows Codex writable-child shell: new delegated workspace-write threads use Windows PowerShell 5.1. It rejects && and || as statement separators. Use separate commands, or express the intended success/failure condition explicitly in PowerShell; do not silently translate a command and change its meaning. If a parser error occurs, report it and correct the syntax. Read source through native Git or rg output. Do not write or rewrite source through PowerShell text cmdlets (including Get-Content/Set-Content pipelines and Out-File) or > / >> redirection: their encoding defaults can corrupt non-ASCII bytes or change BOMs while exiting 0. Use apply_patch or native editing tools that preserve the file's encoding, and inspect git diff for unintended encoding changes. Existing threads keep their original shell environment. Shell selection does not change the child's workspace-write sandbox or approval policy.";

/// Appended to a read-only Codex child's prompt on Windows. Its restricted
/// default shell renders text through PowerShell, which can corrupt non-ASCII
/// source while still exiting 0, so the child is told to read source through
/// native Git or rg output instead. This is guidance, not enforcement: the
/// child is told to report inspection unavailable when it cannot obtain the
/// exact text or complete coverage.
pub(crate) const WINDOWS_CODEX_READ_ONLY_SOURCE_READS: &str = "Windows read-only Codex inspection: use the default shell; do not request bash or change sandbox, policy, or encoding settings. Read source through direct native Git or rg output, one inspection command per call, without piping that output through PowerShell cmdlets. For an index blob use git --no-pager -C <worktree> show :path; for a frozen blob use git --no-pager -C <worktree> show <tree-or-commit>:path. These show the selected Git object, not unstaged working-tree changes. For a current file use git --no-pager -C <worktree> diff --no-index --no-ext-diff --no-textconv --color=never -- NUL <absolute-file>, or rg --encoding utf-8 --line-number --context 12 -e <pattern> -- <absolute-file>. Quote paths and patterns for the default shell. A no-index diff normally exits 1 when it displays the file; rg exits 1 for no match. Inspect stderr and coverage instead of equating these statuses with a read failure. Do not use Get-Content (including -Encoding UTF8), Select-Object, Out-String or other PowerShell pipeline rendering to inspect source whose exact text matters. ConstrainedLanguage may refuse .NET constructors, static methods and Console.OutputEncoding assignments; nonterminating errors can still leave exit code 0, and a swallowed encoding error may be invisible. Re-read affected text with a native form. If exact text or complete coverage cannot be obtained, report inspection unavailable rather than a clean review.";

/// Appended to a read-only Kimi child's prompt: what the host's permission
/// gate allows (kimi_read_only.rs), so the child does not spend its turn on
/// refusals. The refusal line depends on the mode: only a reviewer has the
/// TermAl result tools.
const KIMI_READ_ONLY_CHILD_INSTRUCTIONS: &str = "\n\nTermAl read-only gate for Kimi (TermAl answers your permission requests itself):\n- Read, Grep and Glob work as usual.\n- Bash runs only simple read-only commands (for example `git status`, `git diff`, `git log`, `ls`, `sed -n`), in the working directory, in the foreground. Do not pass `cwd`, `run_in_background` or `disable_timeout`; no redirection, `;`, backticks or `$(`.\n- When the host admits tracker reads, use the Engram MCP tools for reads only: next with peek:true, ls, search, show and memories without context_generation. Only known read arguments are allowed; writes and advancing reads are refused.\n- Do not use Agent or AgentSwarm: a subagent's requests are always refused.\n- A refused tool is not a failure of your task; continue with what is allowed.";
const KIMI_READ_ONLY_REVIEWER_REFUSALS: &str = "\n- Write, Edit, CronCreate and every other tool that asks permission are refused, except admitted tracker reads and the TermAl result tools named above.";
const KIMI_READ_ONLY_EXPLORER_REFUSALS: &str = "\n- Write, Edit, CronCreate and every other tool that asks permission are refused, except admitted tracker reads.";

pub(crate) fn configure_delegation_child_prompt_settings(
    child_record: &mut SessionRecord,
    mode: DelegationMode,
    write_policy: &DelegationWritePolicy,
) {
    if mode == DelegationMode::Worker {
        configure_worker_prompt_settings(child_record);
        return;
    }
    if child_record.session.agent.supports_codex_prompt_settings() {
        child_record.codex_approval_policy = CodexApprovalPolicy::Never;
        child_record.codex_sandbox_mode = delegation_codex_sandbox_mode(write_policy);
        child_record.session.approval_policy = Some(CodexApprovalPolicy::Never);
        child_record.session.sandbox_mode = Some(child_record.codex_sandbox_mode);
    } else if child_record.session.agent.supports_claude_approval_mode()
        && matches!(mode, DelegationMode::Reviewer | DelegationMode::Evaluator)
        && matches!(write_policy, DelegationWritePolicy::ReadOnly)
    {
        child_record.session.claude_approval_mode = Some(ClaudeApprovalMode::ReadOnlyAutoApprove);
    } else if child_record.session.agent.supports_cursor_mode() {
        child_record.session.cursor_mode = Some(CursorMode::Plan);
    } else if child_record.session.agent.supports_gemini_approval_mode() {
        child_record.session.gemini_approval_mode = Some(GeminiApprovalMode::Plan);
    } else if child_record.session.agent == Agent::Kimi {
        // A Kimi child never inherits the app default or its parent's
        // auto-approve or yolo/auto mode. A read-only child is answered by the
        // host gate in `default` mode whatever these say; any other child asks.
        child_record.session.kimi_approval_mode = Some(KimiApprovalMode::Ask);
        child_record.session.kimi_mode = Some(KimiMode::Default);
    }
}

fn delegation_prompt_write_policy(write_policy: &DelegationWritePolicy) -> String {
    match write_policy {
        DelegationWritePolicy::ReadOnly => {
            "Write policy: read-only. Do not edit, stage, commit, push, or otherwise mutate files."
                .to_owned()
        }
        DelegationWritePolicy::IsolatedWorktree {
            owned_paths,
            worktree_path,
            ..
        } => {
            let worktree_path = worktree_path.as_deref().unwrap_or("(pending)");
            let owned_paths = if owned_paths.is_empty() {
                "No owned paths were declared.".to_owned()
            } else {
                format!("Owned paths: {}.", owned_paths.join(", "))
            };
            format!(
                "Write policy: isolated worktree. You may write only inside the isolated worktree `{worktree_path}`. Do not edit, stage, commit, push, or otherwise mutate the parent workspace. {owned_paths}"
            )
        }
        DelegationWritePolicy::SharedWorktree { owned_paths } => {
            let owned_paths = if owned_paths.is_empty() {
                "No owned paths were declared.".to_owned()
            } else {
                format!("Owned paths: {}.", owned_paths.join(", "))
            };
            format!(
                "Write policy: shared worktree. Do not write outside declared ownership. {owned_paths}"
            )
        }
    }
}

/// A read-only Codex child runs in Codex's read-only sandbox on every
/// platform. On Windows that sandbox cannot start the Store-packaged
/// PowerShell 7, so a read-only session runs on an app-server of its own
/// whose shell is Windows PowerShell 5.1 (`shared_codex_profile.rs`).
fn delegation_codex_sandbox_mode(write_policy: &DelegationWritePolicy) -> CodexSandboxMode {
    match write_policy {
        DelegationWritePolicy::ReadOnly => CodexSandboxMode::ReadOnly,
        DelegationWritePolicy::IsolatedWorktree { .. } => CodexSandboxMode::WorkspaceWrite,
        DelegationWritePolicy::SharedWorktree { .. } => CodexSandboxMode::WorkspaceWrite,
    }
}
