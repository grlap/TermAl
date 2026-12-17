// Owns the tests that a read-only Claude child's refused request is told
// which rule it broke and what form is allowed, that the refusal never calls
// an acceptance evaluator a reviewer, and that the read-only command forms an
// evaluator needs to check a freeze fingerprint stay allowed. Does not own
// which commands the gate allows in general (claude.rs and
// claude_permission_boundary.rs tests), the evaluator's tracker access
// (evaluator_tool_access.rs) or the evaluator brief (acceptance_evaluation.rs).
// New file.
use super::delegation_support::test_app_state_with_delegation_codex_runtime;
use super::evaluator_tool_access::{delegation_child, tracker_project};
use super::*;

#[path = "read_only_git_inspection.rs"]
mod git_inspection;

const WORKSPACE: &str = "/work/repo";

/// The host's answer to one request of a read-only child: `Ok` when it is
/// allowed, the refusal's text otherwise.
fn read_only_answer(
    tool: &str,
    input: Value,
    approval_mode: ClaudeApprovalMode,
    delegation_child: bool,
    cwd: &str,
) -> std::result::Result<(), String> {
    let action = classify_claude_control_request(
        &json!({"type":"control_request", "request_id":"refusal-rules",
            "request":{"subtype":"can_use_tool", "tool_name":tool, "input":input}}),
        &mut ClaudeTurnState::default(),
        approval_mode,
        delegation_child,
        cwd,
        false,
    )
    .unwrap()
    .expect("the request reaches the host's gate");
    match action {
        ClaudeControlRequestAction::Respond(ClaudePermissionDecision::Allow { .. }) => Ok(()),
        ClaudeControlRequestAction::Respond(ClaudePermissionDecision::Deny { message, .. }) => {
            Err(message)
        }
        _ => panic!("a read-only child's request is answered at once"),
    }
}

fn bash_refusal(command: &str) -> String {
    read_only_answer(
        "Bash",
        json!({ "command": command }),
        ClaudeApprovalMode::ReadOnlyAutoApprove,
        true,
        WORKSPACE,
    )
    .expect_err(command)
}

/// Every refusal names the gate, never a reviewer, and says what is allowed.
fn assert_refusal_shape(refusal: &str, context: &str) {
    assert!(
        refusal.contains("this Claude delegation is read-only"),
        "{context}: {refusal}"
    );
    assert!(!refusal.contains("reviewer"), "{context}: {refusal}");
    assert!(refusal.contains(" Rule: "), "{context}: {refusal}");
    assert!(refusal.contains(" Allowed: "), "{context}: {refusal}");
}

/// The example commands a shell refusal offers: what it writes between
/// backticks after "for example", up to the end of that clause.
fn offered_commands(refusal: &str) -> Vec<&str> {
    let (_, examples) = refusal
        .split_once("for example ")
        .unwrap_or_else(|| panic!("{refusal}"));
    let clause = examples.split(';').next().unwrap();
    clause.split('`').skip(1).step_by(2).collect()
}

#[test]
fn a_refused_bash_request_names_the_rule_it_broke_and_the_allowed_form() {
    for (command, rule) in [
        // Chaining with `;` or a line break.
        ("git status; git log -1", "`;` and line breaks"),
        ("git status\ngit log -1", "`;` and line breaks"),
        // Redirection.
        ("git diff HEAD > change.patch", "redirection"),
        ("cat < notes.txt", "redirection"),
        // Substitution.
        ("echo $(whoami)", "command substitution"),
        ("echo `whoami`", "command substitution"),
        // A background job.
        ("git status & git log -1", "background `&`"),
        // Git pointed at another repository or configuration.
        ("git -C /work/other diff --stat", "git's `-C` option"),
        (
            "git --git-dir=/work/other/.git status",
            "git's `--git-dir` option",
        ),
        (
            "git --work-tree=/work/other status",
            "git's `--work-tree` option",
        ),
        ("git -c core.pager=less log -1", "git's `-c` option"),
        // A `cd` away from the workspace before git.
        (
            "cd /work/other && git status",
            "`cd` away from the workspace",
        ),
        // A command or git subcommand outside the read-only list.
        ("cargo test", "`cargo` is not one of the read-only commands"),
        (
            "git push",
            "`git push` is not one of the read-only commands",
        ),
        // A digest program: the refusal says why, so the next one is not tried.
        ("git diff HEAD | sha256sum", "`sha256sum` computes a digest"),
        ("md5sum Cargo.toml", "`md5sum` computes a digest"),
        (
            "git diff HEAD | git patch-id --stable",
            "`git patch-id` computes a digest",
        ),
        (
            "git hash-object Cargo.toml",
            "`git hash-object` computes a digest",
        ),
    ] {
        let refusal = bash_refusal(command);
        assert_refusal_shape(&refusal, command);
        assert!(refusal.contains(rule), "{command}: {refusal}");
        // The allowed form is the same for every Bash refusal: one command per
        // call in the workspace, or read-only commands joined with && or |.
        assert!(
            refusal.contains("one read-only command per call"),
            "{command}: {refusal}"
        );
        assert!(refusal.contains("`&&` or `|`"), "{command}: {refusal}");
        assert!(refusal.contains(WORKSPACE), "{command}: {refusal}");
    }
}

