// Claude Code CLI turn processing.
//
// Covers the Claude Code stdio protocol parser used by the long-lived
// process that `spawn_claude_runtime_with_environment` starts (`spawn.rs`),
// the per-turn state machine
// (`ClaudeTurnState`, `ClaudeToolUse`, `ClaudeToolPermissionRequest`), event
// dispatch from the NDJSON protocol, tool-use bookkeeping, tool-result routing
// (bash vs file + task), approval handling, streamed assistant text
// reconciliation (delta + completed), thinking-line splitting, and the
// description/summary helpers used to render tool requests in the transcript.
//
// Also holds the read-only gate's decision, which requests it allows
// (`read_only_claude_permission_decision`,
// `claude_bash_command_is_read_only` and the Git checks).
// `read_only_git.rs` holds the bounded Git queries among them,
// `sed_script.rs` the reading of a `sed` script and
// `read_only_refusal.rs` the text of a denial.
//
// Extracted from turns.rs, which keeps the helpers shared across agents
// (error summarization, preview text, command language inference,
// prompt-image parsing, etc.). The TurnRecorder abstraction is in
// turn/recorders.rs.

use crate::claude::read_only_git::{
    claude_git_cat_file_is_inspection, claude_git_for_each_ref_is_query,
    claude_git_merge_base_is_query, claude_git_peel_revision_position,
    claude_git_rev_list_formats_are_data,
};
use crate::claude::read_only_refusal::read_only_claude_denial;
use crate::claude::sed_script::claude_sed_script_is_read_only;
use crate::codex::{CompletedTextUpdate, next_completed_codex_text_update};
use crate::delegation_mcp::delegation_control_plane_capability_for_claude_tool_name;
use crate::delegations::truncate_chars;
use crate::engram::mcp_config::{
    engram_mcp_tool_call_only_reads, engram_mcp_tool_word,
    read_only_child_tracker_reads_allowed_locked,
};
use crate::engram::turn_checks::EngramHost;
use crate::runtime::{
    ClaudeControlRequestAction, ClaudePendingApproval, ClaudePendingUserInput,
    ClaudePermissionDecision,
};
use crate::state::{AppState, normalize_local_user_facing_path};
use crate::turn::recorders::TurnRecorder;
use crate::turns::{
    fallback_file_diff, flatten_structured_patch, make_preview, short_file_name, summarize_error,
};
use crate::wire::{
    ChangeType, ClaudeApprovalMode, CommandStatus, ParallelAgentProgress, ParallelAgentSource,
    ParallelAgentStatus, UserInputQuestion, UserInputQuestionOption,
};
use anyhow::{Result, anyhow, bail};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::path::Path as FsPath;

/// Tracks Claude turn state.
#[derive(Default)]
pub(crate) struct ClaudeTurnState {
    pub(crate) approval_keys_this_turn: HashSet<String>,
    /// Bounds automatic AskUserQuestion self-resolution in a headless turn.
    /// Fresh request ids bypass ordinary dedupe, so without this counter a
    /// re-asking model could loop forever while appending audit cards.
    pub(crate) unattended_questions_self_resolved_this_turn: usize,
    pub(crate) parallel_agent_group_key: Option<String>,
    pub(crate) parallel_agent_order: Vec<String>,
    pub(crate) parallel_agents: HashMap<String, ParallelAgentProgress>,
    pub(crate) pending_tools: HashMap<String, ClaudeToolUse>,
    /// Whether this attempt emitted transcript content, reached a tool /
    /// approval boundary, or produced a protocol event not explicitly proven
    /// effect-free. Transient API retries are allowed only while this is false,
    /// so replay cannot duplicate a partially executed turn or hidden hook.
    pub(crate) replay_became_unsafe: bool,
    pub(crate) streamed_assistant_text: String,
    pub(crate) saw_text_delta: bool,
}

/// Represents Claude tool use.
pub(crate) struct ClaudeToolUse {
    pub(crate) command: Option<String>,
    pub(crate) description: Option<String>,
    pub(crate) file_path: Option<String>,
    pub(crate) name: String,
    pub(crate) subagent_type: Option<String>,
    /// A Bash call's `run_in_background`: its result marks the launch, not
    /// the command's end.
    pub(crate) run_in_background: bool,
}

/// Represents the Claude tool permission request payload.
pub(crate) struct ClaudeToolPermissionRequest {
    pub(crate) detail: String,
    pub(crate) permission_mode_for_session: Option<String>,
    pub(crate) request_id: String,
    pub(crate) title: String,
    pub(crate) tool_name: String,
    pub(crate) tool_input: Value,
}

/// Denial for `AskUserQuestion` on sessions that are genuinely
/// noninteractive (see [`claude_question_is_unattended`]): nobody is
/// watching, so a parked question card would stall the run forever. The
/// wording steers Claude to resolve the question itself.
///
/// The self-resolution policy is specific to questions — a question only
/// needs a choice among options the model itself proposed — and does not
/// extend to side-effect approvals, which keep their own mode-dependent
/// handling.
const CLAUDE_UNATTENDED_QUESTION_DENIAL: &str = "TermAl denied AskUserQuestion because this \
     session runs unattended (a read-only reviewer or a non-interactive delegation child) and \
     nobody is watching to answer. Choose the best option using your own judgment and continue.";

/// Told to Claude when the user skips an AskUserQuestion card. The matching
/// tool-result error is an expected denial outcome, not a second transcript
/// error after the resolved question card.
pub(crate) const CLAUDE_USER_DECLINED_QUESTION_MESSAGE: &str =
    "The user declined to answer these questions. Decide using your best judgment and continue.";

/// Title of the resolved transcript card recorded when TermAl self-resolves
/// an `AskUserQuestion` on an unattended session.
const CLAUDE_SELF_RESOLVED_QUESTION_TITLE: &str = "Claude asked a question";

/// Detail of that card: the audit trail must say plainly that no person
/// answered and why.
const CLAUDE_SELF_RESOLVED_QUESTION_DETAIL: &str = "TermAl asked Claude to decide without human \
     input: this session runs unattended (a read-only reviewer or a non-interactive delegation \
     child), so no question card was shown.";

/// A headless turn may ask a small number of self-resolved questions, but the
/// fourth attempt fails the turn instead of looping forever.
pub(crate) const MAX_CLAUDE_UNATTENDED_QUESTIONS_PER_TURN: usize = 3;

/// Reserves one unattended self-resolution slot for this turn. This is
/// called after transport-specific request-id dedupe, so replaying the same
/// control request does not consume another slot.
fn reserve_claude_unattended_question_self_resolution(state: &mut ClaudeTurnState) -> Result<()> {
    if state.unattended_questions_self_resolved_this_turn
        >= MAX_CLAUDE_UNATTENDED_QUESTIONS_PER_TURN
    {
        bail!(
            "Claude asked AskUserQuestion more than {MAX_CLAUDE_UNATTENDED_QUESTIONS_PER_TURN} times in one unattended turn; TermAl stopped the turn to prevent an unattended question loop. Restart with a prompt that supplies the missing decision, or run the work in an attended Ask-mode session"
        );
    }
    state.unattended_questions_self_resolved_this_turn += 1;
    Ok(())
}

/// Attendedness policy for `AskUserQuestion` permission requests.
///
/// Unattended means: the internal `ReadOnlyAutoApprove` mode (currently
/// assigned only to read-only reviewer and evaluator delegations), or a delegation child
/// running under AutoApprove or Plan — those modes otherwise make progress
/// without an operator answering ordinary approval prompts, so a question
/// card would unexpectedly park the child under the fan-in. Everything else
/// is attended: a root AutoApprove or Plan session (a person is watching it),
/// an Ask-mode implementer child (it surfaces its approvals and questions to
/// a human on purpose), and ordinary or orchestrator sessions absent an
/// explicit headless signal. Being a delegation child alone is never the
/// signal, and writable children are never forced into Ask — that would
/// override the user's policy for ordinary tools.
fn claude_question_is_unattended(
    approval_mode: ClaudeApprovalMode,
    delegation_child: bool,
) -> bool {
    match approval_mode {
        ClaudeApprovalMode::ReadOnlyAutoApprove => true,
        ClaudeApprovalMode::AutoApprove | ClaudeApprovalMode::Plan => delegation_child,
        ClaudeApprovalMode::Ask => false,
    }
}

impl AppState {
    /// Resolve the exact tool capability before consulting current authority.
    /// Result-submission authority must never grant another control-plane tool.
    pub(crate) fn claude_control_plane_request_allowed(
        &self,
        session_id: &str,
        message: &Value,
    ) -> bool {
        parse_claude_tool_permission_request(message)
            .and_then(|request| {
                delegation_control_plane_capability_for_claude_tool_name(&request.tool_name)
            })
            .is_some_and(|capability| {
                self.delegation_control_plane_capability_allowed(session_id, capability)
            })
    }

    /// What the host itself admits for this exact permission request, from
    /// the session's current delegation authority.
    pub(crate) fn claude_host_admission(
        &self,
        session_id: &str,
        message: &Value,
    ) -> ClaudeHostAdmission {
        ClaudeHostAdmission {
            control_plane: self.claude_control_plane_request_allowed(session_id, message),
            tracker_reads: {
                let inner = self.inner.lock().expect("state mutex poisoned");
                read_only_child_tracker_reads_allowed_locked(&inner, session_id)
            },
            // The runtime's reader, which knows how it was spawned, sets this.
            bash_tool_shell: ClaudeBashToolShell::Unproven,
        }
    }
}

/// What the host admits for one permission request on its own authority,
/// whatever the session's approval mode would otherwise answer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct ClaudeHostAdmission {
    /// The request names a TermAl control-plane tool and the session holds
    /// that exact capability (`claude_control_plane_request_allowed`).
    pub(crate) control_plane: bool,
    /// The session is a read-only child that may read the tracker
    /// (`read_only_child_tracker_reads_allowed_locked`). Which calls are reads
    /// is decided per request by `engram_mcp_tool_call_only_reads`.
    pub(crate) tracker_reads: bool,
    /// What runs this runtime's Bash tool, decided once at spawn
    /// (`claude_bash_tool_shell`). Unproven unless the runtime's reader says
    /// otherwise.
    pub(crate) bash_tool_shell: ClaudeBashToolShell,
}

/// What TermAl knows about the shell Claude Code runs its Bash tool in,
/// decided once at spawn from the environment handed to the process.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum ClaudeBashToolShell {
    /// Not proven to be bash: a shell-changing setting is in the spawned
    /// environment, or the runtime was not started by TermAl's launch path.
    /// The read-only checker stays strict.
    #[default]
    Unproven,
    /// Claude Code chooses its own bash (Git Bash on Windows): the spawned
    /// environment holds no `CLAUDE_CODE_GIT_BASH_PATH`.
    ClaudeCodeDefault,
}

impl From<bool> for ClaudeHostAdmission {
    /// Control-plane access alone, with no tracker reads.
    fn from(control_plane: bool) -> Self {
        Self {
            control_plane,
            tracker_reads: false,
            bash_tool_shell: ClaudeBashToolShell::Unproven,
        }
    }
}

/// Classifies Claude control request. `delegation_child` is the session's
/// delegation-child identity read together with `approval_mode` under one
/// state lock (see `claude_control_request_context`). `host_admission` is for
/// this exact message, resolved by `claude_host_admission`.
pub(crate) fn classify_claude_control_request(
    message: &Value,
    state: &mut ClaudeTurnState,
    approval_mode: ClaudeApprovalMode,
    delegation_child: bool,
    cwd: &str,
    host_admission: impl Into<ClaudeHostAdmission>,
) -> Result<Option<ClaudeControlRequestAction>> {
    let host_admission = host_admission.into();
    if message.get("type").and_then(Value::as_str) == Some("control_request")
        && message.pointer("/request/subtype").and_then(Value::as_str)
            == Some("request_user_dialog")
    {
        bail!(
            "unsupported Claude control request subtype `request_user_dialog`; AskUserQuestion must arrive through `can_use_tool`"
        );
    }

    let Some(mut request) = parse_claude_tool_permission_request(message) else {
        return Ok(None);
    };

    // AskUserQuestion in stream-json sessions arrives inside this
    // `can_use_tool` payload, and the user's answers must travel
    // back in the permission decision's `updatedInput.answers` (verified
    // against real CLI 2.1.250/2.1.251 captures). Route the questions to the
    // user-input card in every attended approval mode — including Plan,
    // because answering the user's own question is an interaction, not a
    // tool mutation. Unattended sessions (`claude_question_is_unattended`:
    // read-only reviewers and auto-approve delegation children) get an
    // immediate fail-closed denial instead: a parked question card would
    // stall them forever, and the denial message tells Claude to decide
    // without asking. A payload without a well-formed question list falls
    // through to the ordinary permission flow instead of failing the turn,
    // with the rejection reason surfaced on the approval card.
    //
    // The exact-name match below is the only identity the CLI exposes for
    // this tool, and it cannot collide with MCP tools: the CLI always
    // namespaces those as `mcp__<server>__<tool>` in `can_use_tool` (the
    // convention `src/delegation_mcp/capability.rs` matches its own tool
    // by), so an MCP tool that names itself `AskUserQuestion` arrives with
    // the prefix and takes the ordinary permission flow.
    if request.tool_name == "AskUserQuestion" {
        if claude_question_is_unattended(approval_mode, delegation_child) {
            let key = format!("ask-user-question\n{}", request.request_id);
            if !state.approval_keys_this_turn.insert(key) {
                return Ok(None);
            }
            reserve_claude_unattended_question_self_resolution(state)?;
            let decision = ClaudePermissionDecision::Deny {
                request_id: request.request_id,
                message: CLAUDE_UNATTENDED_QUESTION_DENIAL.to_owned(),
            };
            // The parsed questions ride along for the audit card; a payload
            // that does not parse still gets the identical deny, just with
            // no card to record.
            return Ok(Some(
                match parse_claude_ask_user_question_payload(&request.tool_input) {
                    Ok(questions) => ClaudeControlRequestAction::RecordSelfResolvedQuestion {
                        title: CLAUDE_SELF_RESOLVED_QUESTION_TITLE.to_owned(),
                        detail: CLAUDE_SELF_RESOLVED_QUESTION_DETAIL.to_owned(),
                        questions,
                        response: decision,
                    },
                    Err(err) => {
                        eprintln!(
                            "claude> unattended AskUserQuestion permission payload did not parse; recording the diagnostic and denying: {err:#}"
                        );
                        ClaudeControlRequestAction::RecordSelfResolvedQuestionError {
                            detail: format!(
                                "Claude AskUserQuestion payload was malformed and TermAl denied it in this unattended session: {err:#}"
                            ),
                            response: decision,
                        }
                    }
                },
            ));
        }
        let parsed = parse_claude_ask_user_question_payload(&request.tool_input);
        match parsed {
            Ok(questions) => {
                let key = format!("ask-user-question\n{}", request.request_id);
                if !state.approval_keys_this_turn.insert(key) {
                    return Ok(None);
                }
                return Ok(Some(ClaudeControlRequestAction::QueueUserInput {
                    title: "Claude needs your input".to_owned(),
                    detail: claude_user_input_detail(questions.len()),
                    questions: questions.clone(),
                    request: ClaudePendingUserInput {
                        input: request.tool_input,
                        questions,
                        request_id: request.request_id,
                    },
                }));
            }
            Err(err) => {
                // Mode-neutral wording: depending on the session's approval
                // mode the ordinary flow shows an approval card, auto-allows
                // (which Claude reports as unanswered questions), or denies.
                eprintln!(
                    "claude> AskUserQuestion permission payload did not parse; falling back to the ordinary permission flow: {err:#}"
                );
                request.detail = format!(
                    "{}\nAskUserQuestion payload rejected ({err:#}); TermAl routed it through the session's normal permission handling instead of a question card.",
                    request.detail
                );
            }
        }
    }

    let command = describe_claude_tool_request(&request);
    let key = format!("{}\n{}\n{}", request.request_id, request.title, command);
    if !state.approval_keys_this_turn.insert(key) {
        return Ok(None);
    }

    if host_admission.control_plane
        && delegation_control_plane_capability_for_claude_tool_name(&request.tool_name).is_some()
    {
        return Ok(Some(ClaudeControlRequestAction::Respond(
            ClaudePermissionDecision::Allow {
                request_id: request.request_id,
                updated_input: request.tool_input,
            },
        )));
    }

    Ok(Some(match approval_mode {
        ClaudeApprovalMode::Ask => ClaudeControlRequestAction::QueueApproval {
            title: request.title,
            command,
            detail: request.detail,
            approval: ClaudePendingApproval {
                permission_mode_for_session: request.permission_mode_for_session,
                request_id: request.request_id,
                tool_input: request.tool_input,
            },
        },
        ClaudeApprovalMode::AutoApprove => {
            ClaudeControlRequestAction::Respond(ClaudePermissionDecision::Allow {
                request_id: request.request_id,
                updated_input: request.tool_input,
            })
        }
        ClaudeApprovalMode::ReadOnlyAutoApprove => {
            ClaudeControlRequestAction::Respond(read_only_claude_permission_decision(
                request,
                cwd,
                host_admission.tracker_reads,
                host_admission.bash_tool_shell,
            ))
        }
        ClaudeApprovalMode::Plan => {
            ClaudeControlRequestAction::Respond(ClaudePermissionDecision::Deny {
                request_id: request.request_id,
                message: "TermAl denied this tool request because Claude is in plan mode."
                    .to_owned(),
            })
        }
    }))
}

