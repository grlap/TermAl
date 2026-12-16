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
fn cli_non_server_modes_dispatch_without_tokio_runtime() {
    assert!(
        tokio::runtime::Handle::try_current().is_err(),
        "unit test thread must start outside a Tokio runtime"
    );

    let mut observed_mcp = None;
    dispatch_mode(
        Mode::DelegationMcp {
            parent_session_id: "session-42".to_owned(),
            base_url: Some("http://127.0.0.1:18787".to_owned()),
            compact_tools: true,
        },
        || async { panic!("delegation-mcp mode must not invoke server handler") },
        |_| panic!("delegation-mcp mode must not invoke repl handler"),
        |session_id, base_url, compact_tools| {
            assert!(
                tokio::runtime::Handle::try_current().is_err(),
                "delegation-mcp mode must run without an active Tokio runtime"
            );
            observed_mcp = Some((session_id, base_url, compact_tools));
            Ok(())
        },
        |_| panic!("delegation-mcp mode must not invoke coordination CLI handler"),
    )
    .expect("delegation-mcp dispatch should succeed");
    assert_eq!(
        observed_mcp,
        Some((
            "session-42".to_owned(),
            "http://127.0.0.1:18787".to_owned(),
            true,
        ))
    );

    let mut observed_default_url = None;
    dispatch_mode(
        Mode::DelegationMcp {
            parent_session_id: "session-43".to_owned(),
            base_url: None,
            compact_tools: false,
        },
        || async { panic!("delegation-mcp mode must not invoke server handler") },
        |_| panic!("delegation-mcp mode must not invoke repl handler"),
        |_, base_url, compact_tools| {
            assert!(tokio::runtime::Handle::try_current().is_err());
            assert!(!compact_tools);
            observed_default_url = Some(base_url);
            Ok(())
        },
        |_| panic!("delegation-mcp mode must not invoke coordination CLI handler"),
    )
    .expect("delegation-mcp default base_url dispatch should succeed");
    assert_eq!(observed_default_url, Some(default_termal_http_base_url()));

    let mut observed_cli = false;
    dispatch_mode(
        Mode::CoordinationCli(coordination_cli_help()),
        || async { panic!("coordination CLI mode must not invoke server handler") },
        |_| panic!("coordination CLI mode must not invoke repl handler"),
        |_, _, _| panic!("coordination CLI mode must not invoke delegation-mcp handler"),
        |invocation| {
            assert!(
                tokio::runtime::Handle::try_current().is_err(),
                "coordination CLI mode must run without an active Tokio runtime"
            );
            assert_eq!(invocation.command, CoordinationCliCommand::Help);
            observed_cli = true;
            Ok(())
        },
    )
    .expect("coordination CLI dispatch should succeed");
    assert!(observed_cli);

    let mut observed_repl = None;
    dispatch_mode(
        Mode::Repl {
            agent: Agent::Codex,
        },
        || async { panic!("repl mode must not invoke server handler") },
        |agent| {
            assert!(
                tokio::runtime::Handle::try_current().is_err(),
                "repl mode must run without an active Tokio runtime"
            );
            observed_repl = Some(agent);
            Ok(())
        },
        |_, _, _| panic!("repl mode must not invoke delegation-mcp handler"),
        |_| panic!("repl mode must not invoke coordination CLI handler"),
    )
    .expect("repl dispatch should succeed");
    assert_eq!(observed_repl, Some(Agent::Codex));

    run_args(vec!["--help".to_owned()]).expect("--help should run synchronously");
    assert!(tokio::runtime::Handle::try_current().is_err());

    let err = run_args(vec!["mailbox".to_owned(), "purge".to_owned()])
        .expect_err("unknown coordination CLI subcommand must fail");
    assert_eq!(coordination_cli_exit_code(&err), 2);
    assert!(tokio::runtime::Handle::try_current().is_err());
}

#[test]
fn cli_delegation_mcp_bridge_initializes_and_drops_without_tokio_runtime() {
    dispatch_mode(
        Mode::DelegationMcp {
            parent_session_id: "session-sync-bridge".to_owned(),
            base_url: Some("http://127.0.0.1:1".to_owned()),
            compact_tools: true,
        },
        || async { panic!("delegation-mcp mode must not invoke server handler") },
        |_| panic!("delegation-mcp mode must not invoke repl handler"),
        |session_id, base_url, compact_tools| {
            assert!(tokio::runtime::Handle::try_current().is_err());
            let bridge = delegation_mcp::TermalDelegationMcpBridge::new(session_id, base_url)?
                .with_compact_tools(compact_tools);
            let response = bridge
                .handle_message(json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "method": "initialize",
                    "params": {}
                }))?
                .expect("initialize must return a JSON-RPC response");
            assert_eq!(
                response["result"]["serverInfo"]["name"],
                "termal-delegation"
            );
            drop(bridge);
            Ok(())
        },
        |_| panic!("delegation-mcp mode must not invoke coordination CLI handler"),
    )
    .expect("delegation-mcp bridge should construct, initialize, and drop cleanly outside Tokio");
}

#[test]
fn cli_server_mode_initializes_multithreaded_tokio_runtime() {
    assert!(tokio::runtime::Handle::try_current().is_err());

    let mut observed_flavor = None;
    dispatch_mode(
        Mode::Server,
        || async {
            let handle = tokio::runtime::Handle::try_current()
                .expect("server mode must run inside a Tokio runtime");
            observed_flavor = Some(handle.runtime_flavor());
            let listener = TcpListener::bind("127.0.0.1:0")
                .await
                .expect("server Tokio runtime must enable the IO driver");
            drop(listener);
            // Constructing an interval checks that the time driver is enabled
            // without waiting on a real-time timer.
            drop(tokio::time::interval(Duration::from_secs(1)));
            Ok(())
        },
        |_| panic!("server mode must not invoke repl handler"),
        |_, _, _| panic!("server mode must not invoke delegation-mcp handler"),
        |_| panic!("server mode must not invoke coordination CLI handler"),
    )
    .expect("server mode dispatch should build and drive the Tokio runtime");

    assert_eq!(
        observed_flavor,
        Some(tokio::runtime::RuntimeFlavor::MultiThread)
    );
    assert!(
        tokio::runtime::Handle::try_current().is_err(),
        "server Tokio runtime must not remain entered after dispatch returns"
    );
}
