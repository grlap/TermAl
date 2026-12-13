// Owns the tests that a `sed` command counts as a read only when every
// command of every script it carries is understood and can neither write a
// file, read another file nor run a program (claude/sed_script.rs), and when
// no option makes it edit in place or take its script from a file. Each
// spelling is judged on every path that reads a `sed` command: the Claude
// permission adapter, the strict checker, Kimi's read-only gate and
// `engram_command_reads_only`, the reading behind a writable session's
// carried checks. Does not own which other commands a read-only segment may
// run (claude.rs tests), where a quoted separator splits a line
// (read_only_quoted_separators.rs) or the refusal's wording
// (read_only_refusal_rules.rs).
use super::*;

const WORKSPACE: &str = "/work/repo";

/// The strict check every caller not proven to run bash uses.
fn strict_allows(command: &str) -> bool {
    claude_bash_command_is_read_only(command, WORKSPACE)
}

/// The read-only permission decision for a Bash `command` of a read-only
/// Claude child: whether it is allowed.
fn claude_allows(command: &str) -> bool {
    let action = classify_claude_control_request(
        &json!({"type":"control_request", "request_id":"sed",
            "request":{"subtype":"can_use_tool", "tool_name":"Bash",
                "input":{"command": command}}}),
        &mut ClaudeTurnState::default(),
        ClaudeApprovalMode::ReadOnlyAutoApprove,
        true,
        WORKSPACE,
        ClaudeHostAdmission {
            bash_tool_shell: ClaudeBashToolShell::ClaudeCodeDefault,
            ..ClaudeHostAdmission::default()
        },
    )
    .unwrap()
    .expect("the request reaches the host's gate");
    match action {
        ClaudeControlRequestAction::Respond(ClaudePermissionDecision::Allow { .. }) => true,
        ClaudeControlRequestAction::Respond(ClaudePermissionDecision::Deny { .. }) => false,
        _ => panic!("a read-only child's request is answered at once"),
    }
}

/// The read-only gate's decision for a Bash `command` of a read-only Kimi
/// child, from a complete streamed request: whether it is allowed.
fn kimi_allows(command: &str) -> bool {
    let summary = if command.chars().count() > 50 {
        format!(
            "Requesting approval to Running: {}\u{2026}",
            command.chars().take(40).collect::<String>()
        )
    } else {
        format!("Requesting approval to Running: {command}")
    };
    let params = json!({ "sessionId": "session_x", "options": [
            { "optionId": "approve_once", "name": "Approve once", "kind": "allow_once" },
            { "optionId": "reject", "name": "Reject", "kind": "reject_once" }],
        "toolCall": { "toolCallId": "b", "title": "Bash", "content": [
            { "type": "content", "content": { "type": "text", "text": summary } }] } });
    let observation = KimiToolCallObservation {
        title: Some("Bash".to_owned()),
        streamed_args: Some(json!({ "command": command }).to_string()),
        oversized: false,
        approved_args: None,
    };
    matches!(
        kimi_read_only_permission_decision(&params, Some(&observation), WORKSPACE, false, &|_| {
            true
        }),
        KimiReadOnlyDecision::Allow { .. }
    )
}

/// Whether a writable session that ran `command` only read.
fn carried_reads(command: &str) -> bool {
    engram_command_reads_only(command, WORKSPACE)
}

/// Refused by the three gates, and not a read for a carried check.
fn assert_refused_everywhere(command: &str) {
    assert!(!claude_allows(command), "claude: {command}");
    assert!(!strict_allows(command), "strict: {command}");
    assert!(!kimi_allows(command), "kimi: {command}");
    assert!(!carried_reads(command), "carried: {command}");
}

/// Allowed by the three gates, and a read for a carried check.
fn assert_allowed_everywhere(command: &str) {
    assert!(claude_allows(command), "claude: {command}");
    assert!(strict_allows(command), "strict: {command}");
    assert!(kimi_allows(command), "kimi: {command}");
    assert!(carried_reads(command), "carried: {command}");
}