fn claude_user_input_detail(question_count: usize) -> String {
    if question_count == 1 {
        "Answer Claude's question to continue.".to_owned()
    } else {
        format!("Answer Claude's {question_count} questions to continue.")
    }
}

/// Parses the `questions` array out of an AskUserQuestion `can_use_tool`
/// tool input; a missing or non-array field is a diagnosed failure like any
/// other malformed list.
fn parse_claude_ask_user_question_payload(tool_input: &Value) -> Result<Vec<UserInputQuestion>> {
    tool_input
        .get("questions")
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow!("AskUserQuestion payload has no `questions` array"))
        .and_then(|raw_questions| parse_claude_ask_user_question_list(raw_questions))
}

/// Parses an AskUserQuestion question list (1 to 4 unique questions with
/// optional labeled options) from the `can_use_tool` permission payload into
/// TermAl's transport shape.
fn parse_claude_ask_user_question_list(raw_questions: &[Value]) -> Result<Vec<UserInputQuestion>> {
    if !(1..=4).contains(&raw_questions.len()) {
        return Err(anyhow!(
            "Claude AskUserQuestion payload contained {} questions; expected 1 to 4",
            raw_questions.len()
        ));
    }

    let mut question_texts = HashSet::new();
    let mut questions = Vec::with_capacity(raw_questions.len());
    for (index, raw_question) in raw_questions.iter().enumerate() {
        let raw_question = raw_question
            .as_object()
            .ok_or_else(|| anyhow!("Claude question {} is not an object", index + 1))?;
        let raw_question_text = raw_question
            .get("question")
            .and_then(Value::as_str)
            .filter(|question| !question.trim().is_empty())
            .ok_or_else(|| anyhow!("Claude question {} has no text", index + 1))?;
        // Claude indexes `updatedInput.answers` by the exact question string,
        // so preserve it byte-for-byte.
        let question = raw_question_text;
        if !question_texts.insert(question.to_owned()) {
            return Err(anyhow!(
                "Claude AskUserQuestion payload contains duplicate question text"
            ));
        }
        let header = raw_question
            .get("header")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|header| !header.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| format!("Question {}", index + 1));
        let options = match raw_question.get("options") {
            None => None,
            Some(Value::Array(raw_options)) => {
                if raw_options.len() > 4 {
                    return Err(anyhow!(
                        "Claude question {} contained {} options; expected at most 4",
                        index + 1,
                        raw_options.len()
                    ));
                }
                let mut option_labels = HashSet::new();
                Some(
                    raw_options
                        .iter()
                        .enumerate()
                        .map(|(option_index, raw_option)| {
                            let raw_option = raw_option.as_object().ok_or_else(|| {
                                anyhow!(
                                    "Claude question {} option {} is not an object",
                                    index + 1,
                                    option_index + 1
                                )
                            })?;
                            let raw_label = raw_option
                                .get("label")
                                .and_then(Value::as_str)
                                .filter(|label| !label.trim().is_empty())
                                .ok_or_else(|| {
                                    anyhow!(
                                        "Claude question {} option {} has no label",
                                        index + 1,
                                        option_index + 1
                                    )
                                })?;
                            // Claude matches returned answers against the exact
                            // option labels, so preserve them byte-for-byte.
                            let label = raw_label;
                            if !option_labels.insert(label.to_owned()) {
                                return Err(anyhow!(
                                    "Claude question {} contains duplicate option label `{label}`",
                                    index + 1
                                ));
                            }
                            Ok(UserInputQuestionOption {
                                id: None,
                                description: raw_option
                                    .get("description")
                                    .and_then(Value::as_str)
                                    .map(str::trim)
                                    .unwrap_or_default()
                                    .to_owned(),
                                label: label.to_owned(),
                            })
                        })
                        .collect::<Result<Vec<_>>>()?,
                )
            }
            Some(_) => {
                return Err(anyhow!(
                    "Claude question {} `options` is not an array",
                    index + 1
                ));
            }
        };

        let multi_select = match raw_question.get("multiSelect") {
            None => false,
            Some(Value::Bool(value)) => *value,
            Some(_) => {
                return Err(anyhow!(
                    "Claude question {} `multiSelect` is not a boolean",
                    index + 1
                ));
            }
        };

        questions.push(UserInputQuestion {
            header,
            id: format!("claude-question-{}", index + 1),
            is_other: true,
            is_secret: false,
            multi_select,
            options,
            question: question.to_owned(),
        });
    }

    Ok(questions)
}

/// Said when a read-only child that may read the tracker asks for a tracker
/// call that is not one of the reads, so that it can adapt in one step.
pub(crate) const CLAUDE_READ_ONLY_TRACKER_DENIAL: &str = "TermAl denied this tracker request because this \
     Claude delegation is read-only. It may only read the tracker: `next` with `peek: true`, \
     `ls`, `search`, `show`, and `memories` without a context generation, each with no argument \
     other than the ones that read takes. Every other tracker call writes and belongs to the \
     parent session.";

/// Why the read-only Claude permission gate denied a tool request.
/// Produced directly by the same pass that decides whether the request is
/// allowed, and formatted into user-facing refusal text by `read_only_refusal`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ClaudeReadOnlyToolDenial {
    Tracker,
    BashMissingCommand,
    Bash(ClaudeBashDenialReason),
    PowerShell,
    FileEdit,
    DisallowedTool(String),
}

/// Structured reason the read-only Bash checker denied a command, returned by
/// the same pass that decides so refusal wording cannot drift from the gate.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ClaudeBashDenialReason {
    FdRedirection,
    BackgroundSeparator,
    ForLoop,
    SemicolonOrLineBreak,
    Redirection,
    CommandSubstitution,
    UnsupportedShellSyntax,
    QuotedSeparatorOutsidePatternReader,
    CdAwayFromWorkspaceOnGitLine,
    InvalidCdOnGitLine,
    EmptyCommand,
    EmptySegment,
    InvalidCd,
    Git(ClaudeGitDenialReason),
    DisallowedCommandArguments(String),
    DisallowedCommand(String),
}

/// Structured reason the read-only Git checker denied a `git` command.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ClaudeGitDenialReason {
    Help,
    LeadingOption(String),
    MissingSubcommand,
    RemoteNotListing,
    BranchNotListing,
    DisallowedSubcommandOption(String),
    DisallowedSubcommand(String),
}

/// The answer to one permission request of a read-only Claude child.
/// `tracker_reads` is the host's admission for the session (see
/// [`ClaudeHostAdmission`]); a tracker tool is judged by the tracker's list of
/// reads and never by the workspace rules below it.
fn read_only_claude_permission_decision(
    request: ClaudeToolPermissionRequest,
    cwd: &str,
    tracker_reads: bool,
    bash_tool_shell: ClaudeBashToolShell,
) -> ClaudePermissionDecision {
    let tracker_word = engram_mcp_tool_word(&request.tool_name);
    let check = match tracker_word {
        Some(word) => {
            if tracker_reads && engram_mcp_tool_call_only_reads(word, &request.tool_input) {
                Ok(())
            } else {
                Err(ClaudeReadOnlyToolDenial::Tracker)
            }
        }
        None => claude_tool_permission_request_check_read_only(&request, cwd, bash_tool_shell),
    };
    match check {
        Ok(()) => ClaudePermissionDecision::Allow {
            request_id: request.request_id,
            updated_input: request.tool_input,
        },
        Err(denial) => {
            let message = if tracker_word.is_some() && tracker_reads {
                CLAUDE_READ_ONLY_TRACKER_DENIAL.to_owned()
            } else {
                read_only_claude_denial(&denial, cwd)
            };
            ClaudePermissionDecision::Deny {
                request_id: request.request_id,
                message,
            }
        }
    }
}

pub(crate) use claude_read_only_tool_permission::{
    ClaudeBashExecutor, claude_tool_permission_request_check_read_only,
};

/// The read-only Claude permission adapter, in a module of its own so that
/// only its Bash arm can make the `ClaudeBashExecutor` proof that selects the
/// bash checker mode.
mod claude_read_only_tool_permission {
    use super::*;

    /// Proof that a command is checked for Claude Code's Bash tool, which
    /// runs bash (Git Bash on Windows). Its private field means only this
    /// module can make one: a construction anywhere else does not compile, so
    /// no other caller can select `ClaudeBashQuotedSeparators::KeptForBash`.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(crate) struct ClaudeBashExecutor(());

    // Read-only Claude reviewer children need unattended review commands, but the
    // parser is intentionally conservative: unsupported shell syntax denies by
    // default, and only simple stderr-to-dev-null redirection is tolerated.
    pub(crate) fn claude_tool_permission_request_check_read_only(
        request: &ClaudeToolPermissionRequest,
        cwd: &str,
        bash_tool_shell: ClaudeBashToolShell,
    ) -> std::result::Result<(), ClaudeReadOnlyToolDenial> {
        match request.tool_name.as_str() {
            // ToolSearch only discovers definitions; executing the discovered tool
            // gets its own permission request (and control-plane authority check).
            "Read" | "LS" | "Glob" | "Grep" | "ToolSearch" => Ok(()),
            // Loading skill instructions is not a workspace write. Any tools the
            // skill subsequently requests still pass through this permission gate.
            "Skill" => Ok(()),
            // The Windows PowerShell tool is DENIED for read-only reviewers. It carries
            // its command in the same `command` field, so an earlier revision routed it
            // through the Bash reader below. That reader implements BASH grammar, and
            // every attempt to bolt PowerShell onto it produced a security defect:
            //
            //   * `echo (Set-Content x y)` — PowerShell EVALUATES a parenthesized
            //     sub-expression. Survived only because the tokenizer happens to fail
            //     closed on `(`.
            //   * `git status 2>/dev/null` — the reader strips that literal before its
            //     `>` gate, then approves the ORIGINAL; PowerShell writes the file
            //     `<drive>\dev\null`.
            //   * `cd (Set-Content x y)` — the `cd ` head reached `continue` before the
            //     tokenizer ran: arbitrary-path WRITE.
            //   * `g\it status` — the tokenizer de-escapes `\` per bash, so it reads as
            //     `git`; PowerShell treats `\` as a PATH SEPARATOR and executes
            //     `.\g\it(.cmd/.ps1)` FROM THE REVIEWED TREE: arbitrary code execution
            //     from the reviewed tree: arbitrary code execution.
            //
            // Four defects, each a fresh denylist entry on a parser that models the
            // wrong language, and the escapes got worse each time. `&` (call operator),
            // `--%` (stop-parsing), and profile side effects are still unexamined. So
            // the rule is structural rather than another patch: a bash parser may only
            // gate bash.
            //
            // Cost is nil — reviewers already do their work through the Bash tool (Git
            // Bash on Windows), and this arm never cleared anything beyond `git …`
            // anyway. Restoring PowerShell needs its OWN fail-closed checker, not a
            // re-route through this one.
            "PowerShell" => Err(ClaudeReadOnlyToolDenial::PowerShell),
            // Claude Code's Bash tool runs bash (Git Bash on Windows), so this arm
            // alone may keep a quoted `|` or `&` inside its argument. TermAl does
            // not choose that shell; the guarantee is Claude Code's. A runtime
            // spawned with a setting that changes it stays strict
            // (`claude_bash_tool_shell`).
            "Bash" => {
                let separators = match bash_tool_shell {
                    ClaudeBashToolShell::ClaudeCodeDefault => {
                        ClaudeBashQuotedSeparators::KeptForBash(ClaudeBashExecutor(()))
                    }
                    ClaudeBashToolShell::Unproven => ClaudeBashQuotedSeparators::Refused,
                };
                let Some(command) = request.tool_input.get("command").and_then(Value::as_str)
                else {
                    return Err(ClaudeReadOnlyToolDenial::BashMissingCommand);
                };
                claude_bash_command_check_with(command, cwd, separators)
                    .map_err(ClaudeReadOnlyToolDenial::Bash)
            }
            "Write" | "Edit" | "MultiEdit" | "NotebookEdit" => {
                Err(ClaudeReadOnlyToolDenial::FileEdit)
            }
            tool => Err(ClaudeReadOnlyToolDenial::DisallowedTool(tool.to_owned())),
        }
    }
}

