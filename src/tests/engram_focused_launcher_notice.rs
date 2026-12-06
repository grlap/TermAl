// Owns focused-launcher feedback distinguishing non-test commands from
// unsupported test forms, including runtime-wrapper display. Does not own
// recognition or credit; reuses engram_focused_node_checks.rs's test context.
use super::*;

fn envelopes(launcher: &str) -> Vec<String> {
    vec![
        launcher.to_owned(),
        format!("pwsh -Command '{launcher}'"),
        format!("bash -lc '{launcher}'"),
        format!("cmd /c {launcher}"),
        format!("pushd \"{}\" && {launcher}", env!("CARGO_MANIFEST_DIR")),
        format!(
            "\"C:\\Program Files\\WindowsApps\\Microsoft.PowerShell_7.6.6.0_x64__8wekyb3d8bbwe\\pwsh.exe\" -Command '{launcher}'"
        ),
    ]
}

#[test]
fn focused_launcher_non_test_notices_distinguish_lint_prebuild_and_script_from_tests() {
    for inner in [
        "cargo clippy --all-targets --all-features -- -D warnings",
        "cargo test --bin termal --no-run",
        "node scripts/check-doc-links.mjs",
        "git diff --no-index --exit-code AGENTS.md CLAUDE.md",
    ] {
        let launcher = format!("node scripts/test-launcher.mjs focused -- {inner}");
        let expected = engram_unsupported_focused_line(&launcher).unwrap();
        assert!(expected.contains(inner), "{expected}");
        assert!(expected.contains(&launcher), "{expected}");
        assert!(
            expected.contains("not a recognized test runner"),
            "{expected}"
        );
        assert!(expected.contains("no Test record"), "{expected}");
        assert!(!expected.contains("Unsupported"), "{expected}");
        assert!(
            !expected.contains("supported test runner form"),
            "{expected}"
        );
        assert!(
            !expected.contains("no record"),
            "typed non-Test records remain possible"
        );
        for command in envelopes(&launcher) {
            assert!(engram_check_command(&command).is_none(), "{command}");
            assert_eq!(
                engram_unsupported_focused_line(&command),
                Some(expected.clone()),
                "{command}"
            );
            assert!(
                engram_check_command(&command).is_none(),
                "feedback never grants credit"
            );
        }
    }
}

#[test]
fn focused_launcher_unsupported_test_form_gets_distinct_unwrapped_guidance() {
    // Native Node runs tests, but this reporter is outside the admitted
    // foreground grammar. It must not be labelled as a non-test script.
    let launcher = "node scripts/test-launcher.mjs focused -- node --test --test-reporter=dot fixture.test.mjs";
    let expected = engram_unsupported_focused_line(launcher).unwrap();
    assert!(expected.contains("Unsupported"), "{expected}");
    assert!(
        expected.contains("supported test runner form"),
        "{expected}"
    );
    assert!(expected.contains("no Test record"), "{expected}");
    assert!(
        !expected.contains("not a recognized test runner"),
        "{expected}"
    );
    for command in envelopes(launcher) {
        assert!(engram_check_command(&command).is_none(), "{command}");
        assert_eq!(
            engram_unsupported_focused_line(&command),
            Some(expected.clone()),
            "{command}"
        );
        assert!(
            engram_check_command(&command).is_none(),
            "feedback never grants credit"
        );
    }
}

#[test]
fn detached_focused_notice_matches_the_worker_verification_kind() {
    let missing = engram_unsupported_focused_line(
        "node scripts/test-launcher.mjs focused --detach -- cargo test",
    )
    .unwrap();
    assert!(
        missing.contains("--notify SESSION") && !missing.contains("run summary"),
        "{missing}"
    );
    for (args, expected) in [
        ("-- cargo test", "run summary"),
        ("--input plain -- cargo test", "Plain input"),
        ("-- flutter test", "No Test record"),
        ("-- cargo build", "No Test record"),
        ("-- cargo test --no-run", "No Test record"),
    ] {
        let command =
            format!("node scripts/test-launcher.mjs focused --detach --notify coordinator {args}");
        let notice = engram_unsupported_focused_line(&command).unwrap();
        assert!(notice.contains(expected), "{notice}");
    }
}

