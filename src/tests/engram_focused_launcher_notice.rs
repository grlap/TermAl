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
    let detached_test = "node scripts/test-launcher.mjs focused --detach -- cargo test";
    let termal_missing =
        engram_unsupported_focused_line_with(detached_test, EngramShellDialect::Unknown, || {
            EngramFocusedLauncherKind::TermAl
        })
        .unwrap();
    assert!(
        termal_missing.contains("without a coordinator")
            && termal_missing.contains("The TermAl launcher requires --notify SESSION")
            && !termal_missing.contains("run summary"),
        "{termal_missing}"
    );

    let unknown_missing = engram_unsupported_focused_line(detached_test).unwrap();
    assert!(
        unknown_missing.contains("uses --detach without --notify")
            && unknown_missing.contains("startup receipt")
            && !unknown_missing.contains("--notify SESSION")
            && !unknown_missing.contains("Engram launcher")
            && !unknown_missing.contains("run summary"),
        "{unknown_missing}"
    );

    let engram_check = engram_unsupported_focused_line_with(
        "node scripts/test-launcher.mjs focused --input commit --detach --item fixture-work -- cargo check --all-targets --all-features",
        EngramShellDialect::Unknown,
        || EngramFocusedLauncherKind::Engram,
    )
    .unwrap();
    assert!(
        engram_check.contains("uses --detach without --notify")
            && engram_check.contains("Engram launcher")
            && engram_check.contains("native host test-run-wait")
            && engram_check.contains("startup receipt")
            && engram_check.contains("No Test record")
            && !engram_check.contains("--notify SESSION")
            && !engram_check.contains("without a coordinator"),
        "{engram_check}"
    );

    let engram_test = engram_unsupported_focused_line_with(
        "node scripts/test-launcher.mjs focused --input commit --detach -- cargo test",
        EngramShellDialect::Unknown,
        || EngramFocusedLauncherKind::Engram,
    )
    .unwrap();
    assert!(
        engram_test.contains("Engram launcher")
            && engram_test.contains("native host test-run-wait")
            && engram_test.contains("run summary")
            && !engram_test.contains("--notify SESSION"),
        "{engram_test}"
    );

    let engram_plain = engram_unsupported_focused_line_with(
        "node scripts/test-launcher.mjs focused --input plain --detach -- cargo test",
        EngramShellDialect::Unknown,
        || EngramFocusedLauncherKind::Engram,
    )
    .unwrap();
    assert!(
        engram_plain.contains("startup receipt")
            && engram_plain.contains("Plain input")
            && !engram_plain.contains("--notify SESSION")
            && !engram_plain.contains("native host test-run-wait"),
        "{engram_plain}"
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

#[test]
fn detached_focused_launcher_guidance_follows_checkout_project_through_runtime_entrypoint() {
    let _placement = TestTempRootDirectoryScope::repository_local();
    let turn = EOCheckedTurn::start("detached-launcher-guidance", true);
    let temp_parent = turn.root.parent().expect("fixture root has parent");

    let engram_dir = temp_parent.join("engram-checkout");
    let engram_worktree_dir = temp_parent.join("engram-worktree");
    let termal_dir = temp_parent.join("termal-checkout");
    let missing_dir = temp_parent.join("missing-project-declaration");
    for dir in [&engram_dir, &engram_worktree_dir, &termal_dir, &missing_dir] {
        fs::create_dir_all(dir).unwrap();
    }
    let write_launcher_script = |dir: &FsPath| {
        fs::create_dir_all(dir.join("scripts")).unwrap();
        fs::write(
            dir.join("scripts").join("test-launcher.mjs"),
            "// fixture\n",
        )
        .unwrap();
    };
    let write_launcher_fixture = |dir: &FsPath, project_id: &str| {
        fs::write(dir.join(".engram-project"), format!("{project_id}\n")).unwrap();
        write_launcher_script(dir);
    };
    write_launcher_fixture(&engram_dir, "github.com/grlap/Engram");
    write_launcher_fixture(&engram_worktree_dir, "github.com/grlap/Engram");
    write_launcher_fixture(&termal_dir, "github.com/grlap/TermAl");
    // Give the missing-declaration fixture a valid launcher so the test isolates
    // the absent `.engram-project` refusal rather than failing on launcher presence.
    write_launcher_script(&missing_dir);

    let mut recorder = turn.recorder();
    let observe = |recorder: &mut SessionRecorder,
                   key: &str,
                   command: &str,
                   cwd: Option<&str>,
                   late_description: bool|
     -> String {
        turn.record_mut(|record| {
            record.engram.pending_source_root_line.take();
        });
        let started = if late_description {
            "node ordinary.mjs"
        } else {
            command
        };
        recorder
            .command_started_in(key, started, Some(started), cwd)
            .unwrap();
        if late_description {
            assert!(
                turn.record(|record| record.engram.pending_source_root_line.is_none()),
                "placeholder start should wait for late description: {key}"
            );
            recorder
                .command_described(key, Some(command), None)
                .unwrap();
        }
        let line = turn
            .record(|record| record.engram.pending_source_root_line.clone())
            .unwrap_or_else(|| panic!("expected detached launcher guidance for {key}"));
        assert!(
            turn.record(|record| record.engram.active_turn_checks.is_empty()),
            "detached launcher feedback must never admit a turn check: {key}"
        );
        recorder
            .command_completed_with_exit(
                key,
                command,
                "",
                CommandStatus::Success,
                EngramCommandExit::Code(0),
            )
            .unwrap();
        line
    };

    let engram_check_cmd = "node scripts/test-launcher.mjs focused --input commit --detach --item fixture-work -- cargo check --all-targets --all-features";
    let engram_test_cmd =
        "node scripts/test-launcher.mjs focused --input commit --detach -- cargo test";
    let engram_plain_cmd =
        "node scripts/test-launcher.mjs focused --input plain --detach -- cargo test";
    let termal_notify_cmd = "node scripts/test-launcher.mjs focused --input commit --detach --notify coordinator -- cargo test";

    // 1. Engram checkout via cwd (start path) and late command_described path.
    let engram_check_notice = observe(
        &mut recorder,
        "engram-check-start",
        engram_check_cmd,
        Some(&engram_dir.to_string_lossy()),
        false,
    );
    assert!(
        engram_check_notice.contains("Engram launcher")
            && engram_check_notice.contains("native host test-run-wait")
            && engram_check_notice.contains("No Test record")
            && !engram_check_notice.contains("--notify SESSION"),
        "{engram_check_notice}"
    );

    let engram_test_late_notice = observe(
        &mut recorder,
        "engram-test-described",
        engram_test_cmd,
        Some(&engram_dir.to_string_lossy()),
        true,
    );
    assert!(
        engram_test_late_notice.contains("Engram launcher")
            && engram_test_late_notice.contains("native host test-run-wait")
            && engram_test_late_notice.contains("run summary")
            && !engram_test_late_notice.contains("--notify SESSION"),
        "{engram_test_late_notice}"
    );

    // 2. Engram checkout via one-call pushd overrides an unrecognized session workdir
    //    when the fixture checkout path is representable by the one-call grammar.
    let pushd_engram_cmd = format!("pushd \"{}\" && {engram_check_cmd}", engram_dir.display());
    if engram_one_call_prefix(&pushd_engram_cmd).is_some() {
        let pushd_engram_notice = observe(
            &mut recorder,
            "engram-pushd",
            &pushd_engram_cmd,
            None,
            false,
        );
        assert!(
            pushd_engram_notice.contains("Engram launcher")
                && pushd_engram_notice.contains("native host test-run-wait")
                && pushd_engram_notice.contains("No Test record")
                && !pushd_engram_notice.contains("--notify SESSION")
                && !pushd_engram_notice.contains("pushd"),
            "{pushd_engram_notice}"
        );
    }

    // 3. Engram detached plain input never claims native host test-run-wait.
    let engram_plain_notice = observe(
        &mut recorder,
        "engram-plain",
        engram_plain_cmd,
        Some(&engram_dir.to_string_lossy()),
        false,
    );
    assert!(
        engram_plain_notice.contains("startup receipt")
            && engram_plain_notice.contains("Plain input")
            && !engram_plain_notice.contains("--notify SESSION")
            && !engram_plain_notice.contains("native host test-run-wait"),
        "{engram_plain_notice}"
    );

    // 4. TermAl checkout preserves its --notify SESSION requirement and existing --notify notice.
    let termal_missing_notice = observe(
        &mut recorder,
        "termal-missing-notify",
        engram_test_cmd,
        Some(&termal_dir.to_string_lossy()),
        false,
    );
    assert!(
        termal_missing_notice.contains("without a coordinator")
            && termal_missing_notice.contains("The TermAl launcher requires --notify SESSION"),
        "{termal_missing_notice}"
    );

    let pushd_termal_cmd = format!("pushd \"{}\" && {engram_test_cmd}", termal_dir.display());
    if engram_one_call_prefix(&pushd_termal_cmd).is_some() {
        let pushd_termal_notice =
            observe(&mut recorder, "termal-pushd", &pushd_termal_cmd, None, true);
        assert!(
            pushd_termal_notice.contains("The TermAl launcher requires --notify SESSION")
                && !pushd_termal_notice.contains("pushd"),
            "{pushd_termal_notice}"
        );
    }

    let termal_notify_notice = observe(
        &mut recorder,
        "termal-with-notify",
        termal_notify_cmd,
        Some(&termal_dir.to_string_lossy()),
        false,
    );
    assert!(
        termal_notify_notice.contains("uses --detach. The worker runs separately.")
            && termal_notify_notice.contains("run summary"),
        "{termal_notify_notice}"
    );

    // 5. Unrecognized .engram-project (turn.root) and missing .engram-project (nested under
    //    TermAl's repository-local temp root) both emit neutral receipt guidance without
    //    guessing --notify or walking up to the enclosing TermAl repository.
    let unrecognized_notice = observe(
        &mut recorder,
        "unrecognized-root",
        engram_test_cmd,
        None,
        false,
    );
    assert!(
        unrecognized_notice.contains("uses --detach without --notify")
            && unrecognized_notice.contains("startup receipt")
            && !unrecognized_notice.contains("--notify SESSION")
            && !unrecognized_notice.contains("Engram launcher"),
        "{unrecognized_notice}"
    );

    let missing_declaration_notice = observe(
        &mut recorder,
        "missing-declaration",
        engram_test_cmd,
        Some(&missing_dir.to_string_lossy()),
        false,
    );
    assert_eq!(missing_declaration_notice, unrecognized_notice);

    // 6. Agreeing vs disagreeing or lost candidate shell directories.
    assert_eq!(
        engram_focused_launcher_kind_for_command(
            engram_test_cmd,
            &engram_dir,
            Some(&[
                None,
                Some(engram_worktree_dir.to_string_lossy().into_owned())
            ]),
        ),
        EngramFocusedLauncherKind::Engram,
    );
    assert_eq!(
        engram_focused_launcher_kind_for_command(
            engram_test_cmd,
            &termal_dir,
            Some(&[None, Some(engram_dir.to_string_lossy().into_owned())]),
        ),
        EngramFocusedLauncherKind::Unknown,
    );
    assert_eq!(
        engram_focused_launcher_kind_for_command(engram_test_cmd, &termal_dir, None),
        EngramFocusedLauncherKind::Unknown,
    );
    assert_eq!(
        engram_focused_launcher_kind_for_command(engram_test_cmd, FsPath::new("."), Some(&[None])),
        EngramFocusedLauncherKind::Unknown,
    );
    assert_eq!(
        engram_focused_launcher_kind_for_command(
            engram_test_cmd,
            FsPath::new(""),
            Some(&[Some(".".to_owned())]),
        ),
        EngramFocusedLauncherKind::Unknown,
    );
    // Relative or network session workdirs always fail closed, even when an
    // absolute local cwd or one-call pushd points at a known Engram checkout.
    for bad_workdir in [
        FsPath::new("."),
        FsPath::new(""),
        FsPath::new(r"\\server\share\repo"),
        FsPath::new("//server/share/repo"),
    ] {
        assert_eq!(
            engram_focused_launcher_kind_for_command(
                engram_test_cmd,
                bad_workdir,
                Some(&[Some(engram_dir.to_string_lossy().into_owned())]),
            ),
            EngramFocusedLauncherKind::Unknown,
            "bad workdir must not classify absolute cwd: {}",
            bad_workdir.display()
        );
        assert_eq!(
            engram_focused_launcher_kind_for_command(&pushd_engram_cmd, bad_workdir, Some(&[None])),
            EngramFocusedLauncherKind::Unknown,
            "bad workdir must not classify pushd target: {}",
            bad_workdir.display()
        );
    }
    for network_cwd in [r"\\server\share\repo", "//server/share/repo"] {
        assert_eq!(
            engram_focused_launcher_kind_for_command(
                engram_test_cmd,
                &engram_dir,
                Some(&[Some(network_cwd.to_owned())]),
            ),
            EngramFocusedLauncherKind::Unknown,
            "network cwd must fail closed: {network_cwd}"
        );
    }

    // Empty and oversized (> 4096 bytes) .engram-project declarations fail closed.
    // Start from known-good launcher fixtures and replace only `.engram-project`
    // so each case isolates the declaration check itself.
    let empty_decl_dir = temp_parent.join("empty-project-declaration");
    let oversized_decl_dir = temp_parent.join("oversized-project-declaration");
    fs::create_dir_all(&empty_decl_dir).unwrap();
    fs::create_dir_all(&oversized_decl_dir).unwrap();
    write_launcher_script(&empty_decl_dir);
    write_launcher_script(&oversized_decl_dir);
    fs::write(empty_decl_dir.join(".engram-project"), "").unwrap();
    let mut oversized = "github.com/grlap/Engram\n".to_owned();
    oversized.push_str(&" ".repeat(4097 - oversized.len()));
    assert_eq!(oversized.len(), 4097);
    fs::write(oversized_decl_dir.join(".engram-project"), &oversized).unwrap();
    assert_eq!(
        engram_focused_launcher_kind_for_command(engram_test_cmd, &empty_decl_dir, Some(&[None])),
        EngramFocusedLauncherKind::Unknown,
    );
    assert_eq!(
        engram_focused_launcher_kind_for_command(
            engram_test_cmd,
            &oversized_decl_dir,
            Some(&[None]),
        ),
        EngramFocusedLauncherKind::Unknown,
    );

    // Best-effort symlink checks (runs on POSIX and Windows when symlink privilege is present).
    let symlink_decl_dir = temp_parent.join("symlink-project-declaration");
    fs::create_dir_all(&symlink_decl_dir).unwrap();
    write_launcher_script(&symlink_decl_dir);
    #[cfg(unix)]
    let decl_symlink = std::os::unix::fs::symlink(
        engram_dir.join(".engram-project"),
        symlink_decl_dir.join(".engram-project"),
    );
    #[cfg(windows)]
    let decl_symlink = std::os::windows::fs::symlink_file(
        engram_dir.join(".engram-project"),
        symlink_decl_dir.join(".engram-project"),
    );
    if decl_symlink.is_ok() {
        assert_eq!(
            engram_focused_launcher_kind_for_command(
                engram_test_cmd,
                &symlink_decl_dir,
                Some(&[None]),
            ),
            EngramFocusedLauncherKind::Unknown,
            "symlinked .engram-project must fail closed"
        );
    }

    // Missing or non-file scripts/test-launcher.mjs fails closed even with a known declaration.
    let missing_launcher_dir = temp_parent.join("engram-missing-launcher");
    fs::create_dir_all(&missing_launcher_dir).unwrap();
    fs::write(
        missing_launcher_dir.join(".engram-project"),
        "github.com/grlap/Engram\n",
    )
    .unwrap();
    assert_eq!(
        engram_focused_launcher_kind_for_command(
            engram_test_cmd,
            &missing_launcher_dir,
            Some(&[None]),
        ),
        EngramFocusedLauncherKind::Unknown,
        "missing scripts/test-launcher.mjs must fail closed"
    );

    let dir_launcher_dir = temp_parent.join("engram-dir-launcher");
    fs::create_dir_all(dir_launcher_dir.join("scripts").join("test-launcher.mjs")).unwrap();
    fs::write(
        dir_launcher_dir.join(".engram-project"),
        "github.com/grlap/Engram\n",
    )
    .unwrap();
    assert_eq!(
        engram_focused_launcher_kind_for_command(engram_test_cmd, &dir_launcher_dir, Some(&[None])),
        EngramFocusedLauncherKind::Unknown,
        "directory at scripts/test-launcher.mjs must fail closed"
    );

    // On Unix, a Windows UNC spelling is relative unless rejected before joining.
    #[cfg(unix)]
    {
        let unc_literal = engram_dir.join(r"\\server\share\repo");
        fs::create_dir_all(&unc_literal).unwrap();
        write_launcher_fixture(&unc_literal, "github.com/grlap/Engram");
        assert_eq!(
            engram_focused_launcher_kind_for_command(
                engram_test_cmd,
                &engram_dir,
                Some(&[Some(r"\\server\share\repo".to_owned())]),
            ),
            EngramFocusedLauncherKind::Unknown,
            "raw UNC cwd must be rejected before joining to local workdir on Unix"
        );
    }

    let symlink_launcher_dir = temp_parent.join("symlink-launcher-checkout");
    fs::create_dir_all(symlink_launcher_dir.join("scripts")).unwrap();
    fs::write(
        symlink_launcher_dir.join(".engram-project"),
        "github.com/grlap/Engram\n",
    )
    .unwrap();
    #[cfg(unix)]
    let launcher_symlink = std::os::unix::fs::symlink(
        termal_dir.join("scripts").join("test-launcher.mjs"),
        symlink_launcher_dir
            .join("scripts")
            .join("test-launcher.mjs"),
    );
    #[cfg(windows)]
    let launcher_symlink = std::os::windows::fs::symlink_file(
        termal_dir.join("scripts").join("test-launcher.mjs"),
        symlink_launcher_dir
            .join("scripts")
            .join("test-launcher.mjs"),
    );
    if launcher_symlink.is_ok() {
        assert_eq!(
            engram_focused_launcher_kind_for_command(
                engram_test_cmd,
                &symlink_launcher_dir,
                Some(&[None]),
            ),
            EngramFocusedLauncherKind::Unknown,
            "launcher script symlinked to another checkout must fail closed"
        );
    }

    let symlink_scripts_dir = temp_parent.join("symlink-scripts-checkout");
    fs::create_dir_all(&symlink_scripts_dir).unwrap();
    fs::write(
        symlink_scripts_dir.join(".engram-project"),
        "github.com/grlap/Engram\n",
    )
    .unwrap();
    #[cfg(unix)]
    let scripts_dir_symlink = std::os::unix::fs::symlink(
        termal_dir.join("scripts"),
        symlink_scripts_dir.join("scripts"),
    );
    #[cfg(windows)]
    let scripts_dir_symlink = std::os::windows::fs::symlink_dir(
        termal_dir.join("scripts"),
        symlink_scripts_dir.join("scripts"),
    );
    if scripts_dir_symlink.is_ok() {
        assert_eq!(
            engram_focused_launcher_kind_for_command(
                engram_test_cmd,
                &symlink_scripts_dir,
                Some(&[None]),
            ),
            EngramFocusedLauncherKind::Unknown,
            "scripts directory symlinked to another checkout must fail closed"
        );
    }

    let in_repo_symlink_dir = temp_parent.join("in-repo-symlink-checkout");
    fs::create_dir_all(in_repo_symlink_dir.join("scripts")).unwrap();
    fs::write(
        in_repo_symlink_dir.join(".engram-project"),
        "github.com/grlap/Engram\n",
    )
    .unwrap();
    fs::write(
        in_repo_symlink_dir
            .join("scripts")
            .join("real-launcher.mjs"),
        "// fixture\n",
    )
    .unwrap();
    #[cfg(unix)]
    let in_repo_symlink = std::os::unix::fs::symlink(
        in_repo_symlink_dir
            .join("scripts")
            .join("real-launcher.mjs"),
        in_repo_symlink_dir
            .join("scripts")
            .join("test-launcher.mjs"),
    );
    #[cfg(windows)]
    let in_repo_symlink = std::os::windows::fs::symlink_file(
        in_repo_symlink_dir
            .join("scripts")
            .join("real-launcher.mjs"),
        in_repo_symlink_dir
            .join("scripts")
            .join("test-launcher.mjs"),
    );
    if in_repo_symlink.is_ok() {
        assert_eq!(
            engram_focused_launcher_kind_for_command(
                engram_test_cmd,
                &in_repo_symlink_dir,
                Some(&[None]),
            ),
            EngramFocusedLauncherKind::Unknown,
            "symlinked launcher script must fail closed to neutral guidance even inside checkout"
        );
    }

    // A shell cd from the unrecognized workdir into TermAl leaves two disagreeing
    // candidate directories when the runtime reports no cwd; stay neutral rather than guessing.
    let cd_termal = format!("cd \"{}\"", termal_dir.display());
    recorder
        .command_started_in("shell-cd", &cd_termal, Some(&cd_termal), None)
        .unwrap();
    recorder
        .command_completed_with_exit(
            "shell-cd",
            &cd_termal,
            "",
            CommandStatus::Success,
            EngramCommandExit::Code(0),
        )
        .unwrap();
    let ambiguous_shell_notice = observe(
        &mut recorder,
        "ambiguous-shell",
        engram_test_cmd,
        None,
        false,
    );
    assert_eq!(ambiguous_shell_notice, unrecognized_notice);

    // 7. Late ACP cwd updates replace a stale pre-cwd TermAl --notify SESSION notice
    //    (command + cwd description, cwd-only description, repeated start with cwd, and
    //    placeholder -> command-only -> cwd-only sequence) while preserving dedup afterward.
    let late_cwd_turn = EOCheckedTurn::start("detached-late-cwd", true);
    write_launcher_fixture(&late_cwd_turn.root, "github.com/grlap/TermAl");
    let engram_cwd = engram_dir.to_string_lossy().into_owned();
    let termal_cwd = termal_dir.to_string_lossy().into_owned();
    let mut late_recorder = late_cwd_turn.recorder();

    // Case A: start without cwd (TermAl workdir), then command_described with command + Engram cwd.
    late_cwd_turn.record_mut(|record| {
        record.engram.pending_source_root_line.take();
    });
    late_recorder
        .command_started_in(
            "late-cmd-and-cwd",
            engram_check_cmd,
            Some(engram_check_cmd),
            None,
        )
        .unwrap();
    let initial = late_cwd_turn
        .record(|record| record.engram.pending_source_root_line.clone())
        .unwrap();
    assert!(
        initial.contains("The TermAl launcher requires --notify SESSION"),
        "{initial}"
    );
    late_recorder
        .command_described(
            "late-cmd-and-cwd",
            Some(engram_check_cmd),
            Some(&engram_cwd),
        )
        .unwrap();
    let revised = late_cwd_turn
        .record(|record| record.engram.pending_source_root_line.clone())
        .unwrap();
    assert!(
        revised.contains("Engram launcher")
            && revised.contains("native host test-run-wait")
            && !revised.contains("--notify SESSION"),
        "{revised}"
    );
    late_cwd_turn.record_mut(|record| {
        record.engram.pending_source_root_line.take();
    });
    late_recorder
        .command_described(
            "late-cmd-and-cwd",
            Some(engram_check_cmd),
            Some(&engram_cwd),
        )
        .unwrap();
    assert!(
        late_cwd_turn.record(|record| record.engram.pending_source_root_line.is_none()),
        "duplicate description after authoritative cwd must stay deduplicated"
    );
    late_recorder
        .command_completed_with_exit(
            "late-cmd-and-cwd",
            engram_check_cmd,
            "",
            CommandStatus::Success,
            EngramCommandExit::Code(0),
        )
        .unwrap();

    // Case B: start without cwd, then cwd-only command_described (ran = None).
    late_cwd_turn.record_mut(|record| {
        record.engram.pending_source_root_line.take();
    });
    late_recorder
        .command_started_in(
            "late-cwd-only",
            engram_check_cmd,
            Some(engram_check_cmd),
            None,
        )
        .unwrap();
    assert!(
        late_cwd_turn
            .record(|record| record.engram.pending_source_root_line.clone())
            .unwrap()
            .contains("--notify SESSION")
    );
    late_recorder
        .command_described("late-cwd-only", None, Some(&engram_cwd))
        .unwrap();
    let revised_cwd_only = late_cwd_turn
        .record(|record| record.engram.pending_source_root_line.clone())
        .unwrap();
    assert!(
        revised_cwd_only.contains("Engram launcher")
            && revised_cwd_only.contains("native host test-run-wait")
            && !revised_cwd_only.contains("--notify SESSION"),
        "{revised_cwd_only}"
    );
    late_recorder
        .command_completed_with_exit(
            "late-cwd-only",
            engram_check_cmd,
            "",
            CommandStatus::Success,
            EngramCommandExit::Code(0),
        )
        .unwrap();

    // Case C: repeated command_started_in supplying late Engram cwd.
    late_cwd_turn.record_mut(|record| {
        record.engram.pending_source_root_line.take();
    });
    late_recorder
        .command_started_in(
            "late-repeat-start",
            engram_check_cmd,
            Some(engram_check_cmd),
            None,
        )
        .unwrap();
    assert!(
        late_cwd_turn
            .record(|record| record.engram.pending_source_root_line.clone())
            .unwrap()
            .contains("--notify SESSION")
    );
    late_recorder
        .command_started_in(
            "late-repeat-start",
            engram_check_cmd,
            Some(engram_check_cmd),
            Some(&engram_cwd),
        )
        .unwrap();
    let revised_repeat = late_cwd_turn
        .record(|record| record.engram.pending_source_root_line.clone())
        .unwrap();
    assert!(
        revised_repeat.contains("Engram launcher")
            && revised_repeat.contains("native host test-run-wait")
            && !revised_repeat.contains("--notify SESSION"),
        "{revised_repeat}"
    );
    late_recorder
        .command_completed_with_exit(
            "late-repeat-start",
            engram_check_cmd,
            "",
            CommandStatus::Success,
            EngramCommandExit::Code(0),
        )
        .unwrap();

    // Case D: placeholder start without cwd -> command-only described without cwd -> cwd-only described.
    late_cwd_turn.record_mut(|record| {
        record.engram.pending_source_root_line.take();
    });
    late_recorder
        .command_started_in(
            "late-three-step",
            "node ordinary.mjs",
            Some("node ordinary.mjs"),
            None,
        )
        .unwrap();
    late_recorder
        .command_described("late-three-step", Some(engram_check_cmd), None)
        .unwrap();
    assert!(
        late_cwd_turn
            .record(|record| record.engram.pending_source_root_line.clone())
            .unwrap()
            .contains("--notify SESSION")
    );
    late_recorder
        .command_described("late-three-step", None, Some(&engram_cwd))
        .unwrap();
    let revised_three_step = late_cwd_turn
        .record(|record| record.engram.pending_source_root_line.clone())
        .unwrap();
    assert!(
        revised_three_step.contains("Engram launcher")
            && revised_three_step.contains("native host test-run-wait")
            && !revised_three_step.contains("--notify SESSION"),
        "{revised_three_step}"
    );
    late_recorder
        .command_completed_with_exit(
            "late-three-step",
            engram_check_cmd,
            "",
            CommandStatus::Success,
            EngramCommandExit::Code(0),
        )
        .unwrap();

    // Case E: command-only correction (commit -> plain) via command_described followed by
    // cwd-only description uses the corrected plain command, never claiming host test-run-wait.
    late_cwd_turn.record_mut(|record| {
        record.engram.pending_source_root_line.take();
    });
    late_recorder
        .command_started_in(
            "late-correct-described",
            engram_test_cmd,
            Some(engram_test_cmd),
            None,
        )
        .unwrap();
    late_recorder
        .command_described("late-correct-described", Some(engram_plain_cmd), None)
        .unwrap();
    late_recorder
        .command_described("late-correct-described", None, Some(&engram_cwd))
        .unwrap();
    let revised_plain_described = late_cwd_turn
        .record(|record| record.engram.pending_source_root_line.clone())
        .unwrap();
    assert!(
        revised_plain_described.contains("Plain input")
            && revised_plain_described.contains("startup receipt")
            && !revised_plain_described.contains("native host test-run-wait")
            && !revised_plain_described.contains("--notify SESSION"),
        "{revised_plain_described}"
    );
    late_recorder
        .command_completed_with_exit(
            "late-correct-described",
            engram_plain_cmd,
            "",
            CommandStatus::Success,
            EngramCommandExit::Code(0),
        )
        .unwrap();

    // Case F: command-only correction (commit -> plain) via repeated command_started_in followed
    // by cwd-only description also reflects the corrected command, and correction to an ordinary
    // command clears the provisional detached notice so a later cwd-only update cannot revive it.
    late_cwd_turn.record_mut(|record| {
        record.engram.pending_source_root_line.take();
    });
    late_recorder
        .command_started_in(
            "late-correct-repeat-start",
            engram_test_cmd,
            Some(engram_test_cmd),
            None,
        )
        .unwrap();
    late_recorder
        .command_started_in(
            "late-correct-repeat-start",
            engram_plain_cmd,
            Some(engram_plain_cmd),
            None,
        )
        .unwrap();
    late_recorder
        .command_described("late-correct-repeat-start", None, Some(&engram_cwd))
        .unwrap();
    let revised_plain_repeat = late_cwd_turn
        .record(|record| record.engram.pending_source_root_line.clone())
        .unwrap();
    assert!(
        revised_plain_repeat.contains("Plain input")
            && revised_plain_repeat.contains("startup receipt")
            && !revised_plain_repeat.contains("native host test-run-wait")
            && !revised_plain_repeat.contains("--notify SESSION"),
        "{revised_plain_repeat}"
    );
    late_recorder
        .command_completed_with_exit(
            "late-correct-repeat-start",
            engram_plain_cmd,
            "",
            CommandStatus::Success,
            EngramCommandExit::Code(0),
        )
        .unwrap();

    late_cwd_turn.record_mut(|record| {
        record.engram.pending_source_root_line.take();
    });
    late_recorder
        .command_started_in(
            "late-clear-non-detached",
            engram_test_cmd,
            Some(engram_test_cmd),
            None,
        )
        .unwrap();
    late_recorder
        .command_described("late-clear-non-detached", Some("node ordinary.mjs"), None)
        .unwrap();
    late_recorder
        .command_described("late-clear-non-detached", None, Some(&engram_cwd))
        .unwrap();
    assert!(
        late_cwd_turn.record(|record| record.engram.pending_source_root_line.is_none()),
        "changing away from a detached launcher must clear the provisional notice and not revive it on cwd-only"
    );
    late_recorder
        .command_completed_with_exit(
            "late-clear-non-detached",
            "node ordinary.mjs",
            "",
            CommandStatus::Success,
            EngramCommandExit::Code(0),
        )
        .unwrap();

    // Case G: two keys with identical detached command text and different directories preserve
    // the known TermAl key's notice when the provisional key later resolves to Engram.
    late_cwd_turn.record_mut(|record| {
        record.engram.pending_source_root_line.take();
    });
    late_recorder
        .command_started_in(
            "shared-termal-key",
            engram_check_cmd,
            Some(engram_check_cmd),
            Some(&termal_cwd),
        )
        .unwrap();
    late_recorder
        .command_started_in(
            "shared-engram-key",
            engram_check_cmd,
            Some(engram_check_cmd),
            None,
        )
        .unwrap();
    late_recorder
        .command_described("shared-engram-key", None, Some(&engram_cwd))
        .unwrap();
    let shared_lines = late_cwd_turn
        .record(|record| record.engram.pending_source_root_line.clone())
        .unwrap();
    assert!(
        shared_lines.contains("The TermAl launcher requires --notify SESSION")
            && shared_lines.contains("Engram launcher")
            && shared_lines.contains("native host test-run-wait"),
        "correcting one key must preserve another key's identical TermAl notice: {shared_lines}"
    );
    for key in ["shared-termal-key", "shared-engram-key"] {
        late_recorder
            .command_completed_with_exit(
                key,
                engram_check_cmd,
                "",
                CommandStatus::Success,
                EngramCommandExit::Code(0),
            )
            .unwrap();
    }

    // Case H: known Engram cwd on start with commit input, then terminal command_described
    // correcting to --input plain replaces stale native-wait guidance and suppresses duplicates.
    late_cwd_turn.record_mut(|record| {
        record.engram.pending_source_root_line.take();
    });
    late_recorder
        .command_started_in(
            "known-cwd-commit-to-plain",
            engram_test_cmd,
            Some(engram_test_cmd),
            Some(&engram_cwd),
        )
        .unwrap();
    let initial_known = late_cwd_turn
        .record(|record| record.engram.pending_source_root_line.clone())
        .unwrap();
    assert!(
        initial_known.contains("Engram launcher")
            && initial_known.contains("native host test-run-wait"),
        "{initial_known}"
    );
    late_recorder
        .command_described("known-cwd-commit-to-plain", Some(engram_plain_cmd), None)
        .unwrap();
    let revised_known_plain = late_cwd_turn
        .record(|record| record.engram.pending_source_root_line.clone())
        .unwrap();
    assert!(
        revised_known_plain.contains("Plain input")
            && revised_known_plain.contains("startup receipt")
            && !revised_known_plain.contains("native host test-run-wait")
            && !revised_known_plain.contains("--notify SESSION"),
        "{revised_known_plain}"
    );
    late_cwd_turn.record_mut(|record| {
        record.engram.pending_source_root_line.take();
    });
    late_recorder
        .command_described("known-cwd-commit-to-plain", Some(engram_plain_cmd), None)
        .unwrap();
    assert!(
        late_cwd_turn.record(|record| record.engram.pending_source_root_line.is_none()),
        "unchanged duplicate description after known-cwd correction must stay suppressed"
    );
    late_recorder
        .command_completed_with_exit(
            "known-cwd-commit-to-plain",
            engram_plain_cmd,
            "",
            CommandStatus::Success,
            EngramCommandExit::Code(0),
        )
        .unwrap();

    // Case I: relative reported cwd resolving to an existing child checkout fails closed.
    let nested_engram = engram_dir.join("child-engram");
    fs::create_dir_all(&nested_engram).unwrap();
    write_launcher_fixture(&nested_engram, "github.com/grlap/Engram");
    assert_eq!(
        engram_focused_launcher_kind_for_command(
            engram_test_cmd,
            &engram_dir,
            Some(&[Some("child-engram".to_owned())]),
        ),
        EngramFocusedLauncherKind::Unknown,
        "relative reported cwd must fail closed even when it resolves to a known child checkout"
    );

    // Case J: out-and-back link (scripts -> external dir, launcher -> back inside checkout)
    // must fail closed because scripts escaped the checkout.
    let out_and_back_dir = temp_parent.join("out-and-back-checkout");
    let external_scripts_dir = temp_parent.join("external-scripts-dir");
    fs::create_dir_all(out_and_back_dir.join("internal")).unwrap();
    fs::create_dir_all(&external_scripts_dir).unwrap();
    fs::write(
        out_and_back_dir.join(".engram-project"),
        "github.com/grlap/Engram\n",
    )
    .unwrap();
    fs::write(
        out_and_back_dir.join("internal").join("real-launcher.mjs"),
        "// fixture\n",
    )
    .unwrap();
    #[cfg(unix)]
    let out_link =
        std::os::unix::fs::symlink(&external_scripts_dir, out_and_back_dir.join("scripts"));
    #[cfg(windows)]
    let out_link =
        std::os::windows::fs::symlink_dir(&external_scripts_dir, out_and_back_dir.join("scripts"));
    #[cfg(unix)]
    let back_link = std::os::unix::fs::symlink(
        out_and_back_dir.join("internal").join("real-launcher.mjs"),
        external_scripts_dir.join("test-launcher.mjs"),
    );
    #[cfg(windows)]
    let back_link = std::os::windows::fs::symlink_file(
        out_and_back_dir.join("internal").join("real-launcher.mjs"),
        external_scripts_dir.join("test-launcher.mjs"),
    );
    if out_link.is_ok() && back_link.is_ok() {
        assert_eq!(
            engram_focused_launcher_kind_for_command(
                engram_test_cmd,
                &out_and_back_dir,
                Some(&[None]),
            ),
            EngramFocusedLauncherKind::Unknown,
            "external scripts symlink pointing back into checkout must fail closed"
        );
    }

    // Case L: many completed invocations sharing one pending line compact per line without
    // preventing a distinct invocation from replacing its own provisional notice cleanly.
    let mut compacted_state = EngramSessionState::default();
    let shared_fill = "[TermAl] Shared fill line.".to_owned();
    for index in 0..64 {
        let key = format!("fill-{index}");
        compacted_state.set_pending_uncredited_command_line(&key, Some(shared_fill.clone()));
        compacted_state.finish_uncredited_command_notice_owner(&key);
    }
    let distinct_termal =
        "[TermAl] Focused launcher \"cmd\" uses --detach without a coordinator.".to_owned();
    let revised_engram = "[TermAl] Focused launcher \"cmd\" uses --detach without --notify. The Engram launcher supports native host test-run-wait completion.".to_owned();
    compacted_state
        .set_pending_uncredited_command_line("distinct-1", Some(distinct_termal.clone()));
    compacted_state.replace_pending_uncredited_command_line(
        "distinct-1",
        Some(&distinct_termal),
        Some(revised_engram.clone()),
    );
    let compacted_pending = compacted_state.pending_source_root_line.as_deref().unwrap();
    assert!(
        compacted_pending.contains(&shared_fill)
            && compacted_pending.contains(&revised_engram)
            && !compacted_pending.contains(&distinct_termal),
        "64 completed owners of one line must not leave contradictory notices on a distinct key: {compacted_pending}"
    );

    // Case M: TermAl start with --notify corrected to omit --notify replaces the worker notice
    // with the required --notify SESSION coordinator warning, while keeping duplicates suppressed.
    late_cwd_turn.record_mut(|record| {
        record.engram.pending_source_root_line.take();
    });
    late_recorder
        .command_started_in(
            "notify-dropped",
            termal_notify_cmd,
            Some(termal_notify_cmd),
            Some(&termal_cwd),
        )
        .unwrap();
    let initial_notify = late_cwd_turn
        .record(|record| record.engram.pending_source_root_line.clone())
        .unwrap();
    assert!(
        initial_notify.contains("uses --detach. The worker runs separately.")
            && !initial_notify.contains("--notify SESSION"),
        "{initial_notify}"
    );
    late_recorder
        .command_described("notify-dropped", Some(engram_test_cmd), None)
        .unwrap();
    let corrected_missing_notify = late_cwd_turn
        .record(|record| record.engram.pending_source_root_line.clone())
        .unwrap();
    assert!(
        corrected_missing_notify.contains("The TermAl launcher requires --notify SESSION")
            && !corrected_missing_notify.contains("The worker runs separately."),
        "{corrected_missing_notify}"
    );
    late_cwd_turn.record_mut(|record| {
        record.engram.pending_source_root_line.take();
    });
    late_recorder
        .command_described("notify-dropped", Some(engram_test_cmd), None)
        .unwrap();
    assert!(
        late_cwd_turn.record(|record| record.engram.pending_source_root_line.is_none()),
        "duplicate after notify-dropped correction must stay suppressed"
    );
    late_recorder
        .command_completed_with_exit(
            "notify-dropped",
            engram_test_cmd,
            "",
            CommandStatus::Success,
            EngramCommandExit::Code(0),
        )
        .unwrap();

    // Case N: detached -> ordinary (retracted) -> detached restores the detached notice.
    late_cwd_turn.record_mut(|record| {
        record.engram.pending_source_root_line.take();
    });
    late_recorder
        .command_started_in(
            "detached-retract-restore",
            engram_test_cmd,
            Some(engram_test_cmd),
            Some(&engram_cwd),
        )
        .unwrap();
    late_recorder
        .command_described("detached-retract-restore", Some("node ordinary.mjs"), None)
        .unwrap();
    assert!(
        late_cwd_turn.record(|record| record.engram.pending_source_root_line.is_none()),
        "ordinary correction must retract the detached notice"
    );
    late_recorder
        .command_described("detached-retract-restore", Some(engram_plain_cmd), None)
        .unwrap();
    let restored_notice = late_cwd_turn
        .record(|record| record.engram.pending_source_root_line.clone())
        .unwrap();
    assert!(
        restored_notice.contains("Plain input")
            && restored_notice.contains("startup receipt")
            && !restored_notice.contains("native host test-run-wait"),
        "{restored_notice}"
    );
    late_recorder
        .command_completed_with_exit(
            "detached-retract-restore",
            engram_plain_cmd,
            "",
            CommandStatus::Success,
            EngramCommandExit::Code(0),
        )
        .unwrap();

    // Case O: reusing a completed key whose TermAl warning is still undelivered must not
    // remove that completed invocation's warning when the successor resolves to Engram.
    // Use `--input plain` so the completed key is not a launch-only committed observation
    // that the same turn intentionally refuses to re-start under the same key.
    late_cwd_turn.record_mut(|record| {
        record.engram.pending_source_root_line.take();
    });
    late_recorder
        .command_started_in(
            "reused-key",
            engram_plain_cmd,
            Some(engram_plain_cmd),
            Some(&termal_cwd),
        )
        .unwrap();
    late_recorder
        .command_completed_with_exit(
            "reused-key",
            engram_plain_cmd,
            "",
            CommandStatus::Success,
            EngramCommandExit::Code(0),
        )
        .unwrap();
    late_recorder
        .command_started_in("reused-key", engram_plain_cmd, Some(engram_plain_cmd), None)
        .unwrap();
    late_recorder
        .command_described("reused-key", None, Some(&engram_cwd))
        .unwrap();
    let reused_lines = late_cwd_turn
        .record(|record| record.engram.pending_source_root_line.clone())
        .unwrap();
    assert!(
        reused_lines.contains("The TermAl launcher requires --notify SESSION")
            && reused_lines.contains("Plain input")
            && reused_lines.contains("startup receipt"),
        "reused key correction must keep earlier completed invocation's warning: {reused_lines}"
    );
    late_recorder
        .command_completed_with_exit(
            "reused-key",
            engram_plain_cmd,
            "",
            CommandStatus::Success,
            EngramCommandExit::Code(0),
        )
        .unwrap();

    // Case P: one-call pushd still fails closed when supplied cwd is relative or UNC,
    // while omitted cwd (None or [None]) keeps explicit pushd classification.
    if engram_one_call_prefix(&pushd_engram_cmd).is_some() {
        assert_eq!(
            engram_focused_launcher_kind_for_command(&pushd_engram_cmd, &termal_dir, None),
            EngramFocusedLauncherKind::Engram,
            "one-call pushd with omitted/lost shell cwd still resolves explicit target"
        );
        for bad_cwd in [
            "child-engram",
            r"\\server\share\repo",
            "//server/share/repo",
        ] {
            assert_eq!(
                engram_focused_launcher_kind_for_command(
                    &pushd_engram_cmd,
                    &termal_dir,
                    Some(&[Some(bad_cwd.to_owned())]),
                ),
                EngramFocusedLauncherKind::Unknown,
                "one-call pushd must fail closed on relative or network cwd: {bad_cwd}"
            );
        }
    }

    // Case Q: foreground non-detached launcher notice corrected into a detached Engram run
    // (through both command_described and repeated command_started_in, plus a subsequent
    // cwd-only update) replaces the foreground notice with Engram native-wait guidance.
    let fg_ordinary_cmd = "node scripts/test-launcher.mjs focused -- node ordinary.mjs";
    for (key, use_repeat_start) in [
        ("fg-to-detached-described", false),
        ("fg-to-detached-repeat-start", true),
    ] {
        late_cwd_turn.record_mut(|record| {
            record.engram.pending_source_root_line.take();
        });
        late_recorder
            .command_started_in(key, fg_ordinary_cmd, Some(fg_ordinary_cmd), None)
            .unwrap();
        let initial_fg = late_cwd_turn
            .record(|record| record.engram.pending_source_root_line.clone())
            .unwrap();
        assert!(
            initial_fg.contains("not a recognized test runner"),
            "{key}: {initial_fg}"
        );
        if use_repeat_start {
            late_recorder
                .command_started_in(key, engram_test_cmd, Some(engram_test_cmd), None)
                .unwrap();
        } else {
            late_recorder
                .command_described(key, Some(engram_test_cmd), None)
                .unwrap();
        }
        late_recorder
            .command_described(key, None, Some(&engram_cwd))
            .unwrap();
        let revised_fg_to_detached = late_cwd_turn
            .record(|record| record.engram.pending_source_root_line.clone())
            .unwrap();
        assert!(
            revised_fg_to_detached.contains("Engram launcher")
                && revised_fg_to_detached.contains("native host test-run-wait")
                && !revised_fg_to_detached.contains("not a recognized test runner")
                && !revised_fg_to_detached.contains("--notify SESSION"),
            "{key}: {revised_fg_to_detached}"
        );
        late_recorder
            .command_completed_with_exit(
                key,
                engram_test_cmd,
                "",
                CommandStatus::Success,
                EngramCommandExit::Code(0),
            )
            .unwrap();
    }

    // Case R: detached -> foreground non-detached notice -> cwd-only update preserves the
    // valid foreground notice instead of wrongly retracting it.
    late_cwd_turn.record_mut(|record| {
        record.engram.pending_source_root_line.take();
    });
    late_recorder
        .command_started_in(
            "detached-to-fg-then-cwd",
            engram_test_cmd,
            Some(engram_test_cmd),
            None,
        )
        .unwrap();
    late_recorder
        .command_described("detached-to-fg-then-cwd", Some(fg_ordinary_cmd), None)
        .unwrap();
    let fg_after_detached = late_cwd_turn
        .record(|record| record.engram.pending_source_root_line.clone())
        .unwrap();
    assert!(
        fg_after_detached.contains("not a recognized test runner")
            && !fg_after_detached.contains("--notify SESSION"),
        "{fg_after_detached}"
    );
    late_recorder
        .command_described("detached-to-fg-then-cwd", None, Some(&engram_cwd))
        .unwrap();
    let fg_after_cwd_only = late_cwd_turn
        .record(|record| record.engram.pending_source_root_line.clone())
        .expect("cwd-only update must preserve valid foreground notice");
    assert_eq!(fg_after_cwd_only, fg_after_detached);
    late_recorder
        .command_completed_with_exit(
            "detached-to-fg-then-cwd",
            fg_ordinary_cmd,
            "",
            CommandStatus::Success,
            EngramCommandExit::Code(0),
        )
        .unwrap();

    // Case S: beyond 64 concurrent running commands, a 65th running detached invocation
    // still retains its notice-correction state so a late Engram cwd-only update replaces
    // the provisional TermAl --notify SESSION warning cleanly.
    let overflow_keys: Vec<String> = (0..64)
        .map(|index| format!("concurrent-detached-{index}"))
        .collect();
    for key in &overflow_keys {
        late_recorder
            .command_started_in(
                key,
                engram_check_cmd,
                Some(engram_check_cmd),
                Some(&termal_cwd),
            )
            .unwrap();
    }
    late_cwd_turn.record_mut(|record| {
        record.engram.pending_source_root_line.take();
    });
    late_recorder
        .command_started_in(
            "concurrent-detached-65",
            engram_test_cmd,
            Some(engram_test_cmd),
            None,
        )
        .unwrap();
    let initial_65 = late_cwd_turn
        .record(|record| record.engram.pending_source_root_line.clone())
        .unwrap();
    assert!(
        initial_65.contains("The TermAl launcher requires --notify SESSION"),
        "{initial_65}"
    );
    late_recorder
        .command_described("concurrent-detached-65", None, Some(&engram_cwd))
        .unwrap();
    let revised_65 = late_cwd_turn
        .record(|record| record.engram.pending_source_root_line.clone())
        .unwrap();
    assert!(
        revised_65.contains("Engram launcher")
            && revised_65.contains("native host test-run-wait")
            && !revised_65.contains("--notify SESSION"),
        "65th concurrent running invocation must still replace stale TermAl notice: {revised_65}"
    );
    for key in overflow_keys
        .iter()
        .map(String::as_str)
        .chain(std::iter::once("concurrent-detached-65"))
    {
        late_recorder
            .command_completed_with_exit(
                key,
                engram_check_cmd,
                "",
                CommandStatus::Success,
                EngramCommandExit::Code(0),
            )
            .unwrap();
    }
}