/// `command` without its stderr discards: each `2>/dev/null` or
/// `2> /dev/null` outside quotes that stands as a word of its own, at the
/// start or after unescaped whitespace, and before the end, whitespace, `|`
/// or `&`. Any other occurrence outside quotes returns `None`. Removing it
/// as text would join its neighbours, so `\2>/dev/null'` would leave `\'`:
/// an escaped quote to the splitter while bash reads a real one, hiding a
/// real separator inside a quote. One inside quotes is text bash hands to
/// the command, so it is left where it is, for the caller to judge the
/// command with it.
fn claude_bash_strip_stderr_discard(command: &str) -> Option<String> {
    const FORMS: [&str; 2] = ["2> /dev/null", "2>/dev/null"];
    let mut stripped = String::with_capacity(command.len());
    let mut copied = 0;
    let mut quote: Option<char> = None;
    let mut escaped = false;
    for (index, character) in command.char_indices() {
        if index < copied {
            continue;
        }
        if escaped {
            escaped = false;
            continue;
        }
        match (quote, character) {
            (Some('\''), '\'') | (Some('"'), '"') => quote = None,
            (Some('\''), _) => {}
            (_, '\\') => escaped = true,
            (None, '\'' | '"') => quote = Some(character),
            _ => {}
        }
        if quote.is_some() || escaped || matches!(character, '\'' | '"') {
            continue;
        }
        let Some(form) = FORMS
            .iter()
            .find(|form| command[index..].starts_with(**form))
        else {
            continue;
        };
        let mut before = command[..index].chars().rev();
        let starts_word = match before.next() {
            None => true,
            Some(' ' | '\t') => before.next() != Some('\\'),
            Some(_) => false,
        };
        let ends_word = matches!(
            command[index + form.len()..].chars().next(),
            None | Some(' ' | '\t' | '|' | '&')
        );
        if !starts_word || !ends_word {
            return None;
        }
        stripped.push_str(&command[copied..index]);
        copied = index + form.len();
    }
    stripped.push_str(&command[copied..]);
    Some(stripped)
}

/// Whether a read-only Bash check may find a `|` or `&` inside quotes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ClaudeBashQuotedSeparators {
    /// Split at every `|`, `||` and `&&`, quoted or not, so a quoted one
    /// leaves an unterminated quote and the command is refused. For every
    /// caller whose shell is not proven to be bash.
    Refused,
    /// Keep a quoted `|` or `&` inside its argument
    /// (`claude_bash_top_level_segments`), in a pattern reader's segment
    /// only; a command with one in any other segment is refused
    /// (`claude_bash_tokens_read_patterns`). Only for an executor proven to run
    /// bash, since the quoting rules of other shells differ: the proof can be
    /// made only by the Claude Bash permission adapter.
    KeptForBash(ClaudeBashExecutor),
}

/// The read-only check for a command whose shell is not proven to be bash: a
/// quoted separator is refused. Every caller but the Claude Bash permission
/// adapter uses this.
pub(crate) fn claude_bash_command_is_read_only(command: &str, cwd: &str) -> bool {
    claude_bash_command_read_only_check(command, cwd).is_ok()
}

pub(crate) fn claude_bash_command_read_only_check(
    command: &str,
    cwd: &str,
) -> std::result::Result<(), ClaudeBashDenialReason> {
    claude_bash_command_check_with(command, cwd, ClaudeBashQuotedSeparators::Refused)
}

fn claude_bash_command_check_with(
    command: &str,
    cwd: &str,
    separators: ClaudeBashQuotedSeparators,
) -> std::result::Result<(), ClaudeBashDenialReason> {
    claude_bash_command_check_with_git_policy(command, cwd, separators, true)
}

/// Writable command observations have no enforced no-fetch environment. Keep
/// their carried-check exemptions separate from guarded reviewer permissions.
pub(crate) fn claude_bash_command_preserves_carried_checks(command: &str, cwd: &str) -> bool {
    claude_bash_command_check_with_git_policy(
        command,
        cwd,
        ClaudeBashQuotedSeparators::Refused,
        false,
    )
    .is_ok()
}

fn claude_bash_command_check_with_git_policy(
    command: &str,
    cwd: &str,
    separators: ClaudeBashQuotedSeparators,
    allow_object_queries: bool,
) -> std::result::Result<(), ClaudeBashDenialReason> {
    // Detect background separators on the ORIGINAL command, before the
    // `2>/dev/null` strip below. On input like `echo x \2>/dev/null& touch y`, a
    // text replace would delete `2>/dev/null` and leave `\&`, making the real
    // background `&` look escaped to the (escape-aware) separator gate. Bash
    // escapes the `2`, not the `&`. The strip below also refuses that shape.
    if let Some(reason) = claude_bash_background_separator_denial(command) {
        return Err(reason);
    }

    // Reviewers commonly inspect the same reader-owned path for a short list of
    // literal names. Support that one bounded loop shape by statically expanding
    // it and sending every resulting body command back through this checker. This
    // is deliberately not a general Bash interpreter: dynamic loop values,
    // nested control flow, unknown variables, and trailing commands fail closed.
    if command.trim_start().starts_with("for ") {
        return if claude_bash_literal_for_loop_is_read_only(
            command,
            cwd,
            separators,
            allow_object_queries,
        ) {
            Ok(())
        } else {
            Err(ClaudeBashDenialReason::ForLoop)
        };
    }

    let Some(normalized) = claude_bash_strip_stderr_discard(command) else {
        return Err(ClaudeBashDenialReason::Redirection);
    };
    if normalized.contains(['\n', '\r', ';']) {
        return Err(ClaudeBashDenialReason::SemicolonOrLineBreak);
    }
    if normalized.contains(['>', '<']) {
        return Err(ClaudeBashDenialReason::Redirection);
    }
    if normalized.contains('`') || normalized.contains("$(") {
        return Err(ClaudeBashDenialReason::CommandSubstitution);
    }

    let segments = match separators {
        // Split at every `|`, `||` and `&&`, as text: a quoted one leaves an
        // unterminated quote in a segment, which the tokenizer refuses.
        ClaudeBashQuotedSeparators::Refused => normalized
            .replace("&&", "|")
            .replace("||", "|")
            .split('|')
            .map(|segment| segment.trim().to_owned())
            .collect::<Vec<_>>(),
        // Split only at a `|`, `||` or `&&` outside quotes, so a `|` or `&`
        // inside a quoted argument (a grep alternation) stays in it. A shape
        // the splitter cannot place for every shell fails closed
        // (`claude_bash_top_level_segments`). Only a pattern reader may hold a
        // quoted separator, and it must still pass every check below: the
        // other commands' checks were written for master's split and may read
        // a `|` in an argument as plain text where the program does not (sed's
        // `\|re|` address), so any other segment holding one is refused.
        ClaudeBashQuotedSeparators::KeptForBash(_) => {
            let Some(segments) = claude_bash_top_level_segments(&normalized) else {
                return Err(ClaudeBashDenialReason::UnsupportedShellSyntax);
            };
            for segment in &segments {
                claude_bash_segment_check_quoted_separator(segment)?;
            }
            segments
        }
    };
    let segments: Vec<&str> = segments.iter().map(String::as_str).collect();

    // `cd <dir> && git ...` can retarget git to a *different* repo whose on-disk
    // `.git/config` carries `core.fsmonitor`/`diff.external`/`core.pager` exec sinks
    // that fire during an otherwise read-only subcommand. Allow it ONLY when every
    // `cd` is a no-op into the delegation's own `cwd`: that runs git against the exact
    // same repo and config a plain `git ...` would — which is already allowed — so it
    // adds no attack surface. A `cd` to a subdirectory (which may hold a nested or
    // planted `.git`), a parent, `HOME` (bare `cd`), or any other path fails closed.
    //
    // `runs_git` MUST be decided from tokenized segments, not raw text: the tokenizer
    // (like bash) de-quotes and unescapes, so `'git'`, `"git"`, and `g\it` all execute
    // git. Raw-text matching here would report "no git" for `cd <other> && 'git' status`
    // and skip this guard, while the approval pass below still de-quotes and approves the
    // git command — retargeting git to another repo.
    let runs_git = segments
        .iter()
        .any(|&segment| claude_segment_invokes_git(segment));
    if runs_git {
        for &segment in &segments {
            // Decide "is this a `cd`" from TOKENS, symmetrically with `runs_git`
            // above for the same reason: raw-text matching misses
            // `'cd'` / `"cd"` / `c\d`, which the tokenizer (like bash) de-quotes
            // and executes. Raw matching here skipped the guard for a quoted cd
            // while the approval pass below de-quoted and accepted it.
            let Some(tokens) = claude_bash_segment_tokens(segment) else {
                continue;
            };
            if tokens.first().is_some_and(|token| token == "cd")
                && !claude_cd_segment_targets_cwd(segment, cwd)
            {
                return Err(if tokens.len() == 2 {
                    ClaudeBashDenialReason::CdAwayFromWorkspaceOnGitLine
                } else {
                    ClaudeBashDenialReason::InvalidCdOnGitLine
                });
            }
        }
    }

    let multiple_segments = segments.len() > 1;
    for segment in segments {
        if segment.is_empty() {
            return Err(if multiple_segments {
                ClaudeBashDenialReason::EmptySegment
            } else {
                ClaudeBashDenialReason::EmptyCommand
            });
        }
        if segment == "true" || segment == ":" {
            continue;
        }

        // Tokenize BEFORE classifying the head. The token scanner is this
        // checker's fail-closed arm for expansion / subshell / glob syntax, so no
        // raw-text prefix may reach `continue` ahead of it. A `pwd`/`cd ` prefix
        // used to short-circuit here, so `cd (Set-Content victim.txt data)` was
        // auto-approved WITHOUT ever tokenizing — and PowerShell EVALUATES that
        // parenthesized write, giving a read-only reviewer an arbitrary-path write
        // primitive. `runs_git` already follows this rule; the `cd`/`pwd` heads
        // must do the same.
        let Some(tokens) = claude_bash_segment_command_words(segment) else {
            return Err(ClaudeBashDenialReason::UnsupportedShellSyntax);
        };
        let tokens = tokens.iter().map(String::as_str).collect::<Vec<_>>();

        // `pwd` and `cd <target>` are inert on their own; a `cd` that could
        // retarget git was already vetted against `cwd` by the guard above. Bare
        // `cd` (HOME) and malformed `cd a b` fail closed.
        if matches!(tokens.as_slice(), ["pwd"] | ["cd", _]) {
            continue;
        }
        if tokens.first() == Some(&"cd") {
            return Err(ClaudeBashDenialReason::InvalidCd);
        }

        if !allow_object_queries && tokens.first() == Some(&"git") {
            let index =
                claude_git_leading_options_check(&tokens).map_err(ClaudeBashDenialReason::Git)?;
            if let Some(
                subcommand @ ("cat-file" | "ls-tree" | "rev-list" | "show-ref" | "for-each-ref"
                | "merge-base"),
            ) = tokens.get(index).copied()
            {
                return Err(ClaudeBashDenialReason::Git(
                    ClaudeGitDenialReason::DisallowedSubcommand(subcommand.to_owned()),
                ));
            }
        }
        if allow_object_queries {
            claude_bash_tokens_check(&tokens, Some(cwd))?;
        } else {
            claude_bash_tokens_preserve_carried_checks(&tokens)?;
        }
    }

    Ok(())
}

/// Whether one command of a writable session's line only reads. This is not a
/// permission: a digest program writes nothing, so a session that ran one has
/// not touched the source its carried checks ran on, though the read-only
/// gate refuses that program to a delegation.
fn claude_bash_tokens_preserve_carried_checks(
    tokens: &[&str],
) -> std::result::Result<(), ClaudeBashDenialReason> {
    match tokens.first().copied() {
        Some(command) if CLAUDE_DIGEST_READER_COMMANDS.contains(&command) => Ok(()),
        Some("git") => {
            claude_git_tokens_only_read(tokens, true).map_err(ClaudeBashDenialReason::Git)
        }
        Some("sed") => claude_sed_tokens_preserve_carried_checks(tokens)
            .then_some(())
            .ok_or_else(|| ClaudeBashDenialReason::DisallowedCommandArguments("sed".to_owned())),
        _ => claude_bash_tokens_check(tokens, None),
    }
}

fn claude_bash_literal_for_loop_is_read_only(
    command: &str,
    cwd: &str,
    separators: ClaudeBashQuotedSeparators,
    allow_object_queries: bool,
) -> bool {
    const MAX_LOOP_VALUES: usize = 64;
    const MAX_BODY_COMMANDS: usize = 16;

    let Some(clauses) = claude_bash_top_level_semicolon_clauses(command) else {
        return false;
    };
    if clauses.len() < 3 || clauses.last().map(String::as_str) != Some("done") {
        return false;
    }

    // The header keeps its empty quoted words. Bash runs the body once for
    // `''` too, and a value that expands to nothing takes a word out of the
    // body's command, so a pass that is not checked could run another
    // command than the ones that are. An empty value is refused below.
    let Some(header_tokens) = claude_bash_segment_words(&clauses[0], true) else {
        return false;
    };
    if header_tokens.len() < 4 || header_tokens[0] != "for" || header_tokens[2] != "in" {
        return false;
    }
    let variable = header_tokens[1].as_str();
    if !claude_bash_loop_identifier_is_safe(variable) {
        return false;
    }
    let values = &header_tokens[3..];
    if values.is_empty()
        || values.len() > MAX_LOOP_VALUES
        || values
            .iter()
            .any(|value| !claude_bash_loop_literal_is_safe(value))
    {
        return false;
    }

    let Some(first_body) = claude_bash_strip_keyword(&clauses[1], "do") else {
        return false;
    };
    if first_body.is_empty() {
        return false;
    }
    let mut body = vec![first_body];
    body.extend(clauses[2..clauses.len() - 1].iter().map(String::as_str));
    if body.len() > MAX_BODY_COMMANDS || body.iter().any(|command| command.trim().is_empty()) {
        return false;
    }

    values.iter().all(|value| {
        let expanded = body
            .iter()
            .map(|body_command| claude_expand_bash_loop_variable(body_command, variable, value))
            .collect::<Option<Vec<_>>>();
        expanded.is_some_and(|commands| {
            // Validate the body as one shell sequence, not isolated commands.
            // Directory changes persist between `;` clauses and iterations, so
            // separate checks would miss `cd other; git status` retargeting Git.
            claude_bash_command_check_with_git_policy(
                &commands.join(" && "),
                cwd,
                separators,
                allow_object_queries,
            )
            .is_ok()
        })
    })
}

