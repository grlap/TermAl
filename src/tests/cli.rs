use super::*;

#[test]
fn cli_help_dispatches_without_a_host_or_provider() {
    for spelling in ["--help", "-h", "help"] {
        for prefix in [
            vec![],
            vec!["server"],
            vec!["repl"],
            vec!["cli"],
            vec!["repl", "codex"],
            vec!["repl", "--agent", "codex"],
            vec!["cli", "--agent", "codex"],
            vec!["--agent", "codex"],
            vec!["--agent", "claude"],
            vec!["codex"],
            vec!["claude"],
            vec!["cursor"],
            vec!["cursor-agent"],
            vec!["gemini"],
            vec!["gemini-cli"],
            vec!["opencode"],
            vec!["open-code"],
            vec!["kimi"],
            vec!["kimi-code"],
            vec!["telegram"],
            vec!["telegram-bot"],
            vec!["delegation-mcp"],
            vec!["delegation-mcp", "--parent-session-id", "session-x"],
            vec!["delegation-mcp", "--parent-session-id", "help"],
            vec!["sessions"],
            vec!["sessions", "list"],
            vec!["mailbox"],
            vec!["mailbox", "send"],
        ] {
            let mut args: Vec<String> = prefix.iter().map(|arg| (*arg).to_owned()).collect();
            args.push(spelling.to_owned());
            let Mode::CoordinationCli(invocation) = Mode::parse(args).unwrap() else {
                panic!("{prefix:?} {spelling} must select the local help path");
            };
            assert_eq!(invocation.command, CoordinationCliCommand::Help);
            // An unusable URL must not matter: help never constructs a bridge.
            let output = execute_coordination_cli(&invocation.command, "not a URL").unwrap();
            validate_coordination_cli_output(&invocation.command, &output).unwrap();
            let mut bytes = Vec::new();
            render_coordination_cli_output(&invocation.command, &output, &mut bytes).unwrap();
            let usage = String::from_utf8(bytes).unwrap();
            for expected in [
                "termal [server]",
                "termal repl",
                "termal delegation-mcp",
                "termal sessions list",
                "termal mailbox send",
                "--receipt <receipt>",
                "sessions list lists root sessions",
                "POST /api/sessions",
            ] {
                assert!(usage.contains(expected), "missing {expected}");
            }
        }
    }
}

