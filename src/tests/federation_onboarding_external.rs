// Owns the external-command adapter and local platform-probe contract checks.
// Does not run Engram sync or install tools. Success and failure paths exercise
// the adapter and platform-probe seams with an injected runner, so none depends
// on a child launching or finishing inside the probe bound under concurrent
// suite load; real bounded-read child launch and reaping, and the typed failure
// of launching a missing program, are covered directly in
// `src/tests/bounded_read_process.rs` and `src/tests/windows_launch.rs`.
use super::*;

fn probe_output(exit_code: i32, stdout: &[u8]) -> std::process::Output {
    #[cfg(windows)]
    let status = {
        use std::os::windows::process::ExitStatusExt;
        std::process::ExitStatus::from_raw(exit_code as u32)
    };
    #[cfg(not(windows))]
    let status = {
        use std::os::unix::process::ExitStatusExt;
        std::process::ExitStatus::from_raw(exit_code << 8)
    };
    std::process::Output {
        status,
        stdout: stdout.to_vec(),
        stderr: Vec::new(),
    }
}

fn command(script: &str, json_summary: bool) -> FederationEngramProbeCommand {
    #[cfg(windows)]
    let (binary, args) = (
        PathBuf::from(std::env::var_os("SystemRoot").unwrap())
            .join("System32")
            .join("cmd.exe"),
        vec![
            "/d".to_owned(),
            "/s".to_owned(),
            "/c".to_owned(),
            script.to_owned(),
        ],
    );
    #[cfg(not(windows))]
    let (binary, args) = (
        PathBuf::from("/bin/sh"),
        vec!["-c".to_owned(), script.to_owned()],
    );
    FederationEngramProbeCommand {
        binary,
        args,
        project_root: std::env::current_dir().unwrap(),
        json_summary,
    }
}

#[test]
fn federation_onboarding_external_stub_exit_status_is_separate_from_termal_readiness() {
    let fail_cmd = command("exit 7", false);
    let result = run_federation_engram_probe_with(&fail_cmd, |observed| {
        assert_eq!(observed, &fail_cmd);
        Ok(probe_output(7, b""))
    });
    assert_eq!(
        result.status,
        FederationEngramProbeStatus::Fail,
        "{result:?}"
    );
    assert_eq!(result.exit_code, Some(7));
    assert_eq!(result.reason, "Engram external verification failed");

    let pass_cmd = command("exit 0", false);
    let result = run_federation_engram_probe_with(&pass_cmd, |observed| {
        assert_eq!(observed, &pass_cmd);
        Ok(probe_output(0, b""))
    });
    assert_eq!(
        result.status,
        FederationEngramProbeStatus::Pass,
        "{result:?}"
    );
    assert_eq!(result.exit_code, Some(0));
    assert_eq!(result.reason, "Engram external verification passed");

    let mut invalid = command("exit 0", false);
    invalid.binary = PathBuf::from("relative-engram-verifier");
    let result = run_federation_engram_probe_with(&invalid, |_| {
        panic!("invalid probe config must fail validation before running");
    });
    assert_eq!(
        result.status,
        FederationEngramProbeStatus::Unavailable,
        "{result:?}"
    );
}