// `cmp` compares two files and writes only to stdout, so a read-only child can
// check that two files are identical without hashing them. Redirection and
// chaining stay refused around it, and `git hash-object` stays refused: it
// computes a digest, and it runs gitattributes clean filters.
#[test]
fn a_read_only_delegation_may_compare_two_files_with_cmp() {
    for command in [
        "cmp a b",
        "cmp -s a b",
        "cmp a b | cat",
        "cmp AGENTS.md CLAUDE.md",
    ] {
        read_only_answer(
            "Bash",
            json!({ "command": command }),
            ClaudeApprovalMode::ReadOnlyAutoApprove,
            true,
            WORKSPACE,
        )
        .unwrap_or_else(|refusal| panic!("{command} should be allowed: {refusal}"));
    }
    for (command, rule) in [
        ("cmp a b > f", "redirection"),
        ("cmp a b >> f", "redirection"),
        ("cmp a b; touch f", "`;` and line breaks"),
        ("git hash-object a", "`git hash-object` computes a digest"),
        (
            "git hash-object -w a",
            "`git hash-object` computes a digest",
        ),
        (
            "git diff | git hash-object --stdin",
            "`git hash-object` computes a digest",
        ),
    ] {
        let refusal = bash_refusal(command);
        assert_refusal_shape(&refusal, command);
        assert!(refusal.contains(rule), "{command}: {refusal}");
        assert!(
            !refusal.contains("`cmp` is not one"),
            "{command}: {refusal}"
        );
    }
}

// The rule named is the one the check applied first, on lines that break more
// than one rule or spell a command in a way the shell de-quotes.
#[test]
fn a_refusal_names_the_rule_the_check_applied_first_on_a_mixed_line() {
    for (command, rule) in [
        // The check vets every `cd` of a git line before any command.
        (
            "git -C /work/other status && cd /work/else",
            "`cd` away from the workspace",
        ),
        (
            "cargo test && cd /work/else && git status",
            "`cd` away from the workspace",
        ),
        ("ls * && cd /work/else && git status", "`cd` away"),
        ("cd && git status", "a bare `cd`"),
        // Quoted or escaped heads are read as the shell runs them.
        ("'git' -C /work/other status", "git's `-C` option"),
        ("g\\it -C /work/other status", "git's `-C` option"),
        (
            "'cd' /work/other && git status",
            "`cd` away from the workspace",
        ),
        // A read-only command does not take the blame for its neighbour.
        ("true && cargo test", "`cargo` is not one"),
        ("git status && cargo test", "`cargo` is not one"),
        ("git status 2>/dev/null && cargo test", "`cargo` is not one"),
        // An `&` inside a redirection is named as the redirection it is.
        ("git status 2>&1 | head", "including `2>&1`"),
        ("git log &> log.txt", "including `2>&1`"),
        // Characters refused even inside quotes say so.
        ("grep 'a;b' notes.txt", "even inside quotes"),
        ("git log --format='%h > %s'", "even inside quotes"),
        // Git help, git without a subcommand, and the listing-only subcommands.
        ("git --help", "git help is refused"),
        ("git log --help", "git help is refused"),
        ("git", "without a subcommand"),
        (
            "git remote add origin https://example.com/x.git",
            "only as a listing",
        ),
        ("git branch new-branch", "only as a listing"),
        (
            "git diff --output=change.patch",
            "`git diff` is allowed, but",
        ),
        // Shell syntax the check cannot read, and an empty command.
        ("ls *", "this shell syntax is refused"),
        ("git status &&  && git log", "an empty command"),
        // A loop whose body breaks a rule says how to find which.
        (
            "for d in a b; do git -C $d status; done",
            "run a body command alone",
        ),
    ] {
        let refusal = bash_refusal(command);
        assert_refusal_shape(&refusal, command);
        assert!(refusal.contains(rule), "{command}: {refusal}");
    }
}