#[test]
fn cli_help_preserves_consumed_bridge_values() {
    let Mode::DelegationMcp {
        parent_session_id,
        base_url,
        compact_tools,
    } = Mode::parse(
        [
            "delegation-mcp",
            "--parent-session-id",
            "help",
            "--base-url",
            "help",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect(),
    )
    .unwrap()
    else {
        panic!("bare help consumed as a flag value must remain data");
    };
    assert_eq!(parent_session_id, "help");
    assert_eq!(base_url.as_deref(), Some("help"));
    assert!(!compact_tools);
    for spelling in ["-h", "--help"] {
        for prefix in [
            vec!["repl", "--agent"],
            vec!["delegation-mcp", "--parent-session-id"],
        ] {
            let args = prefix
                .into_iter()
                .chain([spelling])
                .map(str::to_owned)
                .collect();
            assert!(matches!(
                Mode::parse(args).unwrap(),
                Mode::CoordinationCli(CoordinationCliInvocation {
                    command: CoordinationCliCommand::Help,
                    ..
                })
            ));
        }
    }
}

#[test]
fn cli_rejects_claude_repl_before_prompt_loop() {
    for args in [
        vec!["claude"],
        vec!["repl", "claude"],
        vec!["cli", "claude"],
        vec!["repl", "--agent", "claude"],
    ] {
        match Mode::parse(args.into_iter().map(str::to_owned).collect()) {
            Ok(_) => panic!("Claude REPL should be rejected before prompt loop"),
            Err(err) => assert!(
                err.to_string()
                    .contains("Claude REPL mode is not supported"),
                "unexpected error: {err:#}"
            ),
        }
    }
}

#[test]
fn cli_still_accepts_codex_repl_shortcuts() {
    for args in [vec!["codex"], vec!["repl", "codex"], vec!["cli", "codex"]] {
        let mode = Mode::parse(args.into_iter().map(str::to_owned).collect())
            .expect("Codex REPL should remain supported");
        assert!(matches!(
            mode,
            Mode::Repl {
                agent: Agent::Codex
            }
        ));
    }
}

#[test]
fn cli_rejects_telegram_relay_aliases_with_settings_guidance() {
    for args in [vec!["telegram"], vec!["telegram-bot"]] {
        match Mode::parse(args.into_iter().map(str::to_owned).collect()) {
            Ok(_) => panic!("Telegram relay aliases should not select a process mode"),
            Err(err) => {
                let message = err.to_string();
                assert!(
                    message.contains("Telegram relay runs inside server mode"),
                    "unexpected error: {err:#}"
                );
                assert!(
                    message.contains("Settings -> Telegram"),
                    "unexpected error: {err:#}"
                );
            }
        }
    }
}

#[test]
fn non_server_modes_dispatch_synchronously_without_tokio_runtime() {
    // Compile-time check that the process entrypoints stay synchronous and do
    // not enter a Tokio runtime before selecting a mode.
    let _: fn() = run_main;
    let _: fn() -> Result<()> = run;
    assert!(
        tokio::runtime::Handle::try_current().is_err(),
        "test thread must not already be inside a Tokio runtime"
    );

    // 1. delegation-mcp mode (explicit URL + compact flag, and default URL).
    let mut mcp_seen = Vec::new();
    run_with_args(
        [
            "delegation-mcp",
            "--parent-session-id",
            "session-parent",
            "--base-url",
            "http://127.0.0.1:9999",
            "--compact-tools",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect(),
        || async { unreachable!("delegation-mcp must not enter server mode") },
        |_| unreachable!("delegation-mcp must not enter repl mode"),
        |parent_session_id, base_url, compact_tools| {
            assert!(
                tokio::runtime::Handle::try_current().is_err(),
                "delegation-mcp must dispatch without an active Tokio runtime"
            );
            let bridge =
                TermalDelegationMcpBridge::new(parent_session_id.clone(), base_url.clone())?
                    .with_compact_tools(compact_tools);
            let reply = bridge
                .handle_message(json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "method": "initialize",
                    "params": {},
                }))?
                .expect("initialize should produce a JSON-RPC response");
            assert_eq!(reply["id"], json!(1));
            assert!(reply["result"]["protocolVersion"].is_string());
            mcp_seen.push((parent_session_id, base_url, compact_tools));
            Ok(())
        },
        |_| unreachable!("delegation-mcp must not enter coordination CLI mode"),
    )
    .expect("delegation-mcp dispatch should succeed without Tokio");
    assert_eq!(
        mcp_seen,
        vec![(
            "session-parent".to_owned(),
            "http://127.0.0.1:9999".to_owned(),
            true
        )]
    );

    let mut default_url_seen = None;
    run_with_args(
        ["delegation-mcp", "--parent-session-id", "session-default"]
            .into_iter()
            .map(str::to_owned)
            .collect(),
        || async { unreachable!("delegation-mcp must not enter server mode") },
        |_| unreachable!("delegation-mcp must not enter repl mode"),
        |parent_session_id, base_url, compact_tools| {
            assert!(tokio::runtime::Handle::try_current().is_err());
            default_url_seen = Some((parent_session_id, base_url, compact_tools));
            Ok(())
        },
        |_| unreachable!("delegation-mcp must not enter coordination CLI mode"),
    )
    .expect("delegation-mcp with default base_url should succeed");
    assert_eq!(
        default_url_seen,
        Some((
            "session-default".to_owned(),
            default_termal_http_base_url(),
            false
        ))
    );

    // 2. Help path through coordination CLI without Tokio.
    for help_args in [
        vec!["--help"],
        vec!["-h"],
        vec!["help"],
        vec!["delegation-mcp", "--help"],
    ] {
        let mut help_ran = false;
        run_with_args(
            help_args.into_iter().map(str::to_owned).collect(),
            || async { unreachable!("help must not enter server mode") },
            |_| unreachable!("help must not enter repl mode"),
            |_, _, _| unreachable!("help must not enter delegation-mcp mode"),
            |invocation| {
                assert!(
                    tokio::runtime::Handle::try_current().is_err(),
                    "help must dispatch without an active Tokio runtime"
                );
                assert_eq!(invocation.command, CoordinationCliCommand::Help);
                let output = execute_coordination_cli(&invocation.command, "not a URL")?;
                validate_coordination_cli_output(&invocation.command, &output)?;
                help_ran = true;
                Ok(())
            },
        )
        .expect("help dispatch should succeed without Tokio");
        assert!(help_ran);
    }

    // 3. Coordination CLI subcommand executing end-to-end against a loopback
    // HTTP server without any active Tokio runtime.
    let (base_url, requests, server) =
        crate::delegation_mcp::tests::spawn_test_mcp_http_server(2, |request| {
            assert_eq!(request.method, "GET");
            assert_eq!(request.path, "/api/state");
            (
                200,
                json!({
                    "sessions": [{
                        "id": "session-root",
                        "name": "Root",
                        "agent": "Codex",
                        "status": "idle",
                        "workdir": "/tmp/root",
                        "preview": "ready"
                    }],
                    "delegations": []
                }),
            )
        });
    let mut cli_sessions = None;
    run_with_args(
        [
            "sessions",
            "list",
            "--as-session",
            "session-root",
            "--base-url",
            base_url.as_str(),
        ]
        .into_iter()
        .map(str::to_owned)
        .collect(),
        || async { unreachable!("coordination CLI must not enter server mode") },
        |_| unreachable!("coordination CLI must not enter repl mode"),
        |_, _, _| unreachable!("coordination CLI must not enter delegation-mcp mode"),
        |invocation| {
            assert!(
                tokio::runtime::Handle::try_current().is_err(),
                "coordination CLI must dispatch without an active Tokio runtime"
            );
            let resolved_url = normalize_termal_http_base_url(
                invocation
                    .base_url
                    .clone()
                    .unwrap_or_else(default_termal_http_base_url),
            );
            let output = execute_coordination_cli(&invocation.command, &resolved_url)?;
            validate_coordination_cli_output(&invocation.command, &output)?;
            assert!(
                tokio::runtime::Handle::try_current().is_err(),
                "coordination CLI execution must leave no active Tokio runtime"
            );
            cli_sessions = Some(output);
            Ok(())
        },
    )
    .expect("coordination CLI sessions list should succeed without Tokio");
    server.join().expect("test HTTP server should join cleanly");
    assert_eq!(requests.lock().unwrap().len(), 2);
    let cli_sessions = cli_sessions.expect("coordination CLI callback should run");
    assert_eq!(
        cli_sessions["sessions"][0]["sessionId"],
        json!("session-root")
    );

    // Additional coordination CLI subcommands (mailbox / federation) dispatch
    // synchronously without Tokio.
    for subcommand_args in [
        vec!["mailbox", "list", "--as-session", "session-root"],
        vec!["federation", "status", "--as-session", "session-root"],
    ] {
        let mut dispatched = false;
        run_with_args(
            subcommand_args.into_iter().map(str::to_owned).collect(),
            || async { unreachable!("coordination CLI must not enter server mode") },
            |_| unreachable!("coordination CLI must not enter repl mode"),
            |_, _, _| unreachable!("coordination CLI must not enter delegation-mcp mode"),
            |_invocation| {
                assert!(tokio::runtime::Handle::try_current().is_err());
                dispatched = true;
                Ok(())
            },
        )
        .expect("coordination CLI subcommand should dispatch synchronously");
        assert!(dispatched);
    }

    // 4. REPL mode dispatches synchronously without Tokio.
    for repl_args in [vec!["repl", "codex"], vec!["cli", "codex"], vec!["codex"]] {
        let mut repl_agent = None;
        run_with_args(
            repl_args.into_iter().map(str::to_owned).collect(),
            || async { unreachable!("repl must not enter server mode") },
            |agent| {
                assert!(
                    tokio::runtime::Handle::try_current().is_err(),
                    "repl must dispatch without an active Tokio runtime"
                );
                repl_agent = Some(agent);
                Ok(())
            },
            |_, _, _| unreachable!("repl must not enter delegation-mcp mode"),
            |_| unreachable!("repl must not enter coordination CLI mode"),
        )
        .expect("repl dispatch should succeed without Tokio");
        assert_eq!(repl_agent, Some(Agent::Codex));
    }

    // 5. CLI argument parse failures return synchronously without Tokio and
    // preserve coordination CLI exit code 2 vs general exit code 1.
    for (bad_args, expected_exit_code) in [
        (vec!["sessions", "unknown-subcommand"], 2),
        (vec!["delegation-mcp", "--unknown-flag"], 1),
        (vec!["claude"], 1),
        (vec!["telegram"], 1),
    ] {
        let err = run_with_args(
            bad_args.iter().map(|arg| (*arg).to_owned()).collect(),
            || async { unreachable!("parse failure must not enter server mode") },
            |_| unreachable!("parse failure must not enter repl mode"),
            |_, _, _| unreachable!("parse failure must not enter delegation-mcp mode"),
            |_| unreachable!("parse failure must not enter coordination CLI mode"),
        )
        .expect_err("invalid CLI args must fail");
        assert_eq!(
            coordination_cli_exit_code(&err),
            expected_exit_code,
            "wrong exit code for {bad_args:?}: {err:#}"
        );
        assert!(tokio::runtime::Handle::try_current().is_err());
    }

    // 6. Runtime failures from non-server handlers keep exit code 1.
    let runtime_err = run_with_args(
        vec!["--help".to_owned()],
        || async { unreachable!("help must not enter server mode") },
        |_| unreachable!("help must not enter repl mode"),
        |_, _, _| unreachable!("help must not enter delegation-mcp mode"),
        |_| Err(anyhow!("simulated coordination CLI failure")),
    )
    .expect_err("handler error must propagate");
    assert_eq!(coordination_cli_exit_code(&runtime_err), 1);
    assert!(tokio::runtime::Handle::try_current().is_err());
}

