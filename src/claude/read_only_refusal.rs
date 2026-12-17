// Owns the text of the refusal a read-only Claude child gets when the
// read-only gate denies a request: the rule the request broke and the form
// that is allowed instead, for Bash commands, the PowerShell tool, file edits,
// the tracker and any other tool. Does not own the decision itself: which
// requests are allowed — and the structured denial reason when one is refused
// — is decided in turn_processing.rs (`read_only_claude_permission_decision`,
// `claude_bash_command_read_only_check` and the git checks), and this file
// only formats that reason into refusal text.

use crate::claude::turn_processing::{
    ClaudeBashDenialReason, ClaudeGitDenialReason, ClaudeReadOnlyToolDenial,
};

/// The refusal a read-only Claude child gets for a request the gate denied:
/// the rule it broke and what it may do instead, so it can adapt in one step
/// rather than guess. It says "delegation", not "reviewer": the gate is shared
/// by reviewers and acceptance evaluators and does not know which it serves.
///
/// This formats a structured denial already produced by the checker pass; it
/// never re-parses the command or re-decides permission.
pub(crate) fn read_only_claude_denial(denial: &ClaudeReadOnlyToolDenial, cwd: &str) -> String {
    const READ_ONLY_TOOLS: &str = "Allowed: the Read, Grep, Glob, LS, ToolSearch and Skill \
         tools, and read-only commands through the Bash tool.";
    let (subject, rule, allowed) = match denial {
        ClaudeReadOnlyToolDenial::Tracker => (
            "tracker",
            "this delegation has no tracker access; the parent session reads and writes the \
             tracker."
                .to_owned(),
            READ_ONLY_TOOLS.to_owned(),
        ),
        ClaudeReadOnlyToolDenial::BashMissingCommand => (
            "Bash",
            "a Bash request without a command is refused.".to_owned(),
            claude_read_only_bash_allowed_form(cwd),
        ),
        ClaudeReadOnlyToolDenial::Bash(reason) => (
            "Bash",
            claude_bash_refusal_rule(reason),
            claude_read_only_bash_allowed_form(cwd),
        ),
        ClaudeReadOnlyToolDenial::PowerShell => (
            "PowerShell",
            "the PowerShell tool is always refused in a read-only delegation.".to_owned(),
            claude_read_only_bash_allowed_form(cwd),
        ),
        ClaudeReadOnlyToolDenial::FileEdit => (
            "file edit",
            "a read-only delegation may not write or edit files.".to_owned(),
            READ_ONLY_TOOLS.to_owned(),
        ),
        ClaudeReadOnlyToolDenial::DisallowedTool(tool) => (
            "tool",
            format!(
                "`{}` is not one of the tools a read-only delegation may use.",
                claude_refusal_quote_text(tool)
            ),
            READ_ONLY_TOOLS.to_owned(),
        ),
    };
    format!(
        "TermAl denied this {subject} request because this Claude delegation is read-only. \
         Rule: {rule} {allowed}"
    )
}

/// The command form a read-only child may use, said with every Bash and
/// PowerShell refusal.
fn claude_read_only_bash_allowed_form(cwd: &str) -> String {
    let workspace = if cwd.is_empty() {
        "the workspace".to_owned()
    } else {
        format!("the workspace ({})", claude_refusal_quote_text(cwd))
    };
    format!(
        "Allowed: one read-only command per call through the Bash tool, run in {workspace} \
         as it is, or several read-only commands joined with `&&` or `|`, for example \
         `git diff --cached --stat` or `git diff HEAD --stat | tail -n 1`; read file content \
         with the Read, Grep and Glob tools."
    )
}

/// Text from the request quoted back in a refusal, kept to one short line:
/// control characters, line and paragraph separators, and invisible format
/// characters (bidirectional overrides, zero-width marks) become spaces.
fn claude_refusal_quote_text(text: &str) -> String {
    const MAX_CHARS: usize = 200;
    let single_line: String = text
        .chars()
        .map(|character| {
            if character.is_control() || claude_refusal_invisible_format_character(character) {
                ' '
            } else {
                character
            }
        })
        .collect();
    if single_line.chars().count() > MAX_CHARS {
        let cut: String = single_line.chars().take(MAX_CHARS).collect();
        format!("{cut}…")
    } else {
        single_line
    }
}

/// Invisible format characters a refusal must not echo: bidirectional
/// controls, zero-width marks, the line and paragraph separators, and the
/// byte-order mark.
fn claude_refusal_invisible_format_character(character: char) -> bool {
    matches!(
        character,
        '\u{00AD}'
            | '\u{061C}'
            | '\u{180E}'
            | '\u{200B}'..='\u{200F}'
            | '\u{2028}'..='\u{202E}'
            | '\u{2060}'..='\u{206F}'
            | '\u{FEFF}'
    )
}