/// Refused by the three gates.
fn assert_refused_by_the_gates(command: &str) {
    assert!(!claude_allows(command), "claude: {command}");
    assert!(!strict_allows(command), "strict: {command}");
    assert!(!kimi_allows(command), "kimi: {command}");
}

#[test]
fn a_sed_write_or_exec_is_refused_however_the_script_reaches_it() {
    for command in [
        // An address with another delimiter, then a write or an exec.
        r"sed -n '\%foo%w victim.txt' input.txt",
        r"sed -n '\%x%e touch y' f",
        // first~step, `$`, `!`, the I and M flags and the range forms each
        // used to end the check before the command letter.
        "sed -n '1~2w out' f",
        "sed -n '$!w out' f",
        "sed -n '/x/!w out' f",
        "sed -n '/x/Iw out' f",
        "sed -n '/x/Mw out' f",
        "sed -n '0,/x/w out' f",
        "sed -n '1,+2w out' f",
        "sed -n '1,~4w out' f",
        // A block opens a new command.
        "sed -n '/x/{w out' f",
        // The exec command, and the e and w flags of s.
        "sed '1e touch x' f",
        "sed 's/a/b/e' f",
        "sed 's/a/b/w out' f",
        // A delimiter inside brackets: where the regex ends differs by
        // implementation.
        "sed -n 's/[/]/x/w out' f",
        // Brackets one sed closes where another does not: the write is a
        // comment for the first and a flag of `s`, or a command, for the
        // second.
        "sed -n 's/[^^][]/]/#/w out' f",
        "sed -n 's/[[:alpha:][]/]/#/w out' f",
        "sed -n 'y/[/]/#/w out' f",
        // A label one sed ends at the `#` or the `}` and another runs on
        // past it: the write is a comment or text for the first and a
        // command for the second.
        "sed -n ':x# w out' f",
        "sed -n 'b x# w out' f",
        "sed -n ':x}a w out' f",
        "sed -n ':x}# w out' f",
        "sed -n 'b}# w out' f",
        // A character outside ASCII before a backslash: a sed that reads the
        // script in a two-byte locale ends the regex one section early.
        "sed 's,\u{81}\\,T,w out,' f",
        // The same after a backslash of its own.
        "sed 's,\\\u{81}\\,T,w out,' f",
        "sed -n '/\\\u{17c}/p' f",
        // A loop value that expands to nothing takes the script out of the
        // line, and the next word becomes the script.
        "for x in '' a; do sed $x 'w out' f; done",
        "for x in a \"\"; do sed $x '1e touch y' f; done",
        // A loop over a variable bash reads itself: the body's words are
        // split at the value, so the label ends there and `-i` is an option,
        // or `sed` is another program.
        "for IFS in x; do sed -n :a$IFS-i f; done",
        "for IFS in x; do sed -n 1p a${IFS}-i; done",
        "for PATH in a; do sed -n 1p f; done",
        "for LC_ALL in a; do sed -n 1p f; done",
        "for _ in a; do sed -n 1p f; done",
        // A stderr discard inside quotes is part of the script: with the
        // delimiter `2` this replacement ends at it and the write is a flag.
        "sed 's2a 2>/dev/null b2w out2' f",
        "sed \"s2a 2>/dev/null b2w out2\" f",
        "sed 's2a 2> /dev/null b2w out2' f",
        // Reading another file, and anything after a command.
        "sed 'r /etc/passwd' f",
        "sed -n 'p w' f",
    ] {
        assert_refused_everywhere(command);
    }
}