fn claude_bash_top_level_semicolon_clauses(command: &str) -> Option<Vec<String>> {
    let mut clauses = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut characters = command.chars();

    while let Some(character) = characters.next() {
        if let Some(active_quote) = quote {
            current.push(character);
            if active_quote == '"' && character == '\\' {
                current.push(characters.next()?);
            } else if character == active_quote {
                quote = None;
            }
            continue;
        }

        match character {
            '\\' => {
                current.push(character);
                current.push(characters.next()?);
            }
            '\'' | '"' => {
                quote = Some(character);
                current.push(character);
            }
            ';' => {
                let clause = current.trim();
                if clause.is_empty() {
                    return None;
                }
                clauses.push(clause.to_owned());
                current.clear();
            }
            '\n' | '\r' | '`' => return None,
            _ => current.push(character),
        }
    }

    if quote.is_some() {
        return None;
    }
    let final_clause = current.trim();
    if final_clause.is_empty() {
        return None;
    }
    clauses.push(final_clause.to_owned());
    Some(clauses)
}

/// Checks whether a segment from `claude_bash_top_level_segments` may hold any
/// `|` or `&` it holds, which can only be inside quotes there: it holds none, or
/// its command, as the tokenizer reads it, is a pattern reader
/// (`claude_bash_tokens_check_quoted_separator_reader`). A necessary condition
/// only: the segment's own checks still decide whether it reads only.
fn claude_bash_segment_check_quoted_separator(
    segment: &str,
) -> std::result::Result<(), ClaudeBashDenialReason> {
    if !segment.contains(['|', '&']) {
        return Ok(());
    }
    let Some(tokens) = claude_bash_segment_tokens(segment) else {
        return Err(ClaudeBashDenialReason::UnsupportedShellSyntax);
    };
    let words = tokens.iter().map(String::as_str).collect::<Vec<_>>();
    claude_bash_tokens_check_quoted_separator_reader(&words)
}

/// Checks whether `tokens` run a pattern reader whose words may hold a `|` or
/// `&`: `grep`, `rg`, `git grep`, or `git log` whose every word holding one is
/// the pattern of a `--grep` option (`claude_git_log_separators_are_grep_patterns`).
/// Judged from the command word and from git's subcommand, found past the
/// leading options git's own check accepts (`claude_git_leading_options_check`),
/// never from a substring. It admits no command the per-command checks do not.
fn claude_bash_tokens_check_quoted_separator_reader(
    tokens: &[&str],
) -> std::result::Result<(), ClaudeBashDenialReason> {
    match tokens {
        ["grep" | "rg", ..] => Ok(()),
        ["git", ..] => {
            let index =
                claude_git_leading_options_check(tokens).map_err(ClaudeBashDenialReason::Git)?;
            match tokens.get(index).copied() {
                Some("grep") => Ok(()),
                Some("log")
                    if claude_git_log_separators_are_grep_patterns(&tokens[index + 1..]) =>
                {
                    Ok(())
                }
                _ => Err(ClaudeBashDenialReason::QuotedSeparatorOutsidePatternReader),
            }
        }
        _ => Err(ClaudeBashDenialReason::QuotedSeparatorOutsidePatternReader),
    }
}

/// Whether, in the words after `git log`, every word holding a `|` or `&` is
/// the pattern of a `--grep` option, and at least one is: `--grep=<pattern>`,
/// or the word after a bare `--grep`. Every other option must be one whose
/// words are known, `--name=value` or a flag below that takes no value, since
/// any other could take the next word as its value; after `--` every word is
/// a path, and none may hold one.
fn claude_git_log_separators_are_grep_patterns(arguments: &[&str]) -> bool {
    const FLAGS: &[&str] = &[
        "--oneline",
        "--all",
        "--no-merges",
        "--first-parent",
        "--reverse",
        "--stat",
        "--name-only",
        "--name-status",
        "--no-color",
        "-i",
        "--regexp-ignore-case",
        "-E",
        "--extended-regexp",
        "-F",
        "--fixed-strings",
        "-P",
        "--perl-regexp",
        "--all-match",
        "--invert-grep",
    ];
    let mut held = false;
    let mut index = 0;
    while let Some(&argument) = arguments.get(index) {
        if argument == "--" {
            return held
                && arguments[index + 1..]
                    .iter()
                    .all(|path| !path.contains(['|', '&']));
        }
        if argument == "--grep" {
            let Some(pattern) = arguments.get(index + 1) else {
                return false;
            };
            held |= pattern.contains(['|', '&']);
            index += 2;
            continue;
        }
        if argument.contains(['|', '&']) {
            if !argument.starts_with("--grep=") {
                return false;
            }
            held = true;
        } else if argument.starts_with('-')
            && !argument.contains('=')
            && !FLAGS.contains(&argument)
            // `-<number>`, a count, takes no value.
            && !(argument.len() > 1
                && argument[1..].chars().all(|character| character.is_ascii_digit()))
        {
            return false;
        }
        index += 1;
    }
    held
}

/// The index in `tokens` (`git` first) of git's subcommand, past the leading
/// options git's own check accepts; `None` for any other leading option.
pub(crate) fn claude_git_subcommand_index(tokens: &[&str]) -> Option<usize> {
    claude_git_leading_options_check(tokens).ok()
}

/// Walks leading `git` options before the subcommand, returning the subcommand
/// index or the structured denial reason for the first refused leading option.
fn claude_git_leading_options_check(
    tokens: &[&str],
) -> std::result::Result<usize, ClaudeGitDenialReason> {
    let mut index = 1;
    while let Some(option) = tokens.get(index).copied() {
        match option {
            // Flag-only global options that cannot retarget the repository,
            // force a pager, or relocate the git binary.
            "--no-pager" | "-P" | "--no-optional-locks" => index += 1,
            // First non-option token is the subcommand.
            _ if !option.starts_with('-') => break,
            // Any other leading option is unknown -> fail closed.
            _ => {
                let name = option.split('=').next().unwrap_or(option);
                if name == "-h" || claude_git_long_option_abbreviates(name, "--help") {
                    return Err(ClaudeGitDenialReason::Help);
                }
                return Err(ClaudeGitDenialReason::LeadingOption(name.to_owned()));
            }
        }
    }
    Ok(index)
}

/// The pipeline and list segments of `command`, split at each `|`, `||` and
/// `&&` that is outside quotes and not escaped, each trimmed (an empty one is
/// kept, for the caller to refuse). Quotes and escapes are stepped exactly as
/// `claude_bash_top_level_semicolon_clauses` and `claude_bash_segment_tokens`
/// step them: single quotes escape nothing, inside double quotes a `\` takes
/// the next character, and outside quotes a `\` takes the next character. The
/// segments keep their quotes and escapes for the tokenizer. `None`, so the
/// command is refused, for what cannot be placed the same way by every shell
/// that may run it, or is malformed:
/// - an unterminated quote, or a `\` with nothing after it;
/// - a `|` or `&` escaped outside quotes: a literal to bash, an operator to
///   PowerShell;
/// - a lone `&` (a background job, or bash's `|&`);
/// - a `|` or `&` inside quotes in a command that also holds `\"`: inside
///   double quotes bash keeps `\"` in the string, PowerShell ends it there,
///   so the quoted separator may be a real one;
/// - a `|` or `&` inside quotes in a command that also holds a `\'` or `\"`
///   outside quotes (a literal quote to bash, a quote opener to PowerShell)
///   or a typographic quote U+2018 to U+201F (a quote to PowerShell only):
///   either can move where PowerShell's quote ends;
/// - a `|` or `&` inside quotes in a command that also holds `--%`:
///   PowerShell's stop-parsing token, after which it ignores quotes until
///   the next `|`, so the quoted separator may be a real one.
fn claude_bash_top_level_segments(command: &str) -> Option<Vec<String>> {
    let mut segments = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut quoted_separator = false;
    let mut escaped_quote_outside = false;
    let mut characters = command.chars().peekable();

    while let Some(character) = characters.next() {
        if let Some(active_quote) = quote {
            current.push(character);
            if active_quote == '"' && character == '\\' {
                let next = characters.next()?;
                quoted_separator |= matches!(next, '|' | '&');
                current.push(next);
            } else if character == active_quote {
                quote = None;
            } else {
                quoted_separator |= matches!(character, '|' | '&');
            }
            continue;
        }

        match character {
            '\\' => {
                let next = characters.next()?;
                if matches!(next, '|' | '&') {
                    return None;
                }
                escaped_quote_outside |= matches!(next, '\'' | '"');
                current.push(character);
                current.push(next);
            }
            '\'' | '"' => {
                quote = Some(character);
                current.push(character);
            }
            '|' => {
                if characters.peek() == Some(&'|') {
                    characters.next();
                }
                segments.push(std::mem::take(&mut current).trim().to_owned());
            }
            '&' => {
                if characters.next() != Some('&') {
                    return None;
                }
                segments.push(std::mem::take(&mut current).trim().to_owned());
            }
            _ => current.push(character),
        }
    }

    if quote.is_some() {
        return None;
    }
    if quoted_separator
        && (command.contains("\\\"")
            || escaped_quote_outside
            || command.contains("--%")
            || command
                .chars()
                .any(|character| ('\u{2018}'..='\u{201F}').contains(&character)))
    {
        return None;
    }
    segments.push(current.trim().to_owned());
    Some(segments)
}

fn claude_bash_strip_keyword<'a>(clause: &'a str, keyword: &str) -> Option<&'a str> {
    let rest = clause.strip_prefix(keyword)?;
    if rest.is_empty() {
        return Some(rest);
    }
    rest.chars()
        .next()
        .is_some_and(char::is_whitespace)
        .then(|| rest.trim_start())
}

/// Whether a literal loop may assign `identifier`: a name in lower case.
/// Bash reads its own variables, and a command the environment's, by names
/// in upper case, so a loop over `IFS` splits the body's words elsewhere
/// than the body is read here, and one over `PATH` or `LC_ALL` runs another
/// program or reads a script by other bytes. `_` is bash's own too.
fn claude_bash_loop_identifier_is_safe(identifier: &str) -> bool {
    let mut characters = identifier.chars();
    characters
        .next()
        .is_some_and(|character| character.is_ascii_lowercase())
        && characters.all(|character| {
            character == '_' || character.is_ascii_lowercase() || character.is_ascii_digit()
        })
}

fn claude_bash_loop_literal_is_safe(value: &str) -> bool {
    !value.is_empty()
        && value.chars().all(|character| {
            character.is_ascii_alphanumeric() || matches!(character, '_' | '-' | '.')
        })
}

fn claude_expand_bash_loop_variable(command: &str, variable: &str, value: &str) -> Option<String> {
    let mut expanded = String::with_capacity(command.len());
    let mut quote: Option<char> = None;
    let mut characters = command.chars().peekable();

    while let Some(character) = characters.next() {
        if quote == Some('\'') {
            expanded.push(character);
            if character == '\'' {
                quote = None;
            }
            continue;
        }

        match character {
            '\\' => {
                expanded.push(character);
                expanded.push(characters.next()?);
            }
            '\'' => {
                // A single quote inside an active double-quoted string is a
                // literal character in Bash; it must not replace that quote
                // state and swallow the later closing double quote.
                if quote.is_none() {
                    quote = Some(character);
                }
                expanded.push(character);
            }
            '"' => {
                quote = if quote == Some('"') {
                    None
                } else {
                    Some(character)
                };
                expanded.push(character);
            }
            '$' => {
                if characters.peek() == Some(&'{') {
                    characters.next();
                    let mut name = String::new();
                    let mut closed = false;
                    for next in characters.by_ref() {
                        if next == '}' {
                            closed = true;
                            break;
                        }
                        name.push(next);
                    }
                    if !closed || name != variable {
                        return None;
                    }
                    expanded.push_str(value);
                } else {
                    let mut name = String::new();
                    while characters
                        .peek()
                        .is_some_and(|next| *next == '_' || next.is_ascii_alphanumeric())
                    {
                        name.push(characters.next().expect("peeked loop variable character"));
                    }
                    if name != variable {
                        return None;
                    }
                    expanded.push_str(value);
                }
            }
            '`' | '\n' | '\r' => return None,
            _ => expanded.push(character),
        }
    }

    quote.is_none().then_some(expanded)
}

/// Whether a `cd <target>` segment is a no-op into the delegation's own `cwd`.
///
/// True only for `cd .`, `cd ./`, or `cd <path>` whose normalized form equals `cwd`.
/// A subdirectory, a parent, a bare `cd` (which goes to `HOME`), or a `cd a b` all
/// return false so the caller fails closed. Only a same-folder `cd` runs git against
/// the exact repo and `.git/config` a plain `git ...` would, so it adds no exec-sink
/// surface over what is already allowed. `cwd` is expected pre-normalized by the
/// caller (see `spawn_claude_runtime_with_environment` in `spawn.rs`), and the target is
/// normalized here the same way.
fn claude_cd_segment_targets_cwd(segment: &str, cwd: &str) -> bool {
    let Some(tokens) = claude_bash_segment_tokens(segment) else {
        return false;
    };
    // Exactly `cd <target>`; anything else (bare `cd`, extra args) fails closed.
    if tokens.len() != 2 || tokens[0] != "cd" {
        return false;
    }
    let target = tokens[1].as_str();
    if target == "." || target == "./" {
        return true;
    }
    if cwd.is_empty() {
        return false;
    }
    // Compare as directory keys, not raw strings: `normalize_user_facing_path` does
    // NOT unify `/` vs `\` or case, but the agent writes `cd` with forward slashes
    // while the runtime cwd is stored with backslashes on Windows. A raw `==` then
    // rejects a genuine same-folder `cd`. On Windows the key folds separators
    // and case, so `cd "C:/repo"` matches cwd `C:\repo`. On POSIX a backslash
    // is a filename character and must remain distinct from a slash.
    let style = if cfg!(windows) {
        ClaudeLocalPathStyle::Windows
    } else {
        ClaudeLocalPathStyle::Posix
    };
    claude_local_dir_match_key(&normalize_local_user_facing_path(target), style)
        == claude_local_dir_match_key(cwd, style)
}

#[derive(Clone, Copy)]
pub(crate) enum ClaudeLocalPathStyle {
    Posix,
    Windows,
}