// Each allowed git subcommand and option-checked command passes in its allowed
// form and names itself as "allowed, but" (or listing-only) when an option or
// argument is refused; git subcommands outside the allow-list are refused and
// named as disallowed.
#[test]
fn the_refusals_command_lists_match_what_the_checker_allows() {
    let git_forms = [
        (
            "diff",
            "git diff --stat",
            "git diff --output=out.patch",
            "`git diff` is allowed, but",
        ),
        (
            "log",
            "git log -1 --oneline",
            "git log --output=out.log",
            "`git log` is allowed, but",
        ),
        (
            "show",
            "git show --stat HEAD",
            "git show --ext-diff HEAD",
            "`git show` is allowed, but",
        ),
        (
            "blame",
            "git blame src/main.rs",
            "git blame --textconv src/main.rs",
            "`git blame` is allowed, but",
        ),
        (
            "describe",
            "git describe --tags",
            "git describe --output=out",
            "`git describe` is allowed, but",
        ),
        (
            "ls-files",
            "git ls-files",
            "git ls-files --output=out",
            "`git ls-files` is allowed, but",
        ),
        (
            "rev-parse",
            "git rev-parse HEAD",
            "git rev-parse --output=out HEAD",
            "`git rev-parse` is allowed, but",
        ),
        (
            "shortlog",
            "git shortlog -s",
            "git shortlog --output=out",
            "`git shortlog` is allowed, but",
        ),
        (
            "status",
            "git status --short",
            "git status --output=out",
            "`git status` is allowed, but",
        ),
        (
            "grep",
            "git grep -n refusal",
            "git grep -Ocat refusal",
            "`git grep` is allowed, but",
        ),
        (
            "remote",
            "git remote -v",
            "git remote add origin https://example.com/x.git",
            "only as a listing",
        ),
        (
            "branch",
            "git branch --show-current",
            "git branch new-branch",
            "only as a listing",
        ),
        (
            "cat-file",
            "git cat-file -t HEAD",
            "git cat-file --batch",
            "`git cat-file` is allowed, but",
        ),
        (
            "merge-base",
            "git merge-base HEAD main",
            "git merge-base --all --is-ancestor HEAD main",
            "`git merge-base` is allowed, but",
        ),
        (
            "ls-tree",
            "git ls-tree HEAD",
            "git ls-tree --output=out HEAD",
            "`git ls-tree` is allowed, but",
        ),
        (
            "rev-list",
            "git rev-list HEAD",
            "git rev-list --stdin HEAD",
            "`git rev-list` is allowed, but",
        ),
        (
            "show-ref",
            "git show-ref",
            "git show-ref --output=out",
            "`git show-ref` is allowed, but",
        ),
        (
            "for-each-ref",
            "git for-each-ref",
            "git for-each-ref --unknown",
            "`git for-each-ref` is allowed, but",
        ),
    ];
    for (_, allowed, denied, expected_rule) in git_forms {
        assert!(
            claude_bash_command_is_read_only(allowed, WORKSPACE),
            "{allowed}"
        );
        assert!(
            !claude_bash_command_is_read_only(denied, WORKSPACE),
            "{denied}"
        );
        let refusal = bash_refusal(denied);
        assert_refusal_shape(&refusal, denied);
        assert!(refusal.contains(expected_rule), "{denied}: {refusal}");
    }
    let review_root = env!("CARGO_MANIFEST_DIR");
    let engram_source = format!("engram source --root '{review_root}' --json");
    let option_checked = [
        ("date", "date +%Y", "date -s 2026-01-01"),
        ("rg", "rg -n refusal src", "rg --pre=cat refusal src"),
        ("find", "find src -name x.rs", "find src -delete"),
        (
            "sed",
            "sed -n 1p src/main.rs",
            "sed -i 's/a/b/' src/main.rs",
        ),
        ("engram", engram_source.as_str(), "engram work done w-1"),
    ];
    for (head, allowed, denied) in option_checked {
        assert!(
            claude_bash_command_is_read_only(allowed, review_root),
            "{allowed}"
        );
        assert!(
            !claude_bash_command_is_read_only(denied, review_root),
            "{denied}"
        );
        let refusal = read_only_answer(
            "Bash",
            json!({ "command": denied }),
            ClaudeApprovalMode::ReadOnlyAutoApprove,
            true,
            review_root,
        )
        .expect_err(denied);
        assert_refusal_shape(&refusal, denied);
        assert!(
            refusal.contains(&format!(
                "`{head}` is allowed, but one of its arguments is refused."
            )),
            "{denied}: {refusal}"
        );
    }
    for subcommand in [
        "add",
        "am",
        "apply",
        "bisect",
        "checkout",
        "cherry-pick",
        "clean",
        "clone",
        "commit",
        "config",
        "fetch",
        "gc",
        "init",
        "merge",
        "mv",
        "notes",
        "pull",
        "push",
        "rebase",
        "reflog",
        "reset",
        "restore",
        "revert",
        "rm",
        "stash",
        "submodule",
        "switch",
        "tag",
        "worktree",
    ] {
        let command = format!("git {subcommand}");
        assert!(
            !claude_bash_command_is_read_only(&command, WORKSPACE),
            "{command}"
        );
        let refusal = bash_refusal(&command);
        assert!(
            refusal.contains(&format!("`git {subcommand}` is not one")),
            "{command}: {refusal}"
        );
    }
}