#[test]
fn a_sed_option_that_edits_or_hides_a_script_is_refused() {
    for command in [
        // A script given with --expression is read like any other.
        "sed -n --expression='1w out' f",
        "sed -n --expression '1w out' f",
        // An in-place edit inside a cluster, or abbreviated.
        "sed -ni 's/a/b/' f",
        "sed -si 's/a/b/' f",
        "sed -Ei 's/a/b/' f",
        "sed --in-pl 's/a/b/' f",
        // An in-place edit named after the operands.
        "sed 's/a/b/' f -i",
        // A script file, alone, in a cluster or abbreviated.
        "sed -nf script.sed f",
        "sed --fil=script.sed f",
        // An abbreviated --expression still carries a script.
        "sed --expr='1w out' f",
        "sed --e '1w out' f",
        // A sed that stops at the first operand runs it as the script and
        // reads a later `-e` and its argument as files, so the write behind
        // the operand is real there.
        "sed 'w victim.txt' -e p input.txt",
        "sed 'w victim.txt' --expression=p input.txt",
        // The value of an option is not taken for the script.
        "sed -l 5 'w out' f",
        "sed --line-length 5 'w out' f",
        // One sed takes the word after `-l` as a line length and another
        // takes none, so the script is a different word for each.
        "sed -l 'w out' p",
        "sed -l -ep 'w out' f",
        "sed -lep 'w out' f",
        "sed --line-length -ep 'w out' f",
        // The in-place edit of a sed that spells it `-I`.
        "sed -I.bak 's/a/b/' f",
        "sed -nI 's/a/b/' f",
        // An empty script is a word of the line: it does not stand in for
        // the script or the option named after it.
        "sed '' -e 'w out' f",
        "sed -e '' -e 'w out' f",
        "sed -e '' -i -e 's/a/b/' f",
    ] {
        assert_refused_everywhere(command);
    }
}

// Bash ends a word only at a space, a tab or a newline. A `--` split off the
// end of a file name at any other whitespace character is not a word bash
// runs, and would hide the in-place edit after it.
#[test]
fn a_sed_line_is_not_split_where_bash_does_not_end_a_word() {
    for command in [
        "sed -n 1p x\u{a0}-- -ni f",
        "sed -n 1p x\u{2003}-- --in-pl f",
        "sed -n 1p x\u{b}-- -ni f",
    ] {
        assert_refused_everywhere(command);
    }
}

#[test]
fn a_read_only_sed_is_still_allowed() {
    for command in [
        "sed -n '1,10p' f",
        "sed -n '1,10p' f 2>/dev/null",
        "for x in a b; do sed -n 1p $x 2>/dev/null; done",
        "sed 's/a/b/' f",
        "sed 's#a#b#g' f",
        "sed -n 's/a/b/ p' f",
        "sed -n '/^[a-z]/p' f",
        "sed -n '/[[:alpha:]]/p' f",
        "sed -n '/[^]a[:space:]]/p' f",
        "sed -n '$p' f",
        "sed -n '2~3p' f",
        "sed -n '/x/,/y/p' f",
        "sed '/x/d' f",
        "sed -ne '1p' f",
        "sed --quiet -e '1,3p' f",
        "sed -n '/x/!p' f",
        // More of the understood forms.
        "sed -n --expression='1,3p' f",
        "sed -E -n '/a+/Ip' f",
        "sed -n '/x/{p}' f",
        r"sed -n '\%a/b%p' f",
        "sed 'y/abc/xyz/' f",
        "sed '1i header' f",
        "sed -n '$=' f",
        "sed 5q f",
        // Blanks around a range comma, as sed allows.
        "sed -n '1, 10p' f",
        "sed -n '1 ,10p' f",
        "sed -n '/x/ , +2p' f",
        // An empty script, which bash passes on as a word of its own.
        "sed -e '' README.md",
        "sed '' README.md",
        "sed --expression \"\" README.md",
        "sed -e '' -e 1p README.md",
        // A branch to the end of the script.
        "sed -n '/x/b' f",
        // Text and a comment may hold any character.
        "sed '1i za\u{17c}\u{f3}\u{142}\u{107}' f",
    ] {
        assert_allowed_everywhere(command);
    }
}