/// Normalizes a user-facing directory path to a comparison key that is
/// insensitive to one trailing separator and, on Windows only, separator spelling
/// and case. POSIX backslashes are preserved. Used only to decide whether a `cd`
/// target is the delegation's own `cwd`; it never touches the filesystem.
pub(crate) fn claude_local_dir_match_key(path: &str, style: ClaudeLocalPathStyle) -> String {
    let unified: String = path
        .chars()
        .map(|character| {
            if matches!(style, ClaudeLocalPathStyle::Windows) && character == '\\' {
                '/'
            } else {
                character
            }
        })
        .collect();
    let trimmed = unified.strip_suffix('/').unwrap_or(&unified);
    if matches!(style, ClaudeLocalPathStyle::Windows) {
        trimmed.to_lowercase()
    } else {
        trimmed.to_owned()
    }
}

/// Whether a segment, parsed the way bash will, invokes `git`. Decided from the
/// tokenizer — which de-quotes and unescapes exactly like the read-only approval pass —
/// so `'git'`, `"git"`, and `g\it` are all recognized. Raw-text matching would let
/// `cd <other-repo> && 'git' status` skip the cd-guard while the approval still runs git
/// against the other repo. A segment that fails to tokenize is not treated as
/// git here; the per-segment loop denies it regardless, so the command still fails closed.
fn claude_segment_invokes_git(segment: &str) -> bool {
    claude_bash_segment_tokens(segment)
        .is_some_and(|tokens| tokens.first().map(String::as_str) == Some("git"))
}

fn claude_bash_background_separator_denial(command: &str) -> Option<ClaudeBashDenialReason> {
    let mut quote: Option<char> = None;
    let mut prev: Option<char> = None;
    let mut characters = command.chars().peekable();

    while let Some(character) = characters.next() {
        if let Some(active_quote) = quote {
            // Double quotes still process `\`; single quotes do not. Either way a
            // `\"` / `\\` must not be mistaken for the closing quote.
            if active_quote == '"' && character == '\\' {
                characters.next();
                prev = None;
                continue;
            }
            if character == active_quote {
                quote = None;
            }
            prev = None;
            continue;
        }

        match character {
            // A backslash escapes the next character, so `\"` / `\&` are literals
            // and must not open a quote or count as a background separator. The
            // tokenizer already de-escapes; this gate must agree, or an escaped
            // quote hides a trailing `& <command>` from the read-only check.
            '\\' => {
                characters.next();
                prev = None;
            }
            '\'' | '"' => {
                quote = Some(character);
                prev = None;
            }
            '&' => {
                if characters.peek() == Some(&'&') {
                    characters.next();
                    prev = None;
                } else if matches!(prev, Some('>' | '<')) || characters.peek() == Some(&'>') {
                    // `2>&1`, `>&2`, `<&3` and `&>` hold an `&` the background
                    // scan sees; the child wrote a redirection, so name that.
                    return Some(ClaudeBashDenialReason::FdRedirection);
                } else {
                    return Some(ClaudeBashDenialReason::BackgroundSeparator);
                }
            }
            other => prev = Some(other),
        }
    }

    None
}

/// Pure readers: they consume stdin/files and write only to stdout. No digest
/// program is among them (`cksum`, `md5sum`, the `sha*sum` family): a
/// reviewer or evaluator identifies an input by the `source_id` the host
/// supplies, and one that hashes files or diff output spends its turn on
/// proof nobody admits. `cmp` compares two files and has no option that
/// writes a file.
const CLAUDE_READ_ONLY_BASH_COMMANDS: &[&str] = &[
    "cat", "cmp", "echo", "grep", "head", "ls", "nl", "pwd", "tail", "wc",
];

/// Digest programs that only read. The gate refuses them; they are listed so
/// that a writable session's use of one still counts as a read
/// ([`claude_bash_command_preserves_carried_checks`]).
const CLAUDE_DIGEST_READER_COMMANDS: &[&str] =
    &["cksum", "md5sum", "sha1sum", "sha256sum", "sha512sum"];

fn claude_bash_tokens_check(
    tokens: &[&str],
    engram_review_root: Option<&str>,
) -> std::result::Result<(), ClaudeBashDenialReason> {
    let Some(command) = tokens.first().copied() else {
        return Err(ClaudeBashDenialReason::EmptyCommand);
    };

    if CLAUDE_READ_ONLY_BASH_COMMANDS.contains(&command) {
        return Ok(());
    }

    match command {
        "date" => claude_date_tokens_are_read_only(tokens)
            .then_some(())
            .ok_or_else(|| ClaudeBashDenialReason::DisallowedCommandArguments(command.to_owned())),
        "rg" => claude_rg_tokens_are_read_only(tokens)
            .then_some(())
            .ok_or_else(|| ClaudeBashDenialReason::DisallowedCommandArguments(command.to_owned())),
        "find" => claude_find_tokens_are_read_only(tokens)
            .then_some(())
            .ok_or_else(|| ClaudeBashDenialReason::DisallowedCommandArguments(command.to_owned())),
        "sed" => claude_sed_tokens_are_read_only(tokens)
            .then_some(())
            .ok_or_else(|| ClaudeBashDenialReason::DisallowedCommandArguments(command.to_owned())),
        "git" => claude_git_tokens_only_read(tokens, false).map_err(ClaudeBashDenialReason::Git),
        "engram" => engram_review_root
            .is_some_and(|cwd| claude_engram_source_is_read_only(tokens, cwd))
            .then_some(())
            .ok_or_else(|| ClaudeBashDenialReason::DisallowedCommandArguments(command.to_owned())),
        _ => Err(ClaudeBashDenialReason::DisallowedCommand(
            command.to_owned(),
        )),
    }
}

fn claude_engram_source_is_read_only(tokens: &[&str], cwd: &str) -> bool {
    let ["engram", "source", "--root", root, "--json"] = tokens else {
        return false;
    };
    let root = FsPath::new(root);
    let review_root = FsPath::new(cwd);
    if !root.is_absolute() || !review_root.is_absolute() {
        return false;
    }
    let (Ok(root), Ok(review_root)) = (root.canonicalize(), review_root.canonicalize()) else {
        return false;
    };
    root.is_dir() && root.starts_with(review_root)
}

fn claude_bash_segment_tokens(segment: &str) -> Option<Vec<String>> {
    claude_bash_segment_words(segment, false)
}

/// The words of `segment` for the check of the command it runs: the tokens,
/// and for `sed` its empty quoted arguments too. Bash passes `''` on as an
/// argument, and where it stands decides which word `sed` takes as its
/// script. Every other check reads its words without them, as before.
fn claude_bash_segment_command_words(segment: &str) -> Option<Vec<String>> {
    let mut words = claude_bash_segment_words(segment, true)?;
    if words.first().map(String::as_str) != Some("sed") {
        words.retain(|word| !word.is_empty());
    }
    Some(words)
}

/// The words bash splits `segment` into, or `None` where it holds syntax this
/// check does not read. `keep_empty` keeps a word that is only quotes (`''`,
/// `""`), which bash passes on as an empty argument.
fn claude_bash_segment_words(segment: &str, keep_empty: bool) -> Option<Vec<String>> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    // Whether the word being read has had a quote in it, so that it is a
    // word even while it is empty.
    let mut quoted = false;

    // The permission checker MUST tokenize the way bash will, including backslash
    // escaping. Otherwise a reviewer command like `git diff --out\put=/x`
    // tokenizes here as the harmless literal `--out\put=/x` (which no deny-list
    // matches) yet bash strips the backslash and runs the denied `--output=/x`.
    // Every read-only check downstream depends on this equivalence.
    let mut characters = segment.chars();
    while let Some(character) = characters.next() {
        if let Some(active_quote) = quote {
            // Inside double quotes bash still unescapes `"`, `\`, `$`, `` ` ``;
            // every other backslash stays literal. Single quotes escape nothing.
            if active_quote == '"' && character == '\\' {
                match characters.next() {
                    Some(next @ ('"' | '\\' | '$' | '`')) => current.push(next),
                    Some(next) => {
                        current.push('\\');
                        current.push(next);
                    }
                    None => return None,
                }
                continue;
            }
            // Parameter/command expansion stays active inside double quotes; we
            // cannot predict the expanded argv, so fail closed.
            if active_quote == '"' && matches!(character, '$' | '`') {
                return None;
            }
            if character == active_quote {
                quote = None;
            } else {
                current.push(character);
            }
            continue;
        }

        match character {
            // Outside quotes, `\<char>` is the literal char (bash drops the
            // backslash) and `\<newline>` is a line continuation.
            '\\' => match characters.next() {
                Some('\n') => {}
                Some(next) => current.push(next),
                None => return None,
            },
            '\'' | '"' => {
                quote = Some(character);
                quoted = keep_empty;
            }
            // Shell expansion / subshell / glob syntax the checker does not
            // emulate: `$'\x2d'` (ANSI-C), `$VAR`/`${..}`/`$(..)` expansion,
            // backtick command substitution, `{a,b}` brace expansion, `(` /
            // process substitution, and unquoted globs (`*`/`?`/`[`, which can
            // expand to a committed filename that looks like an option, e.g.
            // `git diff *` with a tracked `--output=x` file). All rewrite the
            // argv before execution, so classifying the literal text would be
            // unsound. Fail closed instead.
            '{' => {
                if !claude_git_peel_revision_position(&tokens, &current) {
                    return None;
                }
                let mut kind = String::new();
                loop {
                    let next = characters.next()?;
                    if next == '}' {
                        break;
                    }
                    if !next.is_ascii_lowercase() || kind.len() >= 6 {
                        return None;
                    }
                    kind.push(next);
                }
                if !matches!(
                    kind.as_str(),
                    "" | "tree" | "commit" | "blob" | "tag" | "object"
                ) {
                    return None;
                }
                current.push('{');
                current.push_str(&kind);
                current.push('}');
            }
            '$' | '`' | '(' | '*' | '?' | '[' => return None,
            ' ' | '\t' | '\n' => {
                if !current.is_empty() || quoted {
                    tokens.push(std::mem::take(&mut current));
                }
                quoted = false;
            }
            // Bash ends a word only at a space, a tab or a newline. Any
            // other whitespace character stays inside the word there, so a
            // word split at one here would not be a word bash runs: a `--`
            // read off the end of a file name would hide the options after
            // it. Fail closed instead.
            character if character.is_whitespace() => return None,
            _ => current.push(character),
        }
    }

    if quote.is_some() {
        return None;
    }
    if !current.is_empty() || quoted {
        tokens.push(current);
    }
    Some(tokens)
}

fn claude_date_tokens_are_read_only(tokens: &[&str]) -> bool {
    tokens
        .iter()
        .skip(1)
        .all(|token| token.starts_with('+') || matches!(*token, "-u" | "--utc"))
}

fn claude_rg_tokens_are_read_only(tokens: &[&str]) -> bool {
    !tokens
        .iter()
        .skip(1)
        .any(|token| *token == "--pre" || token.starts_with("--pre="))
}

fn claude_find_tokens_are_read_only(tokens: &[&str]) -> bool {
    !tokens.iter().any(|token| {
        matches!(
            *token,
            "-delete"
                | "-exec"
                | "-execdir"
                | "-fls"
                | "-fprint"
                | "-fprint0"
                | "-fprintf"
                | "-ok"
                | "-okdir"
        )
    })
}

/// The `sed` reading for a writable session's carried checks. It is not a
/// permission. The gate refuses every option spelling it does not read; here
/// an option that cannot change a file does not turn a read into a possible
/// write, because that would fence a check for no change to its source. What
/// can change a file is read in every spelling `sed` takes: an in-place edit
/// or a script file, alone, inside a cluster of short options or as an
/// abbreviated long option, and every script, each sent through the same
/// reading as the gate's. Where implementations of `sed` take the words of a
/// line differently, the line is a read only when it is one for each of
/// them (`claude_sed_carried_line_length_follows`).
fn claude_sed_tokens_preserve_carried_checks(tokens: &[&str]) -> bool {
    let mut saw_script_option = false;
    let mut positional_script_checked = false;
    let mut options_ended = false;
    let mut index = 1;

    while let Some(&token) = tokens.get(index) {
        index += 1;
        if !options_ended && token == "--" {
            options_ended = true;
            continue;
        }
        if options_ended || token == "-" || !token.starts_with('-') {
            // The first word that is not an option is the script, unless a
            // script option came before it.
            if !saw_script_option && !positional_script_checked {
                positional_script_checked = true;
                if !claude_sed_script_is_read_only(token) {
                    return false;
                }
            }
            continue;
        }

        if let Some(long) = token.strip_prefix("--") {
            let (name, value) = match long.split_once('=') {
                Some((name, value)) => (name, Some(value)),
                None => (long, None),
            };
            if claude_sed_long_option_abbreviates(name, "in-place")
                || claude_sed_long_option_abbreviates(name, "file")
            {
                return false;
            }
            if claude_sed_long_option_abbreviates(name, "expression") {
                saw_script_option = true;
                let script = match value {
                    Some(script) => script,
                    None => claude_sed_carried_separate_argument(tokens, &mut index),
                };
                if !claude_sed_script_is_read_only(script) {
                    return false;
                }
            } else if value.is_none()
                && claude_sed_long_option_abbreviates(name, "line-length")
                && !claude_sed_carried_line_length_follows(tokens, &mut index)
            {
                return false;
            }
            continue;
        }

        // A cluster of short options. `e` takes the rest of the cluster, or
        // else the next word, as its script. `i` edits in place, as BSD
        // `sed`'s `I` does, and `f` names a script file.
        let cluster = &token[1..];
        for (at, option) in cluster.char_indices() {
            let rest = &cluster[at + option.len_utf8()..];
            match option {
                'i' | 'I' | 'f' => return false,
                'e' => {
                    saw_script_option = true;
                    let script = if rest.is_empty() {
                        claude_sed_carried_separate_argument(tokens, &mut index)
                    } else {
                        rest
                    };
                    if !claude_sed_script_is_read_only(script) {
                        return false;
                    }
                    break;
                }
                // GNU `sed` takes the rest of the cluster, or else the next
                // word, as a line length. BSD `sed`'s `l` takes nothing: it
                // reads the rest as more options and the next word as what
                // it otherwise is. Only a number is the same read for both.
                'l' => {
                    let number_follows = if rest.is_empty() {
                        claude_sed_carried_line_length_follows(tokens, &mut index)
                    } else {
                        rest.chars().all(|digit| digit.is_ascii_digit())
                    };
                    if !number_follows {
                        return false;
                    }
                    break;
                }
                _ => {}
            }
        }
    }

    true
}