#[test]
fn federation_onboarding_external_typed_summary_and_unavailable_are_distinct() {
    let _scope = TestTempRootDirectoryScope::repository_local();
    let directory = TestTempRoot::create("onboarding-external");
    let summary_path = directory.path().join("summary.json");
    fs::write(
        &summary_path,
        br#"{"passed":true,"checks":["binary","git"]}"#,
    )
    .unwrap();
    let mut config = command("exit 0", true);
    #[cfg(windows)]
    {
        config.args = vec![
            "/d".to_owned(),
            "/c".to_owned(),
            "type".to_owned(),
            summary_path.to_str().unwrap().to_owned(),
        ];
    }
    #[cfg(not(windows))]
    {
        config.binary = PathBuf::from("/bin/cat");
        config.args = vec![summary_path.to_str().unwrap().to_owned()];
    }
    config.project_root = directory.path().to_path_buf();
    let result = run_federation_engram_probe_with(&config, |observed| {
        assert_eq!(observed, &config);
        Ok(probe_output(0, &fs::read(&summary_path).unwrap()))
    });
    assert_eq!(
        result.status,
        FederationEngramProbeStatus::Pass,
        "{result:?}"
    );
    assert_eq!(result.exit_code, Some(0));
    assert_eq!(result.summary.unwrap().checks, vec!["binary", "git"]);

    let result =
        run_federation_engram_probe_with(&command("exit 0", true), |_| Ok(probe_output(0, b"")));
    assert_eq!(
        result.status,
        FederationEngramProbeStatus::Fail,
        "{result:?}"
    );
    assert_eq!(result.reason, "Engram verification summary invalid");

    let result = run_federation_engram_probe_with(&command("exit 0", true), |_| {
        Ok(probe_output(0, br#"{"passed":false,"checks":["binary"]}"#))
    });
    assert_eq!(
        result.status,
        FederationEngramProbeStatus::Fail,
        "{result:?}"
    );
    assert_eq!(result.exit_code, Some(0));
    assert_eq!(result.summary.unwrap().checks, vec!["binary"]);

    let timeout_result = run_federation_engram_probe_with(&command("exit 0", false), |_| {
        Err(BoundedReadObservation::new().failure(
            io::Error::new(io::ErrorKind::TimedOut, "bounded read deadline exceeded").into(),
        ))
    });
    assert_eq!(
        timeout_result.status,
        FederationEngramProbeStatus::Unavailable,
        "{timeout_result:?}"
    );
    for field in [
        "stage=spawn",
        "kind=TimedOut",
        "elapsed_ms=",
        "lock_wait_ms=",
    ] {
        assert!(timeout_result.reason.contains(field), "{timeout_result:?}");
    }

    // A missing binary reaches both adapters as the bounded read's own typed
    // spawn failure. The runner returns that failure directly, so neither case
    // launches a child or depends on a probe deadline.
    let missing_program = || {
        BoundedReadObservation::new()
            .failure(io::Error::new(io::ErrorKind::NotFound, "executable unavailable").into())
    };
    let mut missing = command("exit 0", false);
    missing.binary = std::env::current_dir()
        .unwrap()
        .join(".tmp")
        .join("absent-engram-verifier");
    let result = run_federation_engram_probe_with(&missing, |observed| {
        assert_eq!(observed, &missing);
        Err(missing_program())
    });
    assert_eq!(
        result.status,
        FederationEngramProbeStatus::Unavailable,
        "{result:?}"
    );
    for field in [
        "stage=spawn",
        "kind=NotFound",
        "elapsed_ms=",
        "lock_wait_ms=",
    ] {
        assert!(result.reason.contains(field), "{result:?}");
    }
    let missing_binary = missing.binary.to_str().unwrap();
    let error = federation_probe_command_with(
        missing_binary,
        &[],
        &missing.project_root,
        |program, args, directory| {
            assert_eq!(program, missing_binary);
            assert!(args.is_empty());
            assert_eq!(directory, missing.project_root.as_path());
            Err(missing_program())
        },
    )
    .unwrap_err();
    assert_eq!(error.status, StatusCode::SERVICE_UNAVAILABLE);
    for field in [
        "stage=spawn",
        "kind=NotFound",
        "elapsed_ms=",
        "lock_wait_ms=",
    ] {
        assert!(error.message.contains(field), "{error:?}");
    }
}

#[test]
fn federation_onboarding_local_probe_resolves_paths_and_reaps_fixed_child() {
    let cwd = std::env::current_dir().unwrap();
    let canonical_cwd = fs::canonicalize(&cwd).unwrap();
    let calls = std::cell::Cell::new(0);
    let probe = federation_platform_probe_with(&cwd, |program, args, directory| {
        assert_eq!(directory, canonical_cwd.as_path());
        federation_probe_command_with(program, args, directory, |program, args, directory| {
            assert_eq!(directory, canonical_cwd.as_path());
            let call = calls.get();
            calls.set(call + 1);
            match call {
                0 => {
                    #[cfg(windows)]
                    {
                        assert_eq!(program, "cmd.exe");
                        assert_eq!(args, &["/d", "/s", "/c", "echo TERMAL_PROBE_WAKE"]);
                    }
                    #[cfg(not(windows))]
                    {
                        assert_eq!(program, "/bin/sh");
                        assert_eq!(args, &["-c", "printf TERMAL_PROBE_WAKE"]);
                    }
                    Ok(probe_output(0, b"TERMAL_PROBE_WAKE\r\n"))
                }
                1 => {
                    assert_eq!(program, "rustc");
                    assert_eq!(args, &["--version"]);
                    Ok(probe_output(0, b"rustc 1.85.0\n"))
                }
                _ => panic!("unexpected additional platform probe"),
            }
        })
    })
    .unwrap_or_else(|error| panic!("platform probe failed: {error:?}"));
    assert_eq!(calls.get(), 2);
    assert!(probe.paths_resolved && probe.child_spawned_and_reaped);
    assert_eq!(probe.platform, std::env::consts::OS);
    assert_eq!(probe.arch, std::env::consts::ARCH);
    #[cfg(windows)]
    assert_eq!(probe.shell_dialect, "cmd");
    #[cfg(not(windows))]
    assert_eq!(probe.shell_dialect, "posix");
    assert_eq!(probe.toolchain_identity, "rustc 1.85.0");

    let failed = federation_probe_command_with("cmd.exe", &[], &canonical_cwd, |_, _, _| {
        Ok(probe_output(1, b""))
    })
    .unwrap_err();
    assert_eq!(failed.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(failed.message, "isolated platform probe child failed");

    let bad_utf8 = federation_probe_command_with("cmd.exe", &[], &canonical_cwd, |_, _, _| {
        Ok(probe_output(0, &[0xff, 0xfe]))
    })
    .unwrap_err();
    assert_eq!(bad_utf8.status, StatusCode::BAD_GATEWAY);
    assert_eq!(bad_utf8.message, "invalid platform probe output");

    let unexpected_wake = federation_platform_probe_with(&cwd, |program, _, _| {
        if program == "rustc" {
            Ok("rustc 1.85.0".to_owned())
        } else {
            Ok("UNEXPECTED".to_owned())
        }
    })
    .unwrap();
    assert!(unexpected_wake.paths_resolved);
    assert!(!unexpected_wake.child_spawned_and_reaped);
}

#[test]
fn federation_onboarding_platform_probe_keeps_optional_toolchain_observations() {
    let directory = fs::canonicalize(std::env::current_dir().unwrap()).unwrap();
    // A compiler is optional on an installed host. Exercise both fallback
    // causes without depending on PATH or a live rustup proxy's response time.
    for observed in [Some("rustc fixture-version"), Some(""), None] {
        let calls = std::cell::Cell::new(0);
        let probe = federation_platform_probe_with(&directory, |program, args, cwd| {
            assert_eq!(cwd, directory.as_path());
            let call = calls.get();
            calls.set(call + 1);
            match call {
                0 => {
                    #[cfg(windows)]
                    {
                        assert_eq!(program, "cmd.exe");
                        assert_eq!(args, &["/d", "/s", "/c", "echo TERMAL_PROBE_WAKE"]);
                    }
                    #[cfg(not(windows))]
                    {
                        assert_eq!(program, "/bin/sh");
                        assert_eq!(args, &["-c", "printf TERMAL_PROBE_WAKE"]);
                    }
                    Ok("TERMAL_PROBE_WAKE".to_owned())
                }
                1 => {
                    assert_eq!(program, "rustc");
                    assert_eq!(args, &["--version"]);
                    observed.map(str::to_owned).ok_or_else(|| {
                        ApiError::from_status(
                            StatusCode::SERVICE_UNAVAILABLE,
                            "fixture probe unavailable",
                        )
                    })
                }
                _ => panic!("unexpected additional platform probe"),
            }
        })
        .unwrap();
        assert_eq!(calls.get(), 2);
        assert!(probe.paths_resolved && probe.child_spawned_and_reaped);
        assert_eq!(
            probe.toolchain_identity,
            observed
                .filter(|text| !text.is_empty())
                .unwrap_or("unavailable")
        );
    }
}