#[test]
fn focused_launcher_notices_preserve_quoted_inner_arguments() {
    let launcher = "node scripts/test-launcher.mjs focused -- node \"scripts/check doc links.mjs\"";
    let notice = engram_unsupported_focused_line(launcher).unwrap();
    let escaped = format!("{launcher:?}");
    assert!(notice.contains(&escaped), "{notice}");
    for command in envelopes(launcher) {
        assert_eq!(
            engram_unsupported_focused_line(&command),
            Some(notice.clone()),
            "{command}"
        );
    }
}

#[test]
fn detached_focused_notice_recognizes_safe_posix_env_prefix_and_rejects_unsafe_ones() {
    let safe = "/bin/zsh -lc 'CARGO_TARGET_DIR=/tmp/cargo-target TMPDIR=/tmp/run-tmp node scripts/test-launcher.mjs focused --input commit --detach --notify coordinator -- cargo test --lib'";
    let notice = engram_unsupported_focused_line(safe)
        .expect("safe POSIX env-prefixed detached launch gets detached launch feedback");
    assert!(notice.contains("uses --detach"), "{notice}");
    assert!(notice.contains("run summary"), "{notice}");

    let escaped_space = "/bin/zsh -lc 'CARGO_TARGET_DIR=/tmp/my\\ target TMPDIR=/tmp/run\\ tmp node scripts/test-launcher.mjs focused --input commit --detach --notify coordinator -- cargo test --lib'";
    let escaped_notice = engram_unsupported_focused_line(escaped_space)
        .expect("escaped-space POSIX env-prefixed detached launch gets detached launch feedback");
    assert!(escaped_notice.contains("uses --detach"), "{escaped_notice}");
    assert!(escaped_notice.contains("run summary"), "{escaped_notice}");

    let raw_claude_bash = "TMPDIR=/tmp/work node scripts/test-launcher.mjs focused --input commit --detach --notify coordinator -- cargo test --lib";
    let raw_claude_notice =
        engram_unsupported_focused_line_in(raw_claude_bash, EngramShellDialect::Bash).expect(
            "Claude Bash provenance env-prefixed detached launch gets feedback on all OSes",
        );
    assert!(
        raw_claude_notice.contains("uses --detach") && raw_claude_notice.contains("run summary"),
        "{raw_claude_notice}"
    );
    assert!(
        engram_unsupported_focused_line_in(
            "CARGO_TARGET_DIR=$HOME/t node scripts/test-launcher.mjs focused --input commit --detach --notify coordinator -- cargo test --lib",
            EngramShellDialect::Bash,
        )
        .is_none(),
        "shell variable expansion in env prefix must match launch recognition refusal"
    );

    let plain = "/bin/zsh -lc 'CARGO_TARGET_DIR=/tmp/cargo-target node scripts/test-launcher.mjs focused --input plain --detach --notify coordinator -- cargo test --lib'";
    let plain_notice =
        engram_unsupported_focused_line(plain).expect("plain detached env-prefixed gets notice");
    assert!(plain_notice.contains("Plain input"), "{plain_notice}");

    for rejected in [
        "/bin/zsh -lc 'CARGO_TARGET_DIR=$HOME/t node scripts/test-launcher.mjs focused --input commit --detach --notify coordinator -- cargo test --lib'",
        "/bin/zsh -lc 'PATH=/tmp/evil node scripts/test-launcher.mjs focused --input commit --detach --notify coordinator -- cargo test --lib'",
        "/bin/zsh -lc 'NODE_OPTIONS=--require=/tmp/x.js node scripts/test-launcher.mjs focused --input commit --detach --notify coordinator -- cargo test --lib'",
        "pwsh -Command 'CARGO_TARGET_DIR=/tmp/t node scripts/test-launcher.mjs focused --input commit --detach --notify coordinator -- cargo test --lib'",
    ] {
        assert!(
            engram_unsupported_focused_line(rejected).is_none(),
            "unsafe or non-POSIX env prefix must stay outside direct launcher feedback: {rejected}"
        );
    }
}