// The refusal comes from the same pass that decides permission, so Bash-mode
// quoted-separator handling, stderr-discard stripping, and shell-mode
// differences report the exact rule that caused the denial.
#[test]
fn refusal_reason_matches_the_exact_checker_pass_for_bash_and_unproven_shells() {
    let refusal_for_shell = |command: &str, shell: ClaudeBashToolShell| -> String {
        let action = classify_claude_control_request(
            &json!({"type":"control_request", "request_id":"refusal-pass",
                "request":{"subtype":"can_use_tool", "tool_name":"Bash",
                    "input":{"command": command}}}),
            &mut ClaudeTurnState::default(),
            ClaudeApprovalMode::ReadOnlyAutoApprove,
            true,
            WORKSPACE,
            ClaudeHostAdmission {
                bash_tool_shell: shell,
                ..ClaudeHostAdmission::default()
            },
        )
        .unwrap()
        .expect("the request reaches the host's gate");
        match action {
            ClaudeControlRequestAction::Respond(ClaudePermissionDecision::Deny {
                message, ..
            }) => message,
            _ => panic!("expected denial for {command} ({shell:?}), got non-deny action"),
        }
    };

    // On ClaudeCodeDefault, `grep 'a|b' file` is kept intact as an allowed
    // pattern reader, so the real denial is `cargo test`, not unbalanced quotes.
    let bash_mode = refusal_for_shell(
        "grep 'a|b' file && cargo test",
        ClaudeBashToolShell::ClaudeCodeDefault,
    );
    assert_refusal_shape(&bash_mode, "bash-mode grep alternation + cargo");
    assert!(
        bash_mode.contains("`cargo` is not one of the read-only commands"),
        "{bash_mode}"
    );

    // On Unproven, the strict splitter breaks `'a|b'` at `|` before reaching
    // `cargo test`, so the refusal reports the shell-syntax rule it actually hit.
    let unproven_mode = refusal_for_shell(
        "grep 'a|b' file && cargo test",
        ClaudeBashToolShell::Unproven,
    );
    assert_refusal_shape(&unproven_mode, "unproven-mode grep alternation + cargo");
    assert!(
        unproven_mode.contains("this shell syntax is refused"),
        "{unproven_mode}"
    );

    // On ClaudeCodeDefault, a quoted separator outside a pattern reader names
    // the pattern-reader rule instead of blaming unbalanced quotes, while a
    // glob or refused git leading option on a pattern reader still names its
    // own rule.
    for command in [
        "cat 'a|b'",
        "sed -n '/a|b/p' f",
        r#"git log --format="%H|%s""#,
    ] {
        let refusal = refusal_for_shell(command, ClaudeBashToolShell::ClaudeCodeDefault);
        assert_refusal_shape(&refusal, command);
        assert!(
            refusal.contains("a quoted `|` or `&` is allowed only in"),
            "{command}: {refusal}"
        );
    }
    let glob_refusal =
        refusal_for_shell("git grep 'a|b' *", ClaudeBashToolShell::ClaudeCodeDefault);
    assert_refusal_shape(&glob_refusal, "git grep alternation with glob");
    assert!(
        glob_refusal.contains("this shell syntax is refused"),
        "{glob_refusal}"
    );
    let git_opt_refusal = refusal_for_shell(
        "git -C /work/other grep 'a|b'",
        ClaudeBashToolShell::ClaudeCodeDefault,
    );
    assert_refusal_shape(&git_opt_refusal, "git -C grep alternation");
    assert!(
        git_opt_refusal.contains("git's `-C` option"),
        "{git_opt_refusal}"
    );

    // A `2>/dev/null` that is not a standalone word fails stderr-discard
    // stripping and reports redirection directly rather than a generic fallback.
    for command in [r"echo x\2>/dev/null", "echo x 2>/dev/nullfoo"] {
        let refusal = refusal_for_shell(command, ClaudeBashToolShell::ClaudeCodeDefault);
        assert_refusal_shape(&refusal, command);
        assert!(
            refusal.contains("redirection is refused"),
            "{command}: {refusal}"
        );
        assert_eq!(
            claude_bash_command_read_only_check(command, WORKSPACE),
            Err(ClaudeBashDenialReason::Redirection),
            "{command}"
        );
    }

    // A quoted `2>&1` later on the line does not misclassify an earlier real
    // background `&` as an fd redirection.
    let bg_refusal = refusal_for_shell(
        r#"git status & echo "2>&1""#,
        ClaudeBashToolShell::ClaudeCodeDefault,
    );
    assert_refusal_shape(&bg_refusal, "real background ampersand before quoted 2>&1");
    assert!(
        bg_refusal.contains("a background `&` is refused"),
        "{bg_refusal}"
    );

    // Empty command vs empty segment and non-git invalid `cd` each report their
    // structured reason, and `claude_bash_command_is_read_only` wraps the check.
    for (command, expected_reason, expected_rule) in [
        (
            "",
            ClaudeBashDenialReason::EmptyCommand,
            "an empty command is refused",
        ),
        (
            "   ",
            ClaudeBashDenialReason::EmptyCommand,
            "an empty command is refused",
        ),
        (
            "''",
            ClaudeBashDenialReason::EmptyCommand,
            "an empty command is refused",
        ),
        (
            "git status &&  && git log",
            ClaudeBashDenialReason::EmptySegment,
            "an empty command between `&&`, `||` or `|` is refused",
        ),
        (
            "cd",
            ClaudeBashDenialReason::InvalidCd,
            "a bare `cd`, or a `cd` with more than one argument, is refused.",
        ),
        (
            "cd a b",
            ClaudeBashDenialReason::InvalidCd,
            "a bare `cd`, or a `cd` with more than one argument, is refused.",
        ),
    ] {
        assert_eq!(
            claude_bash_command_read_only_check(command, WORKSPACE),
            Err(expected_reason.clone()),
            "{command}"
        );
        assert!(!claude_bash_command_is_read_only(command, WORKSPACE));
        let refusal = bash_refusal(command);
        assert_eq!(
            refusal,
            read_only_claude_denial(&ClaudeReadOnlyToolDenial::Bash(expected_reason), WORKSPACE),
            "{command}"
        );
        assert_refusal_shape(&refusal, command);
        assert!(refusal.contains(expected_rule), "{command}: {refusal}");
    }
    assert_eq!(
        claude_bash_command_read_only_check("git status --short", WORKSPACE),
        Ok(())
    );
    assert!(claude_bash_command_is_read_only(
        "git status --short",
        WORKSPACE
    ));
}