/// Whether the word after an option that may take a line length leaves the
/// line one that every `sed` reads the same way, stepping `index` past a
/// number. GNU `sed` takes that word as the length whatever it is; BSD
/// `sed`'s `-l` takes no argument. A number is the length, or else a file,
/// or a script no `sed` runs. Any other word, an empty one too, is a script
/// for one reading and not for another, so the line is not read as a read.
/// No word at all leaves nothing to take.
fn claude_sed_carried_line_length_follows(tokens: &[&str], index: &mut usize) -> bool {
    match tokens.get(*index) {
        None => true,
        Some(word) if !word.is_empty() && word.chars().all(|digit| digit.is_ascii_digit()) => {
            *index += 1;
            true
        }
        Some(_) => false,
    }
}

/// The script an option of `sed` takes as the next word, whatever that word
/// is, stepping `index` past it. No word leaves the script empty.
fn claude_sed_carried_separate_argument<'a>(tokens: &[&'a str], index: &mut usize) -> &'a str {
    let argument = tokens.get(*index).copied().unwrap_or("");
    *index += 1;
    argument
}

/// Whether `name`, a long option of `sed` without its dashes and value, is
/// `option` or a spelling `sed` may take for it: GNU `sed` accepts any
/// prefix of a long option's name. A prefix shared with another option is
/// counted for `option` too.
fn claude_sed_long_option_abbreviates(name: &str, option: &str) -> bool {
    !name.is_empty() && option.starts_with(name)
}

/// Options of `sed` that take no argument and change no file. Any other
/// option is refused, written out in full: GNU `sed` accepts abbreviated long
/// options and clusters of short ones, and a script or an in-place edit could
/// otherwise ride in on a spelling this check does not read.
const CLAUDE_SED_PLAIN_OPTIONS: &[&str] = &[
    "-n",
    "-E",
    "-r",
    "-s",
    "-u",
    "-z",
    "-b",
    "--quiet",
    "--silent",
    "--regexp-extended",
    "--separate",
    "--unbuffered",
    "--null-data",
    "--zero-terminated",
    "--binary",
    "--posix",
    "--sandbox",
    "--debug",
    "--help",
    "--version",
];

fn claude_sed_tokens_are_read_only(tokens: &[&str]) -> bool {
    let mut saw_script_option = false;
    let mut positional_script_checked = false;
    let mut script_follows = false;
    let mut options_ended = false;

    for (index, token) in tokens.iter().enumerate().skip(1) {
        if script_follows {
            // The argument of `-e` or `--expression`, checked where it was named.
            script_follows = false;
            continue;
        }
        if !options_ended && *token == "--" {
            options_ended = true;
            continue;
        }
        if !options_ended {
            if let Some(script) = token.strip_prefix("--expression=") {
                saw_script_option = true;
                if !claude_sed_script_is_read_only(script) {
                    return false;
                }
                continue;
            }
            if *token == "--expression" {
                saw_script_option = true;
                match tokens.get(index + 1).copied() {
                    Some(script) if claude_sed_script_is_read_only(script) => {
                        script_follows = true;
                        continue;
                    }
                    _ => return false,
                }
            }
        }
        // After `--` every word is the script or a file, even one spelled
        // like an option.
        if !options_ended
            && (*token == "-i"
                || *token == "--in-place"
                || token.starts_with("-i")
                || token.starts_with("--in-place=")
                || *token == "-f"
                || *token == "--file"
                || token.starts_with("-f")
                || token.starts_with("--file="))
        {
            return false;
        }

        // `-e`, alone or closing a cluster of argument-free options (`-ne`),
        // with its script attached or as the next argument.
        if !options_ended && let Some(script) = claude_sed_expression_option(token) {
            saw_script_option = true;
            if script.is_empty() {
                // The next word is the script, whatever it is.
                match tokens.get(index + 1).copied() {
                    Some(script) if claude_sed_script_is_read_only(script) => {
                        script_follows = true;
                        continue;
                    }
                    _ => return false,
                }
            }
            if !claude_sed_script_is_read_only(script) {
                return false;
            }
            continue;
        }

        if !options_ended && token.starts_with('-') && token.len() > 1 {
            if CLAUDE_SED_PLAIN_OPTIONS.contains(token) || claude_sed_plain_cluster(token) {
                continue;
            }
            return false;
        }

        if !saw_script_option && !positional_script_checked {
            positional_script_checked = true;
            if !claude_sed_script_is_read_only(token) {
                return false;
            }
        }
    }

    true
}

/// A short option of `sed` that takes no argument.
fn claude_sed_plain_letter(letter: char) -> bool {
    matches!(letter, 'n' | 'E' | 'r' | 's' | 'u' | 'z' | 'b')
}

/// A cluster of short options none of which takes an argument, such as
/// `-nE`.
fn claude_sed_plain_cluster(token: &str) -> bool {
    token.strip_prefix('-').is_some_and(|letters| {
        !letters.starts_with('-') && letters.chars().all(claude_sed_plain_letter)
    })
}

/// The script attached to `-e` in `token`, empty when it is the next
/// argument: `-e`, `-eSCRIPT`, or either after argument-free options in one
/// cluster (`-ne`, `-nEeSCRIPT`). `None` when `token` is not that option.
fn claude_sed_expression_option(token: &str) -> Option<&str> {
    let letters = token.strip_prefix('-')?;
    let (plain, script) = letters.split_once('e')?;
    (!plain.starts_with('-') && plain.chars().all(claude_sed_plain_letter)).then_some(script)
}

/// The git check behind the gate and behind the carried-check reading.
/// `patch_id_reads` admits `git patch-id`, which the gate refuses as a digest
/// and which writes nothing.
fn claude_git_tokens_only_read(
    tokens: &[&str],
    patch_id_reads: bool,
) -> std::result::Result<(), ClaudeGitDenialReason> {
    // Skip a conservative allow-list of leading git global options (e.g.
    // `git --no-pager log`) before reading the subcommand. Unknown leading
    // options fail closed, so this never widens the allowed subcommand set.
    //
    // Every option that can make git load configuration from an
    // attacker-influenced source is deliberately excluded, because several
    // config keys (`diff.external`, `core.fsmonitor`, `core.pager`) execute
    // external programs during otherwise read-only subcommands:
    //
    // * `-c <name>=<value>` injects such a key inline.
    // * `-C`/`--git-dir`/`--work-tree`/`--namespace` retarget the repository.
    //   Only the literal `.git` name is un-committable, so a reviewed change
    //   can track a bare-repo fixture and `git --git-dir=fixture.git
    //   --work-tree=. status` would run that config's `core.fsmonitor` --
    //   reviewed content executing code inside this read-only sandbox.
    // * `--paginate`/`-p` force the pager, making `core.pager` an exec sink.
    // * `--exec-path[=...]` repoints git at another binary.
    //
    // Re-enabling `-C` requires TermAl to neutralize those sinks in the
    // reviewer child's git environment; the checker only approves the agent's
    // verbatim command and cannot do it here.
    let index = claude_git_leading_options_check(tokens)?;

    // Rebuild `[git, subcommand, args...]` so the downstream helpers, which use
    // `.skip(2)`, keep their positional assumptions. A value-taking option with
    // no following subcommand yields just `["git"]`, so `get(1)` denies below.
    let normalized: Vec<&str> = std::iter::once("git")
        .chain(tokens.get(index..).unwrap_or_default().iter().copied())
        .collect();

    let Some(subcommand) = normalized.get(1).copied() else {
        return Err(ClaudeGitDenialReason::MissingSubcommand);
    };

    // `--help` / `-h` dispatch through `git help`, which launches a configured
    // man/browser viewer (a shell-evaluated exec sink) even on read-only
    // subcommands like `git blame --help`. Deny it, and its abbreviations,
    // everywhere.
    if normalized
        .iter()
        .skip(2)
        .any(|token| *token == "-h" || claude_git_long_option_abbreviates(token, "--help"))
    {
        return Err(ClaudeGitDenialReason::Help);
    }

    match subcommand {
        // `shortlog` (and defensively the other listings) accept `--output
        // <path>`, which writes/truncates an arbitrary file; route every listing
        // subcommand through the same output/exec-sink denial as diff/log/show.
        "diff" | "log" | "show" | "blame" | "describe" | "ls-files" | "rev-parse" | "shortlog"
        | "status" | "ls-tree" | "show-ref" => claude_git_output_tokens_are_read_only(&normalized)
            .then_some(())
            .ok_or_else(|| {
                ClaudeGitDenialReason::DisallowedSubcommandOption(subcommand.to_owned())
            }),
        "patch-id" if patch_id_reads => claude_git_output_tokens_are_read_only(&normalized)
            .then_some(())
            .ok_or_else(|| {
                ClaudeGitDenialReason::DisallowedSubcommandOption(subcommand.to_owned())
            }),
        "cat-file" => claude_git_cat_file_is_inspection(&normalized[2..])
            .then_some(())
            .ok_or_else(|| {
                ClaudeGitDenialReason::DisallowedSubcommandOption(subcommand.to_owned())
            }),
        "merge-base" => claude_git_merge_base_is_query(&normalized[2..])
            .then_some(())
            .ok_or_else(|| {
                ClaudeGitDenialReason::DisallowedSubcommandOption(subcommand.to_owned())
            }),
        "for-each-ref" => (claude_git_output_tokens_are_read_only(&normalized)
            && claude_git_for_each_ref_is_query(&normalized[2..]))
        .then_some(())
        .ok_or_else(|| ClaudeGitDenialReason::DisallowedSubcommandOption(subcommand.to_owned())),
        "rev-list" => (claude_git_output_tokens_are_read_only(&normalized)
            && claude_git_rev_list_formats_are_data(&normalized[2..])
            && !normalized.iter().skip(2).any(|token| {
                // Stdin can carry revision pseudo-options past argv
                // inspection, including the configured alternate-ref command.
                ["--alternate-refs", "--stdin", "--show-signature"]
                    .iter()
                    .any(|option| claude_git_long_option_abbreviates(token, option))
            }))
        .then_some(())
        .ok_or_else(|| ClaudeGitDenialReason::DisallowedSubcommandOption(subcommand.to_owned())),
        // `git hash-object` is deliberately NOT allowed: it applies gitattributes clean
        // filters (`filter.<name>.clean = <cmd>`) unless `--no-filters`, so hashing a
        // tracked file in the repo under review can execute a repo-defined command — an
        // exec sink the diff/log/show arm already blocks. Nothing needs it, or
        // `git patch-id`, which is refused with it: an input is identified by
        // the `source_id` the host supplies, not by a digest a child computes.
        "grep" => claude_git_grep_tokens_are_read_only(&normalized)
            .then_some(())
            .ok_or_else(|| {
                ClaudeGitDenialReason::DisallowedSubcommandOption(subcommand.to_owned())
            }),
        // Only the listing form of `remote`; `add`/`remove`/`set-url`/`prune`
        // and friends are non-flag tokens and fail this check.
        "remote" => normalized
            .iter()
            .skip(2)
            .all(|token| matches!(*token, "-v" | "--verbose"))
            .then_some(())
            .ok_or(ClaudeGitDenialReason::RemoteNotListing),
        // A read-only `git branch` is only ever a listing. A deny-list cannot be
        // sound here: git parses clustered short options (`-quorigin/main` is
        // `-q -u origin/main`, which sets the upstream) and expands unambiguous
        // long-option abbreviations (`--uns` -> `--unset-upstream`, `--edi` ->
        // `--edit-description`). Allow an exact listing-only set instead, so any
        // cluster, abbreviation, branch name, or unknown option fails closed.
        "branch" => normalized
            .iter()
            .skip(2)
            .all(|token| {
                matches!(
                    *token,
                    "-a" | "--all"
                        | "-r"
                        | "--remotes"
                        | "-v"
                        | "-vv"
                        | "--verbose"
                        | "-l"
                        | "--list"
                        | "--show-current"
                        | "--no-color"
                ) || token.starts_with("--sort=")
                    || token.starts_with("--format=")
                    || token.starts_with("--contains=")
                    || token.starts_with("--no-contains=")
                    || token.starts_with("--merged=")
                    || token.starts_with("--no-merged=")
                    || token.starts_with("--points-at=")
            })
            .then_some(())
            .ok_or(ClaudeGitDenialReason::BranchNotListing),
        _ => Err(ClaudeGitDenialReason::DisallowedSubcommand(
            subcommand.to_owned(),
        )),
    }
}

/// Returns whether `token` is `option`, its `option=value` form, or any prefix
/// git would expand to `option`. Git accepts unambiguous long-option
/// abbreviations (`--ext` -> `--ext-diff`, `--textc` -> `--textconv`), so an
/// exact-match deny-list is unsound; every abbreviation must fail closed too.
pub(crate) fn claude_git_long_option_abbreviates(token: &str, option: &str) -> bool {
    if !token.starts_with("--") {
        return false;
    }
    let name = token.split('=').next().unwrap_or(token);
    name.len() > 2 && option.starts_with(name)
}

fn claude_git_output_tokens_are_read_only(tokens: &[&str]) -> bool {
    !tokens.iter().skip(2).any(|token| {
        // `--text` is an exact, read-only diff option (force text on binary).
        // git resolves exact option names before abbreviations, so it must not
        // be denied as a `--textconv` abbreviation.
        if *token == "--text" {
            return false;
        }
        ["--output", "--ext-diff", "--textconv"]
            .iter()
            .any(|option| claude_git_long_option_abbreviates(token, option))
    })
}

fn claude_git_grep_tokens_are_read_only(tokens: &[&str]) -> bool {
    !tokens.iter().skip(2).any(|token| {
        // `-O[<pager>]`/`--open-files-in-pager` opens matches in a pager (an exec
        // sink). git bundles short options, so `-nOcat` parses as
        // `-n --open-files-in-pager=cat`; scan the cluster and deny any `O` that
        // git reads as this option. An earlier value-taking option (`-e`/`-f`,
        // context `-A`/`-B`/`-C`, `-m`) consumes the rest as its value, so an
        // `O` after one of those is a value character, not the sink.
        if token.starts_with('-') && !token.starts_with("--") {
            for flag in token.bytes().skip(1) {
                match flag {
                    b'O' => return true,
                    b'e' | b'f' | b'A' | b'B' | b'C' | b'm' => break,
                    _ => {}
                }
            }
            false
        } else {
            // `--text` (git grep -a: treat binary as text) is an exact read-only
            // option; git resolves it before the `--textconv` abbreviation.
            // `--textconv` runs a config-driven filter program (an exec sink, as
            // for diff/log/show) — denied so grep matches the other read paths.
            *token != "--text"
                && (claude_git_long_option_abbreviates(token, "--open-files-in-pager")
                    || claude_git_long_option_abbreviates(token, "--textconv"))
        }
    })
}