#[test]
fn server_mode_dispatches_inside_multi_threaded_tokio_runtime() {
    assert!(
        tokio::runtime::Handle::try_current().is_err(),
        "test thread must not already be inside a Tokio runtime"
    );

    for server_args in [vec![], vec!["server"]] {
        let mut server_ran = false;
        run_with_args(
            server_args.iter().map(|arg| (*arg).to_owned()).collect(),
            || async {
                let handle = tokio::runtime::Handle::try_current()
                    .expect("server mode must run inside a Tokio runtime");
                assert_eq!(
                    handle.runtime_flavor(),
                    tokio::runtime::RuntimeFlavor::MultiThread,
                    "server mode must use a multi-threaded Tokio runtime"
                );
                // Prove both IO and time drivers are enabled on the runtime
                // without sleeping or relying on elapsed time.
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                    .await
                    .expect("server runtime must enable the IO driver");
                drop(listener);
                let _interval = tokio::time::interval(Duration::from_secs(1));
                server_ran = true;
                Ok(())
            },
            |_| unreachable!("server mode must not enter repl"),
            |_, _, _| unreachable!("server mode must not enter delegation-mcp"),
            |_| unreachable!("server mode must not enter coordination CLI"),
        )
        .expect("server dispatch should succeed");
        assert!(server_ran, "server future must run for {server_args:?}");
        assert!(
            tokio::runtime::Handle::try_current().is_err(),
            "server runtime must not remain active after server returns"
        );
    }

    let err = run_with_args(
        vec!["server".to_owned()],
        || async { Err(anyhow!("simulated server bind failure")) },
        |_| unreachable!("server mode must not enter repl"),
        |_, _, _| unreachable!("server mode must not enter delegation-mcp"),
        |_| unreachable!("server mode must not enter coordination CLI"),
    )
    .expect_err("server error must propagate");
    assert_eq!(coordination_cli_exit_code(&err), 1);
    assert!(tokio::runtime::Handle::try_current().is_err());
}