// Text from the request comes back on one bounded line, with no control,
// separator or invisible format character in it.
#[test]
fn a_refusal_quotes_request_text_on_one_bounded_line() {
    let tool = format!(
        "Evil\u{7}\u{202E}\u{2028}\u{200B}\u{FEFF}Tool{}",
        "x".repeat(500)
    );
    let refusal = read_only_answer(
        &tool,
        json!({}),
        ClaudeApprovalMode::ReadOnlyAutoApprove,
        true,
        WORKSPACE,
    )
    .expect_err("an unknown tool is refused");
    assert_refusal_shape(&refusal, "unknown tool");
    for hidden in [
        '\u{7}', '\u{202E}', '\u{2028}', '\u{200B}', '\u{FEFF}', '\n',
    ] {
        assert!(!refusal.contains(hidden), "{hidden:?}: {refusal}");
    }
    assert!(refusal.contains("x…`"), "{refusal}");
    assert!(refusal.chars().count() < 600, "{refusal}");
    let command = format!("cargo{} test", "\u{202E}".repeat(3));
    let refusal = bash_refusal(&command);
    assert!(!refusal.contains('\u{202E}'), "{refusal}");
}

#[test]
fn a_refused_tool_request_names_the_rule_for_that_tool() {
    for (tool, input, rule) in [
        (
            "PowerShell",
            json!({"command":"git status"}),
            "the PowerShell tool is always refused",
        ),
        (
            "Write",
            json!({"file_path":"x", "content":"y"}),
            "may not write or edit files",
        ),
        (
            "Edit",
            json!({"file_path":"x", "old_string":"a", "new_string":"b"}),
            "may not write or edit files",
        ),
        (
            "Agent",
            json!({"prompt":"look"}),
            "`Agent` is not one of the tools",
        ),
        (
            "mcp__engram__show",
            json!({"work_ref":"w-task"}),
            "has no tracker access",
        ),
    ] {
        let refusal = read_only_answer(
            tool,
            input,
            ClaudeApprovalMode::ReadOnlyAutoApprove,
            true,
            WORKSPACE,
        )
        .expect_err(tool);
        assert_refusal_shape(&refusal, tool);
        assert!(refusal.contains(rule), "{tool}: {refusal}");
    }
}