// The gates read options from an exact list. A carried check is not a
// permission: an option spelling the gates refuse, but which cannot change a
// file, leaves a writable session's read a read.
#[test]
fn an_option_the_gates_refuse_does_not_make_a_carried_read_a_write() {
    for command in [
        "sed --expr=1p f",
        "sed -l 5 -n 1p f",
        "sed --line-length 5 -n l f",
        "sed --follow-symlinks -n 1p f",
    ] {
        assert_refused_by_the_gates(command);
        assert!(carried_reads(command), "carried: {command}");
    }
}

// After `--` every word is the script or a file, even one spelled like an
// option, and a word spelled like one is still judged as the script.
#[test]
fn a_sed_word_after_the_end_of_options_is_not_an_option() {
    for command in [
        "sed -n 1p -- -i",
        "sed -n -e 1p -- -f",
        "sed -n -- 1p --in-place",
    ] {
        assert_allowed_everywhere(command);
    }
    for command in ["sed -n -- -i f", "sed -- 'w out' -i", "sed -n 1p -i -- f"] {
        assert_refused_everywhere(command);
    }
}

#[test]
fn the_sed_script_reading_understands_every_command_or_refuses() {
    // Separators that end a command in a Bash line are read here as sed
    // reads them, inside one script.
    for script in [
        "",
        "1p;2p",
        ":a;N;ba",
        "/x/{p;d}",
        "s/a/b/2g;p",
        "# comment\np",
        "l 40",
        "1~3!d",
        "$!{h;d}",
        "x;G;s/\\n/ /",
        // Brackets every sed closes at the same character.
        "/[]a]/p",
        "s/[^^]/x/",
        "y/[a]/(b)/",
        // A label, and a branch with and without one, ended by a `;`, a
        // newline or the end of the script.
        ": a\nb a",
        "t",
        "b end ;p\n:end",
        // Text and a comment may hold any character.
        "1a \u{17c}\u{f3}\u{142}w",
        "# \u{17c}\u{f3}\u{142}w\np",
    ] {
        assert!(claude_sed_script_is_read_only(script), "{script}");
    }
    for script in [
        "1p;w out",
        "p;e date",
        "$!{h;w out\n}",
        // A \c escape could take the delimiter as its operand.
        r"s/a\c/x/",
        r"y/a\c/x/",
        r"/a\c/p",
        // Unterminated or unclosed forms.
        "/x",
        "s/a/b",
        "y/ab/x",
        "/[a/p",
        // A delimiter or a backslash inside brackets, a bad delimiter.
        "/[[:alpha:]/]/p",
        r"/[\]]/p",
        r"s\a\b\",
        // Brackets one sed closes where another does not.
        "s/[^^][]/]/#/",
        "/[[:alpha:][]/]/p",
        "y/[/]/#/",
        // A carriage return ends a comment for one sed and not for another,
        // and whitespace other than a space, a tab or a newline separates
        // commands for some only.
        "# comment\rw out",
        "1p\r",
        "\u{a0}p",
        "\u{b}p",
        // Unknown or write-capable letters, and a label that runs into a
        // command.
        "v",
        "1W out",
        "R f",
        "b x}w y",
        // A label followed by anything but a `;` or a newline: one sed ends
        // it there and another runs it on.
        ":x# w out",
        "b x# w out",
        ":x}a w out",
        ":x}# w out",
        "b}# w out",
        "t# w out",
        "/x/{p;b}",
        "b x p",
        ":",
        // A character outside ASCII in a regex, a replacement or a `y`
        // section.
        "s,\u{81}\\,T,w out,",
        "/\u{17c}/p",
        "s/a/\u{17c}/",
        "y/\u{105}/a/",
        // Text over several lines.
        "a one\ntwo",
        // An address without a command, and an empty step or second address.
        "1",
        "1~p",
        "1,p",
    ] {
        assert!(!claude_sed_script_is_read_only(script), "{script}");
    }
}