/// Parses Claude tool permission request.
fn parse_claude_tool_permission_request(message: &Value) -> Option<ClaudeToolPermissionRequest> {
    if message.get("type").and_then(Value::as_str) != Some("control_request") {
        return None;
    }

    let request = message.get("request")?;
    if request.get("subtype").and_then(Value::as_str) != Some("can_use_tool") {
        return None;
    }

    let request_id = message
        .get("request_id")
        .and_then(Value::as_str)?
        .to_owned();
    let tool_name = request.get("tool_name").and_then(Value::as_str)?;
    let tool_input = request.get("input").cloned().unwrap_or_else(|| json!({}));
    let permission_mode_for_session = request
        .get("permission_suggestions")
        .and_then(Value::as_array)
        .and_then(|suggestions| {
            suggestions.iter().find_map(|suggestion| {
                (suggestion.get("type").and_then(Value::as_str) == Some("setMode")
                    && suggestion.get("destination").and_then(Value::as_str) == Some("session"))
                .then(|| suggestion.get("mode").and_then(Value::as_str))
                .flatten()
                .map(str::to_owned)
            })
        });

    let detail = describe_claude_permission_detail(
        tool_name,
        &tool_input,
        request.get("decision_reason").and_then(Value::as_str),
    );

    Some(ClaudeToolPermissionRequest {
        detail,
        permission_mode_for_session,
        request_id,
        title: "Claude needs approval".to_owned(),
        tool_name: tool_name.to_owned(),
        tool_input,
    })
}

/// Records Claude assistant text delta.
pub(crate) fn record_claude_assistant_text_delta(
    state: &mut ClaudeTurnState,
    recorder: &mut dyn TurnRecorder,
    text: &str,
) -> Result<()> {
    let delta = if state.saw_text_delta {
        text
    } else {
        text.trim_start_matches('\n')
    };
    if delta.is_empty() {
        return Ok(());
    }

    recorder.text_delta(delta)?;
    state.replay_became_unsafe = true;
    state.saw_text_delta = true;
    state.streamed_assistant_text.push_str(delta);
    Ok(())
}

/// Records Claude completed assistant text.
pub(crate) fn record_claude_completed_assistant_text(
    state: &mut ClaudeTurnState,
    recorder: &mut dyn TurnRecorder,
    text: &str,
) -> Result<()> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Ok(());
    }

    if !state.saw_text_delta {
        state.replay_became_unsafe = true;
        state.streamed_assistant_text.clear();
        state.streamed_assistant_text.push_str(trimmed);
        recorder.text_delta(trimmed)?;
        recorder.replace_streaming_text(trimmed)?;
        return recorder.finish_streaming_text();
    }

    match next_completed_codex_text_update(&mut state.streamed_assistant_text, trimmed) {
        // Completion is authoritative for the client, even if the server
        // already accumulated every streamed byte.
        CompletedTextUpdate::NoChange => recorder.republish_streaming_text(trimmed),
        CompletedTextUpdate::Append(unseen_suffix) => {
            recorder.text_delta(&unseen_suffix)?;
            recorder.republish_streaming_text(trimmed)
        }
        CompletedTextUpdate::Replace(replacement_text) => {
            recorder.replace_streaming_text(&replacement_text)
        }
    }
}

/// Finishes Claude assistant text stream.
pub(crate) fn finish_claude_assistant_text_stream<R: TurnRecorder + ?Sized>(
    state: &mut ClaudeTurnState,
    recorder: &mut R,
) -> Result<()> {
    recorder.finish_streaming_text()?;
    state.streamed_assistant_text.clear();
    state.saw_text_delta = false;
    Ok(())
}

/// Clears Claude turn-local state.
pub(crate) fn clear_claude_turn_state(state: &mut ClaudeTurnState) {
    state.approval_keys_this_turn.clear();
    state.unattended_questions_self_resolved_this_turn = 0;
    state.parallel_agent_group_key = None;
    state.parallel_agent_order.clear();
    state.parallel_agents.clear();
    state.pending_tools.clear();
    state.replay_became_unsafe = false;
    state.streamed_assistant_text.clear();
    state.saw_text_delta = false;
}

/// At most this many subagent tool calls are kept pending across root turn
/// resets; past that, their correlation is dropped (their late results then
/// update no card). What may still run is held apart from the parser, by the
/// session (`outstanding_work.rs`), and is not released by this.
const CLAUDE_SUBAGENT_PENDING_TOOL_LIMIT: usize = 256;

/// Clears the subagents' turn-local parser state when the root turn resets,
/// but keeps their pending tool calls: a background subagent's call may end
/// after the root turn that launched it, and its result must still find the
/// call it answers.
pub(crate) fn clear_claude_subagent_turn_state(state: &mut ClaudeTurnState) {
    let mut pending = std::mem::take(&mut state.pending_tools);
    clear_claude_turn_state(state);
    if pending.len() > CLAUDE_SUBAGENT_PENDING_TOOL_LIMIT {
        pending.clear();
    }
    state.pending_tools = pending;
}

/// Resets Claude turn-local parser and recorder state.
pub(crate) fn reset_claude_turn_state<R: TurnRecorder + ?Sized>(
    state: &mut ClaudeTurnState,
    recorder: &mut R,
) -> Result<()> {
    finish_claude_assistant_text_stream(state, recorder)?;
    clear_claude_turn_state(state);
    recorder.reset_turn_state()
}

/// Returns whether a system envelope is proven not to represent prompt work.
/// `before_process_init` says the runtime has not yet reported its first
/// `init`.
pub(crate) fn claude_system_event_is_effect_free(
    message: &Value,
    before_process_init: bool,
) -> bool {
    match message.get("subtype").and_then(Value::as_str) {
        Some("init") => true,
        // Live Claude Code 2.1.220 stream capture emits this status immediately
        // before the replayed user prompt. It describes request admission and
        // does not itself run the prompt.
        Some("status") => message.get("status").and_then(Value::as_str) == Some("requesting"),
        // A process's startup SessionStart hooks run before its first `init`
        // (live 2.1.220 capture), so replaying a prompt cannot run them again.
        // SessionStart also runs mid-process, on every compaction (source
        // compact, live 2.1.288 capture), and the name alone does not say
        // which: only a frame before the first `init` is startup bookkeeping.
        // The `init` a compaction repeats is no such evidence. Prompt hooks
        // such as UserPromptSubmit are never exempt.
        Some("hook_started" | "hook_progress" | "hook_response") => {
            before_process_init
                && message.get("hook_event").and_then(Value::as_str) == Some("SessionStart")
        }
        _ => false,
    }
}

/// Returns whether a Claude `user` envelope is the CLI's echo of the submitted
/// prompt rather than a tool-result boundary.
fn claude_user_event_is_prompt_echo(message: &Value) -> bool {
    let Some(content) = message
        .pointer("/message/content")
        .and_then(Value::as_array)
    else {
        return false;
    };
    !content.is_empty()
        && content.iter().all(|block| {
            matches!(
                block.get("type").and_then(Value::as_str),
                Some("text" | "image")
            )
        })
}

/// Handles Claude event.
pub(crate) fn handle_claude_event(
    message: &Value,
    session_id: &mut Option<String>,
    state: &mut ClaudeTurnState,
    recorder: &mut dyn TurnRecorder,
) -> Result<()> {
    let Some(event_type) = message.get("type").and_then(Value::as_str) else {
        state.replay_became_unsafe = true;
        return Ok(());
    };

    match event_type {
        "system" => {
            if message.get("subtype").and_then(Value::as_str) == Some("init") {
                if let Some(found_session_id) = message.get("session_id").and_then(Value::as_str) {
                    *session_id = Some(found_session_id.to_owned());
                    recorder.note_external_session(found_session_id)?;
                }
            } else if !claude_system_event_is_effect_free(message, session_id.is_none()) {
                // Prompt hooks and future system events may represent effects
                // TermAl does not understand. Fail closed unless the exact
                // envelope is proven process-local or request-admission-only.
                state.replay_became_unsafe = true;
            }
        }
        "stream_event" => {
            let Some(stream_type) = message.pointer("/event/type").and_then(Value::as_str) else {
                state.replay_became_unsafe = true;
                return Ok(());
            };

            match stream_type {
                "content_block_delta" => {
                    if let Some(text) = message
                        .pointer("/event/delta/text")
                        .or_else(|| message.pointer("/event/delta/text_delta"))
                        .and_then(Value::as_str)
                    {
                        record_claude_assistant_text_delta(state, recorder, text)?;
                    } else {
                        // Thinking, tool-input, and future delta shapes are
                        // not proven safe to replay.
                        state.replay_became_unsafe = true;
                    }
                }
                "message_stop" => {
                    // Claude can emit the final assistant payload after `message_stop`.
                    // Keep the current text bubble open so any unseen suffix lands in it.
                }
                _ => {
                    state.replay_became_unsafe = true;
                }
            }
        }
        "assistant" => {
            if let Some(contents) = message
                .pointer("/message/content")
                .and_then(Value::as_array)
            {
                for content in contents {
                    let Some(content_type) = content.get("type").and_then(Value::as_str) else {
                        state.replay_became_unsafe = true;
                        continue;
                    };

                    match content_type {
                        "text" => {
                            if let Some(text) = content.get("text").and_then(Value::as_str) {
                                record_claude_completed_assistant_text(state, recorder, text)?;
                            }
                        }
                        "thinking" => {
                            if let Some(thinking) = content.get("thinking").and_then(Value::as_str)
                            {
                                state.replay_became_unsafe = true;
                                finish_claude_assistant_text_stream(state, recorder)?;
                                let lines = split_thinking_lines(thinking);
                                recorder.push_thinking("Thinking", lines)?;
                            }
                        }
                        "tool_use" => {
                            state.replay_became_unsafe = true;
                            finish_claude_assistant_text_stream(state, recorder)?;
                            register_claude_tool_use(content, state, recorder)?;
                        }
                        _ => {
                            state.replay_became_unsafe = true;
                        }
                    }
                }
            } else {
                state.replay_became_unsafe = true;
            }
        }
        "user" => {
            // --replay-user-messages echoes the submitted text/image prompt on
            // stdout before the assistant response. That echo is effect-free;
            // tool results and unknown user content remain replay barriers.
            if !claude_user_event_is_prompt_echo(message) {
                state.replay_became_unsafe = true;
            }
            handle_claude_tool_result(message, state, recorder)?;
        }
        // Claude Code 2.1.220 emits this telemetry envelope immediately
        // before the terminal result. It reports quota state only and does not
        // represent assistant output, a tool boundary, or a hook effect.
        "rate_limit_event" => {}
        "result" => {
            reset_claude_turn_state(state, recorder)?;

            if message
                .get("is_error")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                recorder.error(&summarize_error(message))?;
            }
        }
        _ => {
            state.replay_became_unsafe = true;
        }
    }

    Ok(())
}