// The gate is shared by reviewers and acceptance evaluators, so its refusal
// must not call an evaluator a reviewer, and the command forms its refusal
// offers an evaluator for inspecting the workspace must pass it.
#[test]
fn an_evaluator_child_is_refused_as_a_delegation_and_may_run_the_offered_forms() {
    let (state, _runtime_rx) =
        test_app_state_with_delegation_codex_runtime("evaluator-refusal-rules");
    let (project_id, root) = tracker_project(&state, "evaluator-refusal-rules-project");
    let parent = create_test_project_session(&state, Agent::Claude, &project_id, &root);
    let evaluator = delegation_child(
        &state,
        &parent,
        &project_id,
        &root,
        Agent::Claude,
        DelegationMode::Evaluator,
    );
    let (approval_mode, is_child) = state
        .claude_control_request_context(&evaluator)
        .expect("the evaluator's control context should resolve");
    assert_eq!(approval_mode, ClaudeApprovalMode::ReadOnlyAutoApprove);
    let cwd = root.to_string_lossy().into_owned();

    for (tool, input) in [
        (
            "Bash",
            json!({"command":"git -C /work/other diff --cached --stat"}),
        ),
        (
            "Bash",
            json!({"command":"git diff --cached --stat; git status"}),
        ),
        ("PowerShell", json!({"command":"git diff --cached --stat"})),
        ("mcp__engram__show", json!({"work_ref":"w-task"})),
    ] {
        let refusal =
            read_only_answer(tool, input.clone(), approval_mode, is_child, &cwd).expect_err(tool);
        assert_refusal_shape(&refusal, &format!("{tool} {input}"));
        if tool == "mcp__engram__show" {
            continue;
        }
        // What the refusal itself offers is allowed as written. The gate
        // allows no digest program, so none of it computes one.
        let offered = offered_commands(&refusal);
        assert!(!offered.is_empty(), "{refusal}");
        for command in offered {
            assert_eq!(
                read_only_answer(
                    "Bash",
                    json!({ "command": command }),
                    approval_mode,
                    is_child,
                    &cwd
                ),
                Ok(()),
                "{command}"
            );
        }
    }

    for command in [
        "git diff --cached --stat",
        "git diff HEAD --stat",
        "git diff HEAD --stat | tail -n 1",
        "git status --short && git log -1 --oneline",
    ] {
        assert_eq!(
            read_only_answer(
                "Bash",
                json!({ "command": command }),
                approval_mode,
                is_child,
                &cwd
            ),
            Ok(()),
            "{command}"
        );
    }
}