/// Formats the structured Bash denial reason returned by the checker pass.
fn claude_bash_refusal_rule(reason: &ClaudeBashDenialReason) -> String {
    match reason {
        ClaudeBashDenialReason::FdRedirection => {
            "redirection is refused, including `2>&1`, `>&2` and `&>`; only `2>/dev/null` is \
             allowed."
                .to_owned()
        }
        ClaudeBashDenialReason::BackgroundSeparator => "a background `&` is refused.".to_owned(),
        ClaudeBashDenialReason::ForLoop => {
            "the only loop allowed is `for NAME in literal values; do read-only commands; \
             done`, and every command in its body must pass on its own; run a body command \
             alone to see the rule it breaks."
                .to_owned()
        }
        ClaudeBashDenialReason::SemicolonOrLineBreak => {
            "`;` and line breaks are refused anywhere on the line, even inside quotes, so \
             commands cannot be chained that way."
                .to_owned()
        }
        ClaudeBashDenialReason::Redirection => {
            "redirection is refused: `>` and `<` may not appear anywhere on the line, even \
             inside quotes, except in `2>/dev/null`."
                .to_owned()
        }
        ClaudeBashDenialReason::CommandSubstitution => {
            "command substitution is refused: `$(` and backticks may not appear anywhere on \
             the line, even inside quotes."
                .to_owned()
        }
        ClaudeBashDenialReason::UnsupportedShellSyntax => {
            "this shell syntax is refused: variables, globs, subshells, braces and \
             unbalanced quotes cannot be checked."
                .to_owned()
        }
        ClaudeBashDenialReason::QuotedSeparatorOutsidePatternReader => {
            "a quoted `|` or `&` is allowed only in `grep`, `rg`, `git grep`, or a \
             `git log --grep` pattern."
                .to_owned()
        }
        ClaudeBashDenialReason::CdAwayFromWorkspaceOnGitLine => {
            "a `cd` away from the workspace is refused on a line that runs git.".to_owned()
        }
        ClaudeBashDenialReason::InvalidCdOnGitLine => {
            "a bare `cd`, or a `cd` with more than one argument, is refused on a line that runs \
             git."
                .to_owned()
        }
        ClaudeBashDenialReason::EmptyCommand => "an empty command is refused.".to_owned(),
        ClaudeBashDenialReason::EmptySegment => {
            "an empty command between `&&`, `||` or `|` is refused.".to_owned()
        }
        ClaudeBashDenialReason::InvalidCd => {
            "a bare `cd`, or a `cd` with more than one argument, is refused.".to_owned()
        }
        ClaudeBashDenialReason::Git(git_reason) => claude_git_refusal_rule(git_reason),
        ClaudeBashDenialReason::DisallowedCommandArguments(head) => format!(
            "`{}` is allowed, but one of its arguments is refused.",
            claude_refusal_quote_text(head)
        ),
        ClaudeBashDenialReason::DisallowedCommand(head) => {
            let head = claude_refusal_quote_text(head);
            if CLAUDE_DIGEST_COMMANDS.contains(&head.as_str()) {
                claude_digest_refusal_rule(&head)
            } else {
                format!("`{head}` is not one of the read-only commands this delegation may run.")
            }
        }
    }
}

/// Formats the structured Git denial reason returned by the checker pass.
fn claude_git_refusal_rule(reason: &ClaudeGitDenialReason) -> String {
    match reason {
        ClaudeGitDenialReason::Help => "git help is refused: it starts a viewer.".to_owned(),
        ClaudeGitDenialReason::LeadingOption(name) => {
            let detail = match name.as_str() {
                "-C" | "--git-dir" | "--work-tree" | "--namespace" => {
                    "it points git at another repository"
                }
                "-c" | "--config-env" => "it sets git configuration on the command line",
                "--exec-path" => "it points git at another git program",
                "-p" | "--paginate" => "it starts a pager",
                _ => {
                    "only `--no-pager`, `-P` and `--no-optional-locks` may come before the \
                     subcommand"
                }
            };
            format!(
                "git's `{}` option is refused: {detail}. Run git in the workspace without it.",
                claude_refusal_quote_text(name)
            )
        }
        ClaudeGitDenialReason::MissingSubcommand => {
            "a git command without a subcommand is refused.".to_owned()
        }
        ClaudeGitDenialReason::RemoteNotListing => {
            "`git remote` is allowed only as a listing (`git remote` or `git remote -v`); \
             adding, removing or changing a remote is refused."
                .to_owned()
        }
        ClaudeGitDenialReason::BranchNotListing => {
            "`git branch` is allowed only as a listing, with options such as `-a`, `-r`, `-v`, \
             `--list` or `--show-current`; a branch name, or any option that changes a branch, \
             is refused."
                .to_owned()
        }
        ClaudeGitDenialReason::DisallowedSubcommandOption(subcommand) => format!(
            "`git {}` is allowed, but one of its options is refused (an output file, an external \
             diff or text conversion, a pager, or a value it cannot check).",
            claude_refusal_quote_text(subcommand)
        ),
        ClaudeGitDenialReason::DisallowedSubcommand(subcommand) => {
            let subcommand = claude_refusal_quote_text(subcommand);
            if matches!(subcommand.as_str(), "patch-id" | "hash-object") {
                claude_digest_refusal_rule(&format!("git {subcommand}"))
            } else {
                format!(
                    "`git {subcommand}` is not one of the read-only commands this delegation \
                     may run."
                )
            }
        }
    }
}

/// Digest programs a refusal names as such. None is on the read-only list;
/// naming the reason keeps a refused child from trying the next one.
const CLAUDE_DIGEST_COMMANDS: &[&str] = &[
    "b2sum",
    "cksum",
    "md5sum",
    "sha1sum",
    "sha224sum",
    "sha256sum",
    "sha384sum",
    "sha512sum",
    "shasum",
    "sum",
];

/// Why a digest program is refused, and what identifies an input instead.
fn claude_digest_refusal_rule(command: &str) -> String {
    format!(
        "`{command}` computes a digest, which this delegation may not run: an input is \
         identified by the host's source_id, not by a digest computed here."
    )
}