/// Registers Claude tool use.
pub(crate) fn register_claude_tool_use(
    content: &Value,
    state: &mut ClaudeTurnState,
    recorder: &mut dyn TurnRecorder,
) -> Result<()> {
    let id = content.get("id").and_then(Value::as_str);
    let name = content.get("name").and_then(Value::as_str);
    if id.is_none() || name != Some("Bash") {
        recorder.native_tool_start(id, name == Some("Bash"), content)?;
    }
    let Some(tool_id) = id else {
        return Ok(());
    };
    let Some(name) = name else {
        return Ok(());
    };

    let input = content.get("input");
    let command = input
        .and_then(|value| value.get("command"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let description = input
        .and_then(|value| value.get("description"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let file_path = input
        .and_then(|value| value.get("file_path").or_else(|| value.get("filePath")))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let subagent_type = input
        .and_then(|value| {
            value
                .get("subagent_type")
                .or_else(|| value.get("subagentType"))
        })
        .and_then(Value::as_str)
        .map(str::to_owned);
    let run_in_background = input
        .and_then(|value| value.get("run_in_background"))
        .and_then(Value::as_bool)
        .unwrap_or(false);

    state.pending_tools.insert(
        tool_id.to_owned(),
        ClaudeToolUse {
            command: command.clone(),
            description: description.clone(),
            file_path,
            name: name.to_owned(),
            subagent_type: subagent_type.clone(),
            run_in_background,
        },
    );

    match name {
        "Bash" => {
            let command_label = command
                .as_deref()
                .or(description.as_deref())
                .unwrap_or("Bash");
            // Only the command line itself says what runs; the description
            // shown in its place is prose.
            recorder.native_command_started(
                id,
                content,
                command_label,
                command.as_deref(),
                None,
            )?;
        }
        "Task" => {
            if state.parallel_agent_group_key.is_none() {
                state.parallel_agent_group_key = Some(format!("claude-task-group-{tool_id}"));
            }
            if !state.parallel_agents.contains_key(tool_id) {
                state.parallel_agent_order.push(tool_id.to_owned());
            }
            state.parallel_agents.insert(
                tool_id.to_owned(),
                ParallelAgentProgress {
                    detail: Some("Initializing...".to_owned()),
                    id: tool_id.to_owned(),
                    source: ParallelAgentSource::Tool,
                    status: ParallelAgentStatus::Initializing,
                    title: describe_claude_task_tool(
                        description.as_deref(),
                        subagent_type.as_deref(),
                    ),
                },
            );
            sync_claude_parallel_agents(state, recorder)?;
        }
        _ => {}
    }

    Ok(())
}
/// Handles Claude tool result.
pub(crate) fn handle_claude_tool_result(
    message: &Value,
    state: &mut ClaudeTurnState,
    recorder: &mut dyn TurnRecorder,
) -> Result<()> {
    let Some(contents) = message
        .pointer("/message/content")
        .and_then(Value::as_array)
    else {
        return Ok(());
    };

    for content in contents {
        if content.get("type").and_then(Value::as_str) != Some("tool_result") {
            continue;
        }

        let Some(tool_use_id) = content.get("tool_use_id").and_then(Value::as_str) else {
            continue;
        };
        let Some(tool_use) = state.pending_tools.remove(tool_use_id) else {
            continue;
        };

        let is_error = content
            .get("is_error")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let detail = extract_claude_tool_result_text(message, content);
        let refused = is_error && claude_tool_call_refused(message, tool_use_id, &detail);
        // A refusal can echo an arbitrarily long input. Bound it once here so
        // every tool's handler keeps only a bounded reason on the session.
        let detail = if refused {
            bounded_claude_refusal(&detail)
        } else {
            detail
        };

        match tool_use.name.as_str() {
            "Bash" => handle_claude_bash_result(
                tool_use_id,
                &tool_use,
                message.get("tool_use_result"),
                &detail,
                is_error,
                refused,
                recorder,
            )?,
            "Task" => handle_claude_task_result(
                tool_use_id,
                &tool_use,
                &detail,
                is_error,
                state,
                recorder,
            )?,
            "Write" | "Edit" => handle_claude_file_result(
                &tool_use,
                message.get("tool_use_result"),
                &detail,
                is_error,
                recorder,
            )?,
            "AskUserQuestion" => {
                // A user Skip or unattended self-resolution already records
                // a resolved question card. Claude reports the corresponding
                // deny as an error-shaped tool result; suppress only those
                // known denial outcomes so unexpected tool failures remain
                // visible in the transcript.
                if is_error && !is_expected_claude_ask_user_question_denial(&detail) {
                    recorder.error(&detail)?;
                }
            }
            _ => {
                if is_error {
                    recorder.error(&detail)?;
                }
            }
        }
    }

    Ok(())
}
/// Handles Claude task result.
fn handle_claude_task_result(
    tool_use_id: &str,
    tool_use: &ClaudeToolUse,
    detail: &str,
    is_error: bool,
    state: &mut ClaudeTurnState,
    recorder: &mut dyn TurnRecorder,
) -> Result<()> {
    let title = describe_claude_task_tool(
        tool_use.description.as_deref(),
        tool_use.subagent_type.as_deref(),
    );
    let summarized_detail = summarize_claude_task_detail(detail, is_error);
    let status = if is_error {
        ParallelAgentStatus::Error
    } else {
        ParallelAgentStatus::Completed
    };

    if let Some(agent) = state.parallel_agents.get_mut(tool_use_id) {
        agent.detail = Some(summarized_detail.clone());
        if agent.source != ParallelAgentSource::Tool {
            eprintln!(
                "claude task warning> resetting non-tool parallel agent source for `{tool_use_id}`"
            );
            agent.source = ParallelAgentSource::Tool;
        }
        agent.status = status;
        if agent.title.trim().is_empty() {
            agent.title = title.clone();
        }
    } else {
        state.parallel_agent_order.push(tool_use_id.to_owned());
        state.parallel_agents.insert(
            tool_use_id.to_owned(),
            ParallelAgentProgress {
                detail: Some(summarized_detail.clone()),
                id: tool_use_id.to_owned(),
                source: ParallelAgentSource::Tool,
                status,
                title: title.clone(),
            },
        );
    }

    sync_claude_parallel_agents(state, recorder)?;

    let trimmed = detail.trim();
    let result_summary = if trimmed.is_empty() {
        if is_error {
            Some(summarized_detail.as_str())
        } else {
            None
        }
    } else {
        Some(trimmed)
    };
    if let Some(summary) = result_summary {
        recorder.push_subagent_result(&title, summary, None, None)?;
    }

    Ok(())
}

/// Syncs Claude parallel agents.
fn sync_claude_parallel_agents(
    state: &ClaudeTurnState,
    recorder: &mut dyn TurnRecorder,
) -> Result<()> {
    let Some(key) = state.parallel_agent_group_key.as_deref() else {
        return Ok(());
    };

    let agents = state
        .parallel_agent_order
        .iter()
        .filter_map(|agent_id| state.parallel_agents.get(agent_id).cloned())
        .collect::<Vec<_>>();
    if agents.is_empty() {
        return Ok(());
    }

    recorder.upsert_parallel_agents(key, &agents)
}

/// Describes Claude task tool.
fn describe_claude_task_tool(description: Option<&str>, subagent_type: Option<&str>) -> String {
    let trimmed_description = description.unwrap_or("").trim();
    if !trimmed_description.is_empty() {
        return trimmed_description.to_owned();
    }

    let trimmed_subagent_type = subagent_type.unwrap_or("").trim();
    if !trimmed_subagent_type.is_empty() {
        return format!("{} agent", trimmed_subagent_type.replace('-', " "));
    }

    "Task agent".to_owned()
}

/// Summarizes Claude task detail.
fn summarize_claude_task_detail(detail: &str, is_error: bool) -> String {
    let trimmed = detail.trim();
    if trimmed.is_empty() {
        return if is_error {
            "Task failed.".to_owned()
        } else {
            "Completed.".to_owned()
        };
    }

    make_preview(trimmed)
}
/// Handles Claude bash result.
fn handle_claude_bash_result(
    tool_use_id: &str,
    tool_use: &ClaudeToolUse,
    tool_use_result: Option<&Value>,
    detail: &str,
    is_error: bool,
    refused: bool,
    recorder: &mut dyn TurnRecorder,
) -> Result<()> {
    if refused {
        // The Claude CLI refused the command itself and never ran it. No
        // permission request is live, so nothing can be approved: the
        // command ends with the refusal as its reason.
        return recorder.command_refused(
            tool_use_id,
            tool_use.command.as_deref().unwrap_or("Bash"),
            detail,
        );
    }

    let stdout = tool_use_result
        .and_then(|value| value.get("stdout"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let stderr = tool_use_result
        .and_then(|value| value.get("stderr"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let interrupted = tool_use_result
        .and_then(|value| value.get("interrupted"))
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let mut output = String::new();
    if !stdout.is_empty() {
        output.push_str(stdout);
    }
    if !stderr.is_empty() {
        if !output.is_empty() && !output.ends_with('\n') {
            output.push('\n');
        }
        output.push_str(stderr);
    }
    if output.trim().is_empty() && !detail.is_empty() {
        output.push_str(detail);
    }

    let status = if is_error || interrupted {
        CommandStatus::Error
    } else {
        CommandStatus::Success
    };
    let command = tool_use.command.as_deref().unwrap_or("Bash");
    // A command Claude Code moved to the background (a timeout, the user, a
    // turn abort) runs on: its result marks the move, not its end.
    let moved_to_background = tool_use_result
        .and_then(|value| value.get("backgroundTaskId"))
        .and_then(Value::as_str)
        .is_some_and(|task| !task.is_empty());
    let exit = EngramHost::claude_command_exit(
        is_error,
        interrupted,
        tool_use.run_in_background || moved_to_background,
        detail,
    );
    // Persisted metadata describes an omitted tail, not a passing verdict.
    // Never open its path or include it in the check-credit diagnostic.
    let runtime_output_cut = tool_use_result.is_some_and(|value| {
        value
            .get("persistedOutputPath")
            .and_then(Value::as_str)
            .is_some_and(|path| !path.trim().is_empty())
            && value
                .get("persistedOutputSize")
                .and_then(Value::as_u64)
                .is_some_and(|size| size > output.len() as u64)
    });
    recorder.command_completed_with_capture(
        tool_use_id,
        command,
        output.trim_end(),
        status,
        exit,
        runtime_output_cut,
        interrupted && !moved_to_background,
    )
}

/// Handles Claude file result.
fn handle_claude_file_result(
    tool_use: &ClaudeToolUse,
    tool_use_result: Option<&Value>,
    detail: &str,
    is_error: bool,
    recorder: &mut dyn TurnRecorder,
) -> Result<()> {
    if is_error {
        // A refusal by the Claude CLI itself has no live permission request
        // behind it; it is reported, already bounded, like any other failed
        // file tool.
        recorder.error(detail)?;
        return Ok(());
    }

    let Some(tool_use_result) = tool_use_result else {
        return Ok(());
    };

    let tool_kind = tool_use_result
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("");
    let Some(file_path) = tool_use_result
        .get("filePath")
        .and_then(Value::as_str)
        .or(tool_use.file_path.as_deref())
    else {
        return Ok(());
    };

    match tool_kind {
        "create" => {
            let content = tool_use_result
                .get("content")
                .and_then(Value::as_str)
                .unwrap_or("");
            let diff = content
                .lines()
                .map(|line| format!("+{line}"))
                .collect::<Vec<_>>()
                .join("\n");
            recorder.push_diff(
                file_path,
                &format!("Created {}", short_file_name(file_path)),
                &diff,
                ChangeType::Create,
            )?;
        }
        "update" => {
            let diff = tool_use_result
                .get("structuredPatch")
                .and_then(Value::as_array)
                .map(|patches| flatten_structured_patch(patches.as_slice()))
                .filter(|diff| !diff.trim().is_empty())
                .unwrap_or_else(|| {
                    fallback_file_diff(
                        tool_use_result
                            .get("originalFile")
                            .and_then(Value::as_str)
                            .unwrap_or(""),
                        tool_use_result
                            .get("content")
                            .and_then(Value::as_str)
                            .unwrap_or(""),
                    )
                });
            recorder.push_diff(
                file_path,
                &format!("Updated {}", short_file_name(file_path)),
                &diff,
                ChangeType::Edit,
            )?;
        }
        _ => {}
    }

    Ok(())
}

/// Extracts Claude tool result text.
fn extract_claude_tool_result_text(message: &Value, content: &Value) -> String {
    if let Some(text) = content.get("content").and_then(Value::as_str) {
        return text.to_owned();
    }
    if let Some(parts) = content.get("content").and_then(Value::as_array) {
        let combined = parts
            .iter()
            .filter_map(|part| {
                part.get("text")
                    .and_then(Value::as_str)
                    .or_else(|| part.get("content").and_then(Value::as_str))
            })
            .collect::<Vec<_>>()
            .join("\n");
        if !combined.trim().is_empty() {
            return combined;
        }
    }
    if let Some(text) = message.get("tool_use_result").and_then(Value::as_str) {
        return text.to_owned();
    }
    if let Some(text) = message
        .get("tool_use_result")
        .and_then(|value| value.get("stderr"))
        .and_then(Value::as_str)
    {
        return text.to_owned();
    }

    "Claude tool call failed.".to_owned()
}
/// `non_execution_kind` values with which the Claude CLI marks a tool call it
/// refused rather than ran. `interrupted` and `cancelled` are stops, which
/// keep their own path; any other value is read as not a refusal.
const CLAUDE_REFUSAL_KINDS: &[&str] = &[
    "user-rejected",
    "permission-rule",
    "automode-blocked",
    "automode-unavailable",
    "automode-parsing-error",
];

/// The Claude CLI's own refusal wording, for a result that carries no
/// `non_execution_kind`: older builds send none, and a subagent's entry may
/// carry only its permission decision. Each entry is the start of the
/// refusal and, where its wording has one, a phrase it must also contain.
const CLAUDE_REFUSAL_WORDING: &[(&str, Option<&str>)] = &[
    ("Claude requested permissions to ", None),
    ("Permission to ", Some(" denied")),
    ("Permission for this ", Some(" denied")),
];

/// Whether the Claude CLI refused the tool call `tool_use_id` instead of
/// running it. The CLI says so in the user frame's `tool_result_meta`; its
/// wording decides only when it says nothing about whether the call ran.
fn claude_tool_call_refused(message: &Value, tool_use_id: &str, detail: &str) -> bool {
    let kind = message
        .get("tool_result_meta")
        .and_then(Value::as_array)
        .and_then(|entries| {
            entries
                .iter()
                .find(|entry| entry.get("id").and_then(Value::as_str) == Some(tool_use_id))
        })
        .and_then(|entry| entry.get("non_execution_kind"))
        .and_then(Value::as_str);
    match kind {
        Some(kind) => CLAUDE_REFUSAL_KINDS.contains(&kind),
        None => is_permission_denial(detail),
    }
}

/// Whether `detail` is worded as a Claude CLI refusal.
fn is_permission_denial(detail: &str) -> bool {
    let detail = detail.trim_start();
    let detail = detail.strip_prefix("<tool_use_error>").unwrap_or(detail);
    // Kept from the earlier matcher: a refusal that names the requested
    // permissions without the CLI's current opening (such as "The user
    // denied the requested permissions") is still a refusal.
    detail.contains("requested permissions")
        || CLAUDE_REFUSAL_WORDING.iter().any(|(start, phrase)| {
            detail.starts_with(start) && phrase.is_none_or(|phrase| detail.contains(phrase))
        })
}

/// Returns whether an AskUserQuestion error is the expected result of a
/// permission deny that TermAl deliberately sent. Match only TermAl's own
/// decision messages: a generic permission-looking failure can still be an
/// unexpected AskUserQuestion error that belongs in the transcript.
fn is_expected_claude_ask_user_question_denial(detail: &str) -> bool {
    detail.contains(CLAUDE_UNATTENDED_QUESTION_DENIAL)
        || detail.contains(CLAUDE_USER_DECLINED_QUESTION_MESSAGE)
}

/// Longest Claude CLI refusal kept on the session; the path or command it
/// names can be arbitrarily long.
const CLAUDE_REFUSAL_MAX_CHARS: usize = 2_000;

/// The Claude CLI's own refusal text, bounded for the transcript.
fn bounded_claude_refusal(detail: &str) -> String {
    truncate_chars(detail.trim(), CLAUDE_REFUSAL_MAX_CHARS)
}

/// Describes Claude tool request.
fn describe_claude_tool_request(request: &ClaudeToolPermissionRequest) -> String {
    describe_claude_tool_action_from_parts(&request.tool_name, &request.tool_input)
}

/// Describes Claude tool action from parts.
fn describe_claude_tool_action_from_parts(tool_name: &str, tool_input: &Value) -> String {
    match tool_name {
        "Write" | "Edit" => tool_input
            .get("file_path")
            .or_else(|| tool_input.get("filePath"))
            .and_then(Value::as_str)
            .map(|file_path| format!("{tool_name} {file_path}"))
            .unwrap_or_else(|| tool_name.to_owned()),
        "Bash" => tool_input
            .get("command")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .unwrap_or_else(|| tool_name.to_owned()),
        _ => tool_name.to_owned(),
    }
}

/// Describes Claude permission detail.
fn describe_claude_permission_detail(
    tool_name: &str,
    tool_input: &Value,
    decision_reason: Option<&str>,
) -> String {
    let specific = match tool_name {
        "Write" => tool_input
            .get("file_path")
            .or_else(|| tool_input.get("filePath"))
            .and_then(Value::as_str)
            .map(|file_path| format!("Claude requested permission to write to {file_path}.")),
        "Edit" => tool_input
            .get("file_path")
            .or_else(|| tool_input.get("filePath"))
            .and_then(Value::as_str)
            .map(|file_path| format!("Claude requested permission to edit {file_path}.")),
        "Bash" => tool_input
            .get("command")
            .and_then(Value::as_str)
            .map(|command| format!("Claude requested permission to run `{command}`.")),
        _ => None,
    };

    match (
        specific,
        decision_reason
            .map(str::trim)
            .filter(|reason| !reason.is_empty()),
    ) {
        (Some(specific), Some(reason)) => format!("{specific} Reason: {reason}."),
        (Some(specific), None) => specific,
        (None, Some(reason)) => format!("Claude requested approval. Reason: {reason}."),
        (None, None) => "Claude requested approval.".to_owned(),
    }
}

fn split_thinking_lines(thinking: &str) -> Vec<String> {
    let lines = thinking
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect::<Vec<_>>();

    if lines.is_empty() && !thinking.trim().is_empty() {
        vec![thinking.trim().to_owned()]
    } else {
        lines
    }
}
