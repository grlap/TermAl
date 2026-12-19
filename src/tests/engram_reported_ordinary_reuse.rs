use super::*;

fn send_codex_msg(
    turn: &EOCheckedTurn,
    runtime: &SharedCodexRuntime,
    pending: &CodexPendingRequestMap,
    msg: &Value,
) {
    handle_shared_codex_app_server_message(
        msg,
        &turn.state,
        &runtime.runtime_id,
        pending,
        &runtime.sessions,
        &runtime.thread_sessions,
        &runtime.input_tx,
    )
    .expect("Codex message handled");
}

fn activate_codex_turn(turn: &EOCheckedTurn, runtime: &SharedCodexRuntime, turn_id: &str) -> u64 {
    let turn_gen = turn.record(|record| record.active_turn_generation);
    let mut sessions = runtime.sessions.lock().unwrap();
    let shared = sessions.get_mut(&turn.session_id).unwrap();
    shared.turn_id = Some(turn_id.to_owned());
    shared.turn_started = true;
    shared.turn_started_before_response = false;
    shared.turn_id_provisional = false;
    shared.completed_turn_id = None;
    shared.active_turn_generation = Some(turn_gen);
    shared.launch_calls = Default::default();
    shared.recorder = Default::default();
    turn_gen
}

fn mark_codex_turn_idle(turn: &EOCheckedTurn, runtime: &SharedCodexRuntime, completed_turn: &str) {
    let mut sessions = runtime.sessions.lock().unwrap();
    let shared = sessions.get_mut(&turn.session_id).unwrap();
    shared.turn_id = None;
    shared.turn_started = false;
    shared.turn_started_before_response = false;
    shared.turn_id_provisional = false;
    shared.completed_turn_id = Some(completed_turn.to_owned());
    shared.launch_calls = Default::default();
    shared.recorder = Default::default();
}

fn find_obs_id_for_gen(turn: &EOCheckedTurn, key: &str, turn_gen: u64) -> String {
    let inner = turn.state.inner.lock().unwrap();
    inner
        .test_run_observations
        .values()
        .find(|row| {
            row.tool_identity == sha256_hex(key.as_bytes()) && row.turn_generation == turn_gen
        })
        .unwrap_or_else(|| panic!("observation for key={key} gen={turn_gen}"))
        .execution_id
        .clone()
}

fn write_ordinary_focused_run_at(
    worktree: &FsPath,
    session_id: &str,
    run_id: &str,
    ts: &str,
) -> PathBuf {
    let worktree_cwd = cwd(worktree);
    let dir = prepare_ordinary_focused_run_dir(worktree, run_id);
    fs::write(
        dir.join("request.json"),
        serde_json::to_vec(&json!({
            "runId": run_id,
            "root": worktree_cwd,
            "owner": session_id,
            "full": false,
            "detached": false,
            "input": "worktree",
            "started": ts,
            "creatorPid": std::process::id(),
            "stages": [{"name": "focused", "command": "cargo", "args": ["test", "--lib"]}],
        }))
        .unwrap(),
    )
    .unwrap();
    fs::write(
        dir.join("results.json"),
        serde_json::to_vec(&json!({
            "runId": run_id,
            "state": "running",
            "stages": [{"name": "focused", "state": "unrun"}],
        }))
        .unwrap(),
    )
    .unwrap();
    dir
}

fn write_ordinary_focused_run(worktree: &FsPath, session_id: &str, run_id: &str) -> PathBuf {
    let ts = test_run_timestamp();
    write_ordinary_focused_run_at(worktree, session_id, run_id, &ts)
}

fn obs_started_at(turn: &EOCheckedTurn, exec_id: &str) -> String {
    let inner = turn.state.inner.lock().unwrap();
    inner.test_run_observations[exec_id]
        .summary
        .started_at
        .clone()
        .expect("observation started_at")
}

fn assert_obs_bound_run(turn: &EOCheckedTurn, exec_id: &str, expected_run_id: &str) {
    let actual = {
        let inner = turn.state.inner.lock().unwrap();
        inner.test_run_observations[exec_id]
            .artifact
            .as_ref()
            .map(|a| a.run_id.clone())
    };
    assert_eq!(
        actual.as_deref(),
        Some(expected_run_id),
        "expected observation `{exec_id}` to pre-bind run `{expected_run_id}`"
    );
}

fn prepare_ordinary_focused_run_dir(worktree: &FsPath, run_id: &str) -> PathBuf {
    let runs_root = EngramHost::run_artifact_directory(worktree)
        .expect("worktree exposes launcher run artifact directory");
    let dir = runs_root.join(run_id);
    fs::create_dir_all(&dir).unwrap();
    fs::canonicalize(dir).unwrap()
}

fn write_passed_ordinary_focused_run_at(
    worktree: &FsPath,
    session_id: &str,
    run_id: &str,
    command: &str,
    args: &[&str],
    runner: &str,
    ts: &str,
) -> PathBuf {
    let worktree_cwd = cwd(worktree);
    let dir = prepare_ordinary_focused_run_dir(worktree, run_id);
    let source_id = json!({
        "commit": "1111111111111111111111111111111111111111",
        "tree": "2222222222222222222222222222222222222222",
        "git_delta": {
            "sha256": "3333333333333333333333333333333333333333333333333333333333333333",
            "dirty": false,
            "gitlinks": []
        }
    });
    let mut stage_command = vec![
        worktree
            .join("bin")
            .join(command)
            .to_string_lossy()
            .into_owned(),
    ];
    stage_command.extend(args.iter().map(|arg| (*arg).to_owned()));
    fs::write(
        dir.join("request.json"),
        serde_json::to_vec(&json!({
            "runId": run_id,
            "root": worktree_cwd,
            "owner": session_id,
            "full": false,
            "detached": false,
            "input": "worktree",
            "started": ts,
            "creatorPid": std::process::id(),
            "sourceId": source_id,
            "stages": [{"name": "focused", "command": command, "args": args}],
        }))
        .unwrap(),
    )
    .unwrap();
    fs::write(
        dir.join("results.json"),
        serde_json::to_vec(&json!({
            "runId": run_id,
            "owner": session_id,
            "started": ts,
            "ended": ts,
            "state": "passed",
            "exitCode": 0,
            "sourceIdBefore": source_id,
            "sourceIdAfter": source_id,
            "stages": [{
                "name": "focused",
                "state": "passed",
                "code": 0,
                "command": stage_command,
                "cwd": worktree_cwd,
                "started": ts,
                "ended": ts,
                "tests": {
                    "runner": runner,
                    "passed": 3,
                    "failed": 0,
                    "ignored": 0
                }
            }],
        }))
        .unwrap(),
    )
    .unwrap();
    dir
}

fn write_passed_ordinary_focused_run(
    worktree: &FsPath,
    session_id: &str,
    run_id: &str,
    command: &str,
    args: &[&str],
    runner: &str,
) -> PathBuf {
    let ts = test_run_timestamp();
    write_passed_ordinary_focused_run_at(worktree, session_id, run_id, command, args, runner, &ts)
}

fn set_closed_replay_elapsed(
    runtime: &SharedCodexRuntime,
    session_id: &str,
    request_id: &str,
    elapsed: std::time::Duration,
) {
    let sessions = runtime.sessions.lock().unwrap();
    let shared = sessions
        .get(session_id)
        .expect("Codex session registered in runtime");
    let mut locked = shared.launch_calls.pending.lock().unwrap();
    assert_eq!(
        locked.closed_request.as_deref(),
        Some(request_id),
        "expected closed request `{request_id}` before injecting deterministic close age"
    );
    assert!(
        locked.closed_at.is_some(),
        "expected closed_at timestamp for `{request_id}`"
    );
    locked.closed_elapsed_override = Some((request_id.to_owned(), elapsed));
}

fn running_exec_ids(turn: &EOCheckedTurn, key: &str) -> Vec<Option<String>> {
    turn.record(|record| {
        record
            .engram
            .running_codex_tests
            .iter()
            .filter(|r| r.key == key)
            .map(|r| r.execution_id.clone())
            .collect()
    })
}

/// Core pure ordinary-to-ordinary collision fixture:
/// A carried in T1 + B active in T2 (shared key/command/cwd/root, no selected
/// launch), turnless no-locator terminal before T2 ends -> both settle Unknown
/// without exit code/output/credit, B's card finishes Error, BOTH exec_a and
/// exec_b markers are retained without duplicates, T2 close + idle duplicate +
/// non-terminal RUN A release nothing, exact terminal RUN A clears ONLY exec_a,
/// new C reusing key still detects B until exact terminal RUN B (or runtime
/// exit) releases exec_b.
#[test]
fn ordinary_reused_item_collision_retains_both_markers_until_exact_run_end_or_runtime_clear() {
    const FOCUSED_CMD: &str = "node scripts/test-launcher.mjs focused -- cargo test --lib";

    for clear_b_by_runtime_exit in [false, true] {
        let label = if clear_b_by_runtime_exit {
            "ordinary-reuse-collision-runtime-exit"
        } else {
            "ordinary-reuse-collision-exact-run-end"
        };
        let (turn, worktree) = two_turns(label);
        let worktree_cwd = cwd(&worktree);
        let root_key = engram_path_key(&fs::canonicalize(&worktree).unwrap());
        let runtime = shared_runtime(&turn);
        let pending = Arc::new(Mutex::new(HashMap::new()));

        let run_id_a = "test-aaaa1111-2222-4333-8444-aaaaaaaaaaaa";
        let run_id_b = "test-bbbb1111-2222-4333-8444-bbbbbbbbbbbb";
        let dir_a = write_ordinary_focused_run(&worktree, &turn.session_id, run_id_a);
        let dir_b = write_ordinary_focused_run(&worktree, &turn.session_id, run_id_b);

        // Turn 1 (A): ordinary focused launcher starts, emits RUN A in stream,
        // and outlives Turn 1 so it is carried.
        let gen_a = activate_codex_turn(&turn, &runtime, "turn-1-a");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-1-a",
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": FOCUSED_CMD },
                }
            }),
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/commandExecution/outputDelta",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-1-a",
                    "itemId": ITEM,
                    "delta": format!("RUN {}\n", dir_a.display()),
                }
            }),
        );
        turn.wait_for_snapshots();
        let exec_a = find_obs_id_for_gen(&turn, ITEM, gen_a);
        {
            let mut inner = turn.state.inner.lock().unwrap();
            let req = TestRunDisk::read(&dir_a, None).unwrap().request_identity;
            inner.test_run_observations.update(&exec_a, |row| {
                row.artifact = Some(TestRunObservedArtifact {
                    run_id: run_id_a.to_owned(),
                    run_directory: test_run_display_path(&dir_a),
                    request_identity: req,
                    terminal_digest: None,
                });
                row.clone()
            });
        }
        turn.finish();
        mark_codex_turn_idle(&turn, &runtime, "turn-1-a");
        assert_eq!(running_exec_ids(&turn, ITEM), vec![Some(exec_a.clone())]);

        // Turn 2 (B): active ordinary focused launcher reuses ITEM with same
        // command/cwd/root and binds RUN B.
        dispatch_next_turn(&turn);
        let gen_b = activate_codex_turn(&turn, &runtime, "turn-2-b");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-2-b",
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": FOCUSED_CMD },
                }
            }),
        );
        turn.wait_for_snapshots();
        let exec_b = find_obs_id_for_gen(&turn, ITEM, gen_b);
        assert_ne!(exec_a, exec_b);
        {
            let mut inner = turn.state.inner.lock().unwrap();
            let req = TestRunDisk::read(&dir_b, None).unwrap().request_identity;
            inner.test_run_observations.update(&exec_b, |row| {
                row.artifact = Some(TestRunObservedArtifact {
                    run_id: run_id_b.to_owned(),
                    run_directory: test_run_display_path(&dir_b),
                    request_identity: req,
                    terminal_digest: None,
                });
                row.clone()
            });
        }

        // Turnless terminal WITHOUT RUN locator arrives before Turn 2 ends.
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": FOCUSED_CMD,
                        "status": "completed",
                        "exitCode": 0,
                        "aggregatedOutput": PASSING,
                    },
                }
            }),
        );
        wait_for_carried_snapshots(&turn);
        turn.wait_for_snapshots();

        // Both observations settled Unknown with no exit_code and collision detail.
        {
            let inner = turn.state.inner.lock().unwrap();
            for (name, exec_id) in [("A", &exec_a), ("B", &exec_b)] {
                let row = &inner.test_run_observations[exec_id];
                assert_eq!(
                    row.summary.state,
                    TestRunState::Unknown,
                    "{label}: {name} must settle Unknown"
                );
                assert!(
                    row.summary.ended_at.is_some(),
                    "{label}: {name} must have ended_at"
                );
                assert_eq!(
                    row.summary.exit_code, None,
                    "{label}: {name} must have no exit_code"
                );
                assert!(
                    row.summary.error.is_some(),
                    "{label}: {name} must record collision error"
                );
            }
        }
        // Carried A and active B both ended Unknown (never Code(0)), B card Error,
        // B active call retired, and BOTH exec_a and exec_b retained in running_codex_tests.
        assert!(
            !runtime.sessions.lock().unwrap()[&turn.session_id]
                .launch_calls
                .has_active_call(ITEM),
            "{label}: B active call must retire on collision"
        );
        turn.record(|record| {
            assert_eq!(record.engram.carried_checks.len(), 1);
            let carried_end = record.engram.carried_checks[0]
                .check
                .end
                .as_ref()
                .expect("carried A must be ended Unknown");
            assert_eq!(carried_end.exit, EngramCommandExit::Unknown);
            assert!(!carried_end.showed_passing_tests);
            let active_end = record
                .engram
                .active_turn_checks
                .iter()
                .find(|c| c.key == ITEM)
                .and_then(|c| c.end.as_ref())
                .expect("active B must be ended Unknown");
            assert_eq!(active_end.exit, EngramCommandExit::Unknown);
            assert!(!active_end.showed_passing_tests);
            assert!(
                record.session.messages.iter().any(|m| {
                    matches!(
                        m,
                        Message::Command { command, status, output, .. }
                            if command == FOCUSED_CMD
                                && *status == CommandStatus::Error
                                && !output.contains(PASSING)
                    )
                }),
                "{label}: B command card must finish Error without ambiguous passing output"
            );
        });
        let markers = running_exec_ids(&turn, ITEM);
        assert_eq!(
            markers.len(),
            2,
            "{label}: both A and B markers must exist without duplicates: {markers:?}"
        );
        assert!(
            markers.contains(&Some(exec_a.clone())),
            "{label}: missing A marker: {markers:?}"
        );
        assert!(
            markers.contains(&Some(exec_b.clone())),
            "{label}: missing B marker: {markers:?}"
        );
        assert_no_automatic_credit(&turn);

        // Close Turn 2: no new carry for B; both markers remain.
        turn.finish();
        mark_codex_turn_idle(&turn, &runtime, "turn-2-b");
        let markers_after_t2 = running_exec_ids(&turn, ITEM);
        assert_eq!(
            markers_after_t2.len(),
            2,
            "{label}: T2 close must keep both markers: {markers_after_t2:?}"
        );
        assert!(markers_after_t2.contains(&Some(exec_a.clone())));
        assert!(markers_after_t2.contains(&Some(exec_b.clone())));

        // Idle duplicate without locator releases NOTHING.
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": FOCUSED_CMD,
                        "status": "completed",
                        "exitCode": 0,
                        "aggregatedOutput": PASSING,
                    },
                }
            }),
        );
        let markers_after_idle_dup = running_exec_ids(&turn, ITEM);
        assert_eq!(
            markers_after_idle_dup.len(),
            2,
            "{label}: idle no-locator duplicate must release nothing: {markers_after_idle_dup:?}"
        );

        // Non-terminal carrying RUN A releases NOTHING.
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": FOCUSED_CMD,
                        "status": "inProgress",
                        "aggregatedOutput": format!("RUN {}\n", dir_a.display()),
                    },
                }
            }),
        );
        assert_eq!(
            running_exec_ids(&turn, ITEM).len(),
            2,
            "{label}: non-terminal RUN A must release nothing"
        );

        // Exact terminal carrying RUN A clears ONLY exec_a; obs_a stays Unknown.
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": FOCUSED_CMD,
                        "status": "completed",
                        "exitCode": 0,
                        "aggregatedOutput": format!("RUN {}\n{PASSING}\n", dir_a.display()),
                    },
                }
            }),
        );
        assert_eq!(
            running_exec_ids(&turn, ITEM),
            vec![Some(exec_b.clone())],
            "{label}: exact RUN A terminal must release ONLY A and retain B"
        );
        {
            let inner = turn.state.inner.lock().unwrap();
            assert_eq!(
                inner.test_run_observations[&exec_a].summary.state,
                TestRunState::Unknown,
                "{label}: exact RUN A cleanup must never change A's Unknown verdict"
            );
            assert_eq!(inner.test_run_observations[&exec_a].summary.exit_code, None);
        }

        // Turn 3 (C): new ordinary command reusing ITEM in the protected root
        // must STILL detect B as overlapping.
        dispatch_next_turn(&turn);
        let gen_c = activate_codex_turn(&turn, &runtime, "turn-3-c");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-3-c",
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": SIZE_TEST },
                }
            }),
        );
        turn.wait_for_snapshots();
        let exec_c = find_obs_id_for_gen(&turn, ITEM, gen_c);
        turn.record(|record| {
            let current_rt = record.runtime.runtime_token();
            assert_eq!(
                engram_carried_running_key_for_execution(
                    &record.engram,
                    current_rt.as_ref(),
                    &root_key,
                    ITEM,
                    Some(&exec_c),
                ),
                Some(ITEM.to_owned()),
                "{label}: C reusing ITEM must still detect B's retained overlap marker"
            );
        });
        assert_overlapped_by(&turn, ITEM, ITEM);

        if clear_b_by_runtime_exit {
            let token = turn.record(|record| record.runtime.runtime_token().expect("runtime"));
            turn.state
                .handle_runtime_exit_if_matches(&turn.session_id, &token, Some("runtime exited"))
                .expect("runtime exit handled");
            assert!(
                running_exec_ids(&turn, ITEM).is_empty(),
                "{label}: runtime exit must clear B's retained marker"
            );
        } else {
            // Exact terminal carrying RUN B clears B while leaving active C intact.
            send_codex_msg(
                &turn,
                &runtime,
                &pending,
                &json!({
                    "method": "item/completed",
                    "params": {
                        "threadId": THREAD,
                        "item": {
                            "type": "commandExecution",
                            "id": ITEM,
                            "cwd": worktree_cwd,
                            "command": FOCUSED_CMD,
                            "status": "completed",
                            "exitCode": 0,
                            "aggregatedOutput": format!("RUN {}\n{PASSING}\n", dir_b.display()),
                        },
                    }
                }),
            );
            assert!(
                running_exec_ids(&turn, ITEM).is_empty(),
                "{label}: exact RUN B terminal must clear B's marker"
            );
            {
                let inner = turn.state.inner.lock().unwrap();
                assert_eq!(
                    inner.test_run_observations[&exec_b].summary.state,
                    TestRunState::Unknown
                );
                assert_eq!(
                    inner.test_run_observations[&exec_c].summary.state,
                    TestRunState::Running
                );
            }
            // C itself now completes cleanly.
            send_codex_msg(
                &turn,
                &runtime,
                &pending,
                &json!({
                    "method": "item/completed",
                    "params": {
                        "threadId": THREAD,
                        "turnId": "turn-3-c",
                        "item": {
                            "type": "commandExecution",
                            "id": ITEM,
                            "cwd": worktree_cwd,
                            "command": SIZE_TEST,
                            "status": "completed",
                            "exitCode": 0,
                            "aggregatedOutput": PASSING,
                        },
                    }
                }),
            );
            let inner = turn.state.inner.lock().unwrap();
            assert_eq!(
                inner.test_run_observations[&exec_c].summary.state,
                TestRunState::Passed
            );
        }
    }

    // Provisional-replay vs live-after-reply parity for exact RUN collision-
    // marker cleanup after deterministic eviction of Turn A's tag from both
    // bounded turn caches (`retired_turn_ids` cap 32 and
    // `codex_turn_generations` cap 256).
    let make_start_turn = |turn: &EOCheckedTurn,
                           runtime: &SharedCodexRuntime,
                           pending: &CodexPendingRequestMap,
                           worktree_cwd: &str,
                           prompt: &str| {
        dispatch_next_turn(turn);
        let turn_gen = turn.record(|record| record.active_turn_generation);
        let mut writer = Vec::new();
        handle_shared_codex_start_turn(
            &mut writer,
            pending,
            &turn.state,
            &runtime.runtime_id,
            &runtime.sessions,
            &runtime.thread_sessions,
            None,
            &turn.session_id,
            THREAD,
            None,
            CodexPromptCommand {
                active_turn_generation: turn_gen,
                approval_policy: CodexApprovalPolicy::Never,
                attachments: Vec::new(),
                cwd: worktree_cwd.to_owned(),
                model: "gpt-5.4".to_owned(),
                prompt: prompt.to_owned(),
                reasoning_effort: CodexReasoningEffort::Medium,
                service_tier: None,
                resume_thread_id: None,
                sandbox_mode: CodexSandboxMode::WorkspaceWrite,
                delivery_receipt: None,
            },
        )
        .expect("start_turn should arm pending request");
        let (req, tx) = take_pending_codex_request(pending);
        let done = register_codex_reply_waiter_done(&req);
        (turn_gen, req, tx, done)
    };
    let mut evicted_cleanup_outcomes = Vec::new();
    for (mode, reply_before_terminal) in [("provisional_replay", false), ("live_after_reply", true)]
    {
        let (turn, worktree) = two_turns(&format!("ordinary-reuse-collision-evicted-{mode}"));
        let worktree_cwd = cwd(&worktree);
        let runtime = shared_runtime(&turn);
        let pending = Arc::new(Mutex::new(HashMap::new()));
        let rt_token = turn.record(|record| record.runtime.runtime_token().expect("runtime"));

        let run_id_a = "test-aaaa1111-2222-4333-8444-aaaaaaaaaaaa";
        let run_id_b = "test-bbbb1111-2222-4333-8444-bbbbbbbbbbbb";
        let dir_a = write_ordinary_focused_run(&worktree, &turn.session_id, run_id_a);
        let dir_b = write_ordinary_focused_run(&worktree, &turn.session_id, run_id_b);

        // Turn 1 (A): ordinary focused launcher bound to RUN A, outlives turn.
        let gen_a = activate_codex_turn(&turn, &runtime, "turn-1-a");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-1-a",
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": FOCUSED_CMD },
                }
            }),
        );
        turn.wait_for_snapshots();
        let exec_a = find_obs_id_for_gen(&turn, ITEM, gen_a);
        {
            let mut inner = turn.state.inner.lock().unwrap();
            let req = TestRunDisk::read(&dir_a, None).unwrap().request_identity;
            inner.test_run_observations.update(&exec_a, |row| {
                row.artifact = Some(TestRunObservedArtifact {
                    run_id: run_id_a.to_owned(),
                    run_directory: test_run_display_path(&dir_a),
                    request_identity: req,
                    terminal_digest: None,
                });
                row.clone()
            });
        }
        turn.finish();
        mark_codex_turn_idle(&turn, &runtime, "turn-1-a");

        // Turn 2 (B): ordinary focused launcher reuses ITEM, binds RUN B, and
        // collides on a turnless no-locator terminal so both A and B retain
        // collision markers with Unknown verdict.
        dispatch_next_turn(&turn);
        let gen_b = activate_codex_turn(&turn, &runtime, "turn-2-b");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-2-b",
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": FOCUSED_CMD },
                }
            }),
        );
        turn.wait_for_snapshots();
        let exec_b = find_obs_id_for_gen(&turn, ITEM, gen_b);
        {
            let mut inner = turn.state.inner.lock().unwrap();
            let req = TestRunDisk::read(&dir_b, None).unwrap().request_identity;
            inner.test_run_observations.update(&exec_b, |row| {
                row.artifact = Some(TestRunObservedArtifact {
                    run_id: run_id_b.to_owned(),
                    run_directory: test_run_display_path(&dir_b),
                    request_identity: req,
                    terminal_digest: None,
                });
                row.clone()
            });
        }
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": FOCUSED_CMD,
                        "status": "completed",
                        "exitCode": 0,
                        "aggregatedOutput": PASSING,
                    }
                }
            }),
        );
        turn.finish();
        mark_codex_turn_idle(&turn, &runtime, "turn-2-b");
        let mut expected_both = vec![Some(exec_a.clone()), Some(exec_b.clone())];
        expected_both.sort();
        assert_eq!(
            running_exec_ids(&turn, ITEM),
            expected_both,
            "{mode}: both A and B must hold collision-retained markers before cleanup"
        );

        // Deterministically evict "turn-1-a" from BOTH bounded turn caches AND
        // evict both collision-retained executions from the 256-entry
        // `consumed_codex_terminal_executions` FIFO so exact bound `RUN`
        // cleanup must not be vetoed by each execution's own retained marker.
        for idx in 0..260u64 {
            let tid = format!("turn-evict-a-{idx}");
            turn.state.note_codex_turn_and_command_cwd(
                &turn.session_id,
                &rt_token,
                10_000 + idx,
                Some(&tid),
                None,
                None,
            );
            if idx < 40 {
                let mut sessions = runtime.sessions.lock().unwrap();
                let shared = sessions.get_mut(&turn.session_id).unwrap();
                shared.retired_turn_ids.push_back((THREAD.to_owned(), tid));
                while shared.retired_turn_ids.len() > 32 {
                    shared.retired_turn_ids.pop_front();
                }
            }
        }
        {
            let sessions = runtime.sessions.lock().unwrap();
            let shared = sessions.get(&turn.session_id).unwrap();
            assert!(
                !shared
                    .retired_turn_ids
                    .iter()
                    .any(|(_, id)| id == "turn-1-a"),
                "{mode}: turn-1-a must be evicted from retired_turn_ids"
            );
        }
        assert!(
            !turn.state.codex_turn_id_known_earlier_generation(
                &turn.session_id,
                &rt_token,
                "turn-1-a",
                None
            ),
            "{mode}: turn-1-a must be evicted from codex_turn_generations"
        );

        let results_only_terminal = json!({
            "method": "item/completed",
            "params": {
                "threadId": THREAD,
                "turnId": "turn-1-a",
                "item": {
                    "type": "commandExecution",
                    "id": ITEM,
                    "cwd": worktree_cwd,
                    "command": FOCUSED_CMD,
                    "status": "completed",
                    "exitCode": 0,
                    "aggregatedOutput": format!(
                        "PASS {run_id_a} exit=0\nresults: {}\n",
                        dir_a.join("results.json").display()
                    ),
                }
            }
        });
        let exact_run_a_terminal = json!({
            "method": "item/completed",
            "params": {
                "threadId": THREAD,
                "turnId": "turn-1-a",
                "item": {
                    "type": "commandExecution",
                    "id": ITEM,
                    "cwd": worktree_cwd,
                    "command": FOCUSED_CMD,
                    "status": "completed",
                    "exitCode": 0,
                    "aggregatedOutput": format!("RUN {}\n{PASSING}\n", dir_a.display()),
                }
            }
        });

        // Negative control: `results:` without literal `RUN` must NOT clear A's
        // collision marker on either side of successor confirmation.
        let (gen_neg, _req_neg, resp_neg_tx, waiter_neg_done) = make_start_turn(
            &turn,
            &runtime,
            &pending,
            &worktree_cwd,
            "Turn 3 negative control without RUN",
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({ "method": "turn/started", "params": { "threadId": THREAD, "turn": {} } }),
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": SIZE_TEST },
                }
            }),
        );
        turn.wait_for_snapshots();
        let exec_neg = find_obs_id_for_gen(&turn, ITEM, gen_neg);
        if !reply_before_terminal {
            send_codex_msg(&turn, &runtime, &pending, &results_only_terminal);
            assert_eq!(
                running_exec_ids(&turn, ITEM),
                expected_both,
                "{mode}: results-only terminal must not mutate markers before reply"
            );
            resp_neg_tx
                .send(Ok(json!({ "turn": { "id": "turn-3-neg" } })))
                .expect("send neg reply");
            recv_within_guard(&waiter_neg_done, "neg reply").expect("neg waiter");
        } else {
            resp_neg_tx
                .send(Ok(json!({ "turn": { "id": "turn-3-neg" } })))
                .expect("send neg live reply");
            recv_within_guard(&waiter_neg_done, "neg live reply").expect("neg waiter");
            send_codex_msg(&turn, &runtime, &pending, &results_only_terminal);
        }
        assert_eq!(
            running_exec_ids(&turn, ITEM),
            expected_both,
            "{mode}: results-only terminal without literal RUN must retain both markers"
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-3-neg",
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": SIZE_TEST,
                        "status": "completed",
                        "exitCode": 0,
                        "aggregatedOutput": PASSING,
                    }
                }
            }),
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "turn/completed",
                "params": { "threadId": THREAD, "turn": { "id": "turn-3-neg", "status": "completed" } },
            }),
        );
        {
            let inner = turn.state.inner.lock().unwrap();
            assert_eq!(
                inner.test_run_observations[&exec_neg].summary.state,
                TestRunState::Passed
            );
        }

        let dir_foreign = write_ordinary_focused_run(
            &worktree,
            &turn.session_id,
            "test-cccc1111-2222-4333-8444-cccccccccccc",
        );
        turn.record_mut(|record| {
            for idx in 0..256 {
                record
                    .engram
                    .mark_codex_terminal_consumed(&format!("fifo-evict-cleanup-{idx}"));
            }
            assert!(
                !record.engram.has_consumed_codex_terminal(&exec_a)
                    && !record.engram.has_consumed_codex_terminal(&exec_b),
                "{mode}: 256 subsequent FIFO entries must evict both A and B"
            );
        });
        // Negative control after FIFO eviction: a foreign/unbound RUN must NOT
        // clear either retained collision marker.
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": FOCUSED_CMD,
                        "status": "completed",
                        "exitCode": 0,
                        "aggregatedOutput": format!("RUN {}\n{PASSING}\n", dir_foreign.display()),
                    }
                }
            }),
        );
        assert_eq!(
            running_exec_ids(&turn, ITEM),
            expected_both,
            "{mode}: foreign RUN after FIFO eviction must not release any collision marker"
        );

        // Positive case: successor starts ID-less on ITEM; exact RUN A terminal
        // arrives before or after the successor's `turn/start` reply.
        let (gen_c, _req_c, resp_c_tx, waiter_c_done) = make_start_turn(
            &turn,
            &runtime,
            &pending,
            &worktree_cwd,
            "Turn 4 successor ID-less start",
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({ "method": "turn/started", "params": { "threadId": THREAD, "turn": {} } }),
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": SIZE_TEST },
                }
            }),
        );
        turn.wait_for_snapshots();
        let exec_c = find_obs_id_for_gen(&turn, ITEM, gen_c);
        if !reply_before_terminal {
            send_codex_msg(&turn, &runtime, &pending, &exact_run_a_terminal);
            // Zero premature mutation before successor confirms `turn/start`.
            assert_eq!(
                running_exec_ids(&turn, ITEM),
                expected_both,
                "{mode}: exact RUN A must not mutate markers before successor turn/start reply"
            );
            {
                let inner = turn.state.inner.lock().unwrap();
                assert_eq!(
                    inner.test_run_observations[&exec_c].summary.state,
                    TestRunState::Running
                );
            }
            resp_c_tx
                .send(Ok(json!({ "turn": { "id": "turn-4-c" } })))
                .expect("send C reply");
            recv_within_guard(&waiter_c_done, "C reply").expect("C waiter");
        } else {
            resp_c_tx
                .send(Ok(json!({ "turn": { "id": "turn-4-c" } })))
                .expect("send C live reply");
            recv_within_guard(&waiter_c_done, "C live reply").expect("C waiter");
            send_codex_msg(&turn, &runtime, &pending, &exact_run_a_terminal);
        }
        assert_eq!(
            running_exec_ids(&turn, ITEM),
            vec![Some(exec_b.clone())],
            "{mode}: exact RUN A after tag eviction must clear ONLY A and retain B"
        );
        let snapshot_after_cleanup = {
            let inner = turn.state.inner.lock().unwrap();
            let obs_a = &inner.test_run_observations[&exec_a];
            let obs_b = &inner.test_run_observations[&exec_b];
            let obs_c = &inner.test_run_observations[&exec_c];
            assert_eq!(
                obs_a.summary.state,
                TestRunState::Unknown,
                "{mode}: exact RUN A cleanup must preserve A's Unknown verdict"
            );
            assert_eq!(obs_a.summary.exit_code, None);
            assert_eq!(obs_b.summary.state, TestRunState::Unknown);
            assert_eq!(
                obs_c.summary.state,
                TestRunState::Running,
                "{mode}: successor C must stay Running untouched"
            );
            (
                obs_a.summary.state,
                obs_a.summary.exit_code,
                obs_b.summary.state,
                obs_c.summary.state,
            )
        };

        // Duplicate delivery of exact RUN A must be a complete no-op.
        send_codex_msg(&turn, &runtime, &pending, &exact_run_a_terminal);
        assert_eq!(
            running_exec_ids(&turn, ITEM),
            vec![Some(exec_b.clone())],
            "{mode}: duplicate exact RUN A must leave B's marker intact"
        );
        {
            let inner = turn.state.inner.lock().unwrap();
            assert_eq!(
                inner.test_run_observations[&exec_a].summary.state,
                TestRunState::Unknown
            );
            assert_eq!(
                inner.test_run_observations[&exec_c].summary.state,
                TestRunState::Running
            );
        }
        evicted_cleanup_outcomes
            .push((running_exec_ids(&turn, ITEM).len(), snapshot_after_cleanup));

        // Close Turn 4 (idle) and verify exact RUN B also clears B's marker
        // on the idle route after FIFO eviction while preserving Unknown.
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-4-c",
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": SIZE_TEST,
                        "status": "completed",
                        "exitCode": 0,
                        "aggregatedOutput": PASSING,
                    }
                }
            }),
        );
        turn.finish();
        mark_codex_turn_idle(&turn, &runtime, "turn-4-c");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": FOCUSED_CMD,
                        "status": "completed",
                        "exitCode": 0,
                        "aggregatedOutput": format!("RUN {}\n{PASSING}\n", dir_b.display()),
                    }
                }
            }),
        );
        assert!(
            running_exec_ids(&turn, ITEM).is_empty(),
            "{mode}: exact RUN B while idle after FIFO eviction must release B's marker"
        );
        {
            let inner = turn.state.inner.lock().unwrap();
            assert_eq!(
                inner.test_run_observations[&exec_b].summary.state,
                TestRunState::Unknown,
                "{mode}: idle exact RUN B cleanup after FIFO eviction must keep B Unknown"
            );
        }
    }
    assert_eq!(
        evicted_cleanup_outcomes[0], evicted_cleanup_outcomes[1],
        "provisional replay and live-after-reply exact RUN cleanup must match identically"
    );

    // Confirmed current-turn `status: "declined"` on B (same ITEM/command/cwd
    // while earlier ordinary A is still open): abandons ONLY B without
    // installing a collision marker for B, preserves A open and protected, and
    // lets A settle independently afterward. An unconfirmed (turnless)
    // `declined` must NOT take this shortcut.
    {
        let (turn, worktree) = two_turns("ordinary-reuse-confirmed-declined-b-preserves-a");
        let worktree_cwd = cwd(&worktree);
        let runtime = shared_runtime(&turn);
        let pending = Arc::new(Mutex::new(HashMap::new()));

        // Turn 1 (A): ordinary test starts and outlives Turn 1 (still open).
        let gen_a = activate_codex_turn(&turn, &runtime, "turn-dec-a");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-dec-a",
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": SIZE_TEST },
                }
            }),
        );
        turn.wait_for_snapshots();
        let exec_a = find_obs_id_for_gen(&turn, ITEM, gen_a);
        turn.finish();
        mark_codex_turn_idle(&turn, &runtime, "turn-dec-a");
        assert_eq!(running_exec_ids(&turn, ITEM), vec![Some(exec_a.clone())]);

        // Turn 2 (B): confirmed turn starts same command/cwd on reused ITEM,
        // then receives confirmed current-turn `status: "declined"`.
        dispatch_next_turn(&turn);
        let gen_b = activate_codex_turn(&turn, &runtime, "turn-dec-b");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-dec-b",
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": SIZE_TEST },
                }
            }),
        );
        turn.wait_for_snapshots();
        let exec_b = find_obs_id_for_gen(&turn, ITEM, gen_b);
        assert_ne!(exec_a, exec_b);

        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-dec-b",
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": SIZE_TEST,
                        "status": "declined",
                        "aggregatedOutput": "",
                    }
                }
            }),
        );
        turn.wait_for_snapshots();

        // B is abandoned with no marker and no credit; A stays open & protected.
        assert_eq!(
            running_exec_ids(&turn, ITEM),
            vec![Some(exec_a.clone())],
            "confirmed declined B must not install a running marker for B and must preserve A's marker"
        );
        turn.record(|record| {
            assert!(
                !record.engram.is_collision_retained_codex_execution(&exec_b),
                "declined B must never be collision-retained"
            );
            assert!(
                !record.engram.is_collision_retained_codex_execution(&exec_a),
                "A must stay an ordinary open execution, not collision-retained"
            );
            assert!(
                record
                    .engram
                    .active_turn_checks
                    .iter()
                    .all(|check| check.key != ITEM),
                "declined B check must be abandoned from active_turn_checks"
            );
            assert!(
                !record.engram.running_command_keys.contains_key(ITEM),
                "declined B must clear its current running_command_keys entry"
            );
            assert!(
                record
                    .engram
                    .carried_checks
                    .iter()
                    .any(|carried| carried.check.key == ITEM && carried.check.end.is_none()),
                "A's carried check must remain open while B is declined"
            );
            assert!(
                record
                    .engram
                    .unadmitted_active_turn
                    .as_ref()
                    .is_none_or(|active| active
                        .commands
                        .iter()
                        .filter(|c| c.tool_key == ITEM)
                        .all(|c| {
                            c.invocation_ended
                                && c.check.observed_result
                                    == EngramObservedCheckResult::Indeterminate
                        })),
                "declined B must never remain open or credited in unadmitted active turn"
            );
        });
        {
            let inner = turn.state.inner.lock().unwrap();
            assert_eq!(
                inner.test_run_observations[&exec_a].summary.state,
                TestRunState::Running,
                "A must stay Running untouched when B is declined"
            );
            assert!(
                inner.test_run_observations[&exec_b]
                    .summary
                    .ended_at
                    .is_some(),
                "declined B observation must end instead of staying Running"
            );
            assert_ne!(
                inner.test_run_observations[&exec_b].summary.state,
                TestRunState::Running,
                "declined B must not stay Running"
            );
            assert_ne!(
                inner.test_run_observations[&exec_b].summary.state,
                TestRunState::Passed,
                "declined B must never settle Passed"
            );
        }

        // Repeating B's confirmed current-turn declined frame before A finishes
        // must be idempotent (`AlreadyHandled`): zero second END, zero Unknown,
        // zero marker removal, and A must stay Running and protected.
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-dec-b",
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": SIZE_TEST,
                        "status": "declined",
                        "aggregatedOutput": "",
                    }
                }
            }),
        );
        turn.wait_for_snapshots();
        assert_eq!(
            running_exec_ids(&turn, ITEM),
            vec![Some(exec_a.clone())],
            "duplicate confirmed declined B must preserve A's running marker"
        );
        turn.record(|record| {
            assert!(
                record
                    .engram
                    .carried_checks
                    .iter()
                    .any(|carried| carried.check.key == ITEM && carried.check.end.is_none()),
                "duplicate confirmed declined B must leave A's carried check open"
            );
            assert!(
                !record.engram.is_collision_retained_codex_execution(&exec_b),
                "duplicate confirmed declined B must not install collision marker for B"
            );
        });
        {
            let inner = turn.state.inner.lock().unwrap();
            assert_eq!(
                inner.test_run_observations[&exec_a].summary.state,
                TestRunState::Running,
                "duplicate confirmed declined B must not settle A Unknown"
            );
        }

        // Turn 1's own completion now settles A independently to Passed.
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-dec-a",
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": SIZE_TEST,
                        "status": "completed",
                        "exitCode": 0,
                        "aggregatedOutput": PASSING,
                    }
                }
            }),
        );
        wait_for_carried_snapshots(&turn);
        assert!(
            running_exec_ids(&turn, ITEM).is_empty(),
            "A's independent completion must clear A's running marker"
        );
        {
            let inner = turn.state.inner.lock().unwrap();
            assert_eq!(
                inner.test_run_observations[&exec_a].summary.state,
                TestRunState::Passed,
                "A must settle Passed independently after B was declined"
            );
        }
    }
    // Negative control: unconfirmed (turnless) `status: "declined"` while both
    // A and B are open must NOT abandon B or leave A open as if proven.
    {
        let (turn, worktree) = two_turns("ordinary-reuse-turnless-declined-stays-collision");
        let worktree_cwd = cwd(&worktree);
        let runtime = shared_runtime(&turn);
        let pending = Arc::new(Mutex::new(HashMap::new()));

        let gen_a = activate_codex_turn(&turn, &runtime, "turn-tdec-a");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-tdec-a",
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": SIZE_TEST },
                }
            }),
        );
        turn.wait_for_snapshots();
        let exec_a = find_obs_id_for_gen(&turn, ITEM, gen_a);
        turn.finish();
        mark_codex_turn_idle(&turn, &runtime, "turn-tdec-a");

        dispatch_next_turn(&turn);
        let gen_b = activate_codex_turn(&turn, &runtime, "turn-tdec-b");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-tdec-b",
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": SIZE_TEST },
                }
            }),
        );
        turn.wait_for_snapshots();
        let exec_b = find_obs_id_for_gen(&turn, ITEM, gen_b);

        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": SIZE_TEST,
                        "status": "declined",
                        "aggregatedOutput": "",
                    }
                }
            }),
        );
        turn.wait_for_snapshots();
        let inner = turn.state.inner.lock().unwrap();
        assert_eq!(
            inner.test_run_observations[&exec_a].summary.state,
            TestRunState::Unknown,
            "unconfirmed turnless declined must still settle collision Unknown"
        );
        assert_eq!(
            inner.test_run_observations[&exec_b].summary.state,
            TestRunState::Unknown,
            "unconfirmed turnless declined must still settle B Unknown"
        );
    }
    // Contradictory launcher output deltas (`RUN` dir1 + `RUN` dir2, both with
    // and without a trailing newline on the second line) invalidate B's stream
    // capture (`observed_stream_status() == Contradictory`). A subsequent
    // confirmed current-turn `status: "declined"` with empty aggregate must NOT
    // abandon B or strip B's overlap protection; it must stay on the
    // conservative collision path retaining both markers.
    for unclosed_second_line in [false, true] {
        let label = if unclosed_second_line {
            "ordinary-reuse-contradictory-stream-declined-unclosed"
        } else {
            "ordinary-reuse-contradictory-stream-declined"
        };
        let (turn, worktree) = two_turns(label);
        let worktree_cwd = cwd(&worktree);
        let runtime = shared_runtime(&turn);
        let pending = Arc::new(Mutex::new(HashMap::new()));

        let run_id_b1 = "test-cccc1111-2222-4333-8444-cccccccccccc";
        let run_id_b2 = "test-dddd1111-2222-4333-8444-dddddddddddd";
        let dir_b1 = write_ordinary_focused_run(&worktree, &turn.session_id, run_id_b1);
        let dir_b2 = write_ordinary_focused_run(&worktree, &turn.session_id, run_id_b2);

        let gen_a = activate_codex_turn(&turn, &runtime, "turn-cdec-a");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-cdec-a",
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": FOCUSED_CMD },
                }
            }),
        );
        turn.wait_for_snapshots();
        let exec_a = find_obs_id_for_gen(&turn, ITEM, gen_a);
        turn.finish();
        mark_codex_turn_idle(&turn, &runtime, "turn-cdec-a");

        dispatch_next_turn(&turn);
        let gen_b = activate_codex_turn(&turn, &runtime, "turn-cdec-b");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-cdec-b",
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": FOCUSED_CMD },
                }
            }),
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/commandExecution/outputDelta",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-cdec-b",
                    "itemId": ITEM,
                    "delta": format!("RUN {}\n", dir_b1.display()),
                }
            }),
        );
        let second_delta = if unclosed_second_line {
            format!("RUN {}", dir_b2.display())
        } else {
            format!("RUN {}\n", dir_b2.display())
        };
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/commandExecution/outputDelta",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-cdec-b",
                    "itemId": ITEM,
                    "delta": second_delta,
                }
            }),
        );
        turn.wait_for_snapshots();
        let exec_b = find_obs_id_for_gen(&turn, ITEM, gen_b);

        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-cdec-b",
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": FOCUSED_CMD,
                        "status": "declined",
                        "aggregatedOutput": "",
                    }
                }
            }),
        );
        turn.wait_for_snapshots();

        let mut expected_both = vec![Some(exec_a.clone()), Some(exec_b.clone())];
        expected_both.sort();
        assert_eq!(
            running_exec_ids(&turn, ITEM),
            expected_both,
            "contradictory RUN deltas followed by empty declined must retain both overlap markers (unclosed={unclosed_second_line})"
        );
        turn.record(|record| {
            assert!(
                record.engram.is_collision_retained_codex_execution(&exec_b),
                "B must stay collision-retained after contradictory RUN stream + declined (unclosed={unclosed_second_line})"
            );
            assert!(
                record.engram.is_collision_retained_codex_execution(&exec_a),
                "A must stay collision-retained after contradictory RUN stream + declined (unclosed={unclosed_second_line})"
            );
        });
        {
            let inner = turn.state.inner.lock().unwrap();
            assert_eq!(
                inner.test_run_observations[&exec_a].summary.state,
                TestRunState::Unknown,
                "A must settle Unknown on conservative collision path (unclosed={unclosed_second_line})"
            );
            assert_eq!(
                inner.test_run_observations[&exec_b].summary.state,
                TestRunState::Unknown,
                "B must settle Unknown on conservative collision path (unclosed={unclosed_second_line})"
            );
        }
    }
    // Positive control for launcher commands: a clean empty stream capture for
    // foreground launcher B allows confirmed current-turn `declined` (and an
    // identical duplicate) to abandon only B while keeping A open and protected.
    {
        let (turn, worktree) = two_turns("ordinary-reuse-clean-launcher-declined-and-dup");
        let worktree_cwd = cwd(&worktree);
        let runtime = shared_runtime(&turn);
        let pending = Arc::new(Mutex::new(HashMap::new()));

        let run_id_a = "test-eeee1111-2222-4333-8444-eeeeeeeeeeee";
        let dir_a = write_ordinary_focused_run(&worktree, &turn.session_id, run_id_a);

        let gen_a = activate_codex_turn(&turn, &runtime, "turn-ldec-a");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-ldec-a",
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": FOCUSED_CMD },
                }
            }),
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/commandExecution/outputDelta",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-ldec-a",
                    "itemId": ITEM,
                    "delta": format!("RUN {}\n", dir_a.display()),
                }
            }),
        );
        turn.wait_for_snapshots();
        let exec_a = find_obs_id_for_gen(&turn, ITEM, gen_a);
        turn.finish();
        mark_codex_turn_idle(&turn, &runtime, "turn-ldec-a");

        dispatch_next_turn(&turn);
        let gen_b = activate_codex_turn(&turn, &runtime, "turn-ldec-b");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-ldec-b",
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": FOCUSED_CMD },
                }
            }),
        );
        turn.wait_for_snapshots();
        let exec_b = find_obs_id_for_gen(&turn, ITEM, gen_b);

        let decline_b = json!({
            "method": "item/completed",
            "params": {
                "threadId": THREAD,
                "turnId": "turn-ldec-b",
                "item": {
                    "type": "commandExecution",
                    "id": ITEM,
                    "cwd": worktree_cwd,
                    "command": FOCUSED_CMD,
                    "status": "declined",
                    "aggregatedOutput": "",
                }
            }
        });
        send_codex_msg(&turn, &runtime, &pending, &decline_b);
        turn.wait_for_snapshots();
        send_codex_msg(&turn, &runtime, &pending, &decline_b);
        turn.wait_for_snapshots();

        assert_eq!(
            running_exec_ids(&turn, ITEM),
            vec![Some(exec_a.clone())],
            "clean launcher decline + duplicate must drop only B and keep A's marker"
        );
        {
            let inner = turn.state.inner.lock().unwrap();
            assert_eq!(
                inner.test_run_observations[&exec_a].summary.state,
                TestRunState::Running,
                "A must stay Running after clean launcher decline + duplicate"
            );
            assert!(
                inner.test_run_observations[&exec_b]
                    .summary
                    .ended_at
                    .is_some(),
                "declined launcher B must be ended"
            );
        }
    }
    // Two open earlier executions (A and B) + duplicate confirmed current-turn
    // `declined` C: repeating C's confirmed decline must return AlreadyHandled
    // BEFORE Step 2 (`open_earlier_count >= 2` Collision), leaving both A and B
    // open, non-collision-retained, and independently settleable.
    {
        let (turn, worktree) = two_turns("ordinary-reuse-two-earlier-dup-declined");
        let worktree_cwd = cwd(&worktree);
        let runtime = shared_runtime(&turn);
        let pending = Arc::new(Mutex::new(HashMap::new()));

        let gen_a = activate_codex_turn(&turn, &runtime, "turn-2e-a");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-2e-a",
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": SIZE_TEST },
                }
            }),
        );
        turn.wait_for_snapshots();
        let exec_a = find_obs_id_for_gen(&turn, ITEM, gen_a);
        turn.finish();
        mark_codex_turn_idle(&turn, &runtime, "turn-2e-a");

        dispatch_next_turn(&turn);
        let gen_b = activate_codex_turn(&turn, &runtime, "turn-2e-b");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-2e-b",
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": SIZE_TEST },
                }
            }),
        );
        turn.wait_for_snapshots();
        let exec_b = find_obs_id_for_gen(&turn, ITEM, gen_b);
        turn.finish();
        mark_codex_turn_idle(&turn, &runtime, "turn-2e-b");

        dispatch_next_turn(&turn);
        let gen_c = activate_codex_turn(&turn, &runtime, "turn-2e-c");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-2e-c",
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": SIZE_TEST },
                }
            }),
        );
        turn.wait_for_snapshots();
        let exec_c = find_obs_id_for_gen(&turn, ITEM, gen_c);

        let decline_c = json!({
            "method": "item/completed",
            "params": {
                "threadId": THREAD,
                "turnId": "turn-2e-c",
                "item": {
                    "type": "commandExecution",
                    "id": ITEM,
                    "cwd": worktree_cwd,
                    "command": SIZE_TEST,
                    "status": "declined",
                    "aggregatedOutput": "",
                }
            }
        });
        send_codex_msg(&turn, &runtime, &pending, &decline_c);
        turn.wait_for_snapshots();
        send_codex_msg(&turn, &runtime, &pending, &decline_c);
        turn.wait_for_snapshots();
        // Turnless, locatorless repeats of C while both A and B are still open
        // must drop as Ambiguous ahead of Step 2 Collision without settling A/B.
        for turnless_repeat in [
            json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": SIZE_TEST,
                        "status": "declined",
                        "aggregatedOutput": "",
                    }
                }
            }),
            json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": SIZE_TEST,
                        "status": "completed",
                        "exitCode": 0,
                        "aggregatedOutput": "",
                    }
                }
            }),
        ] {
            send_codex_msg(&turn, &runtime, &pending, &turnless_repeat);
            turn.wait_for_snapshots();
        }

        let mut actual_ab = running_exec_ids(&turn, ITEM);
        actual_ab.sort();
        let mut expected_ab = vec![Some(exec_a.clone()), Some(exec_b.clone())];
        expected_ab.sort();
        assert_eq!(
            actual_ab, expected_ab,
            "duplicate confirmed declined C with two open earlier runs must preserve A and B markers"
        );
        turn.record(|record| {
            assert!(
                !record.engram.is_collision_retained_codex_execution(&exec_a)
                    && !record.engram.is_collision_retained_codex_execution(&exec_b)
                    && !record.engram.is_collision_retained_codex_execution(&exec_c),
                "duplicate confirmed declined C must not mark A, B, or C collision-retained"
            );
        });
        {
            let inner = turn.state.inner.lock().unwrap();
            assert_eq!(
                inner.test_run_observations[&exec_a].summary.state,
                TestRunState::Running,
                "A must stay Running after duplicate confirmed declined C"
            );
            assert_eq!(
                inner.test_run_observations[&exec_b].summary.state,
                TestRunState::Running,
                "B must stay Running after duplicate confirmed declined C"
            );
        }

        // Both A and B still settle independently via their own explicit turns.
        for (turn_tag, expected_exec) in [("turn-2e-a", &exec_a), ("turn-2e-b", &exec_b)] {
            send_codex_msg(
                &turn,
                &runtime,
                &pending,
                &json!({
                    "method": "item/completed",
                    "params": {
                        "threadId": THREAD,
                        "turnId": turn_tag,
                        "item": {
                            "type": "commandExecution",
                            "id": ITEM,
                            "cwd": worktree_cwd,
                            "command": SIZE_TEST,
                            "status": "completed",
                            "exitCode": 0,
                            "aggregatedOutput": PASSING,
                        }
                    }
                }),
            );
            wait_for_carried_snapshots(&turn);
            let inner = turn.state.inner.lock().unwrap();
            assert_eq!(
                inner.test_run_observations[expected_exec].summary.state,
                TestRunState::Passed,
                "{turn_tag} must settle Passed independently after duplicate declined C"
            );
        }
        assert!(
            running_exec_ids(&turn, ITEM).is_empty(),
            "independent completions of A and B must clear all running markers"
        );
    }
    // Matched rejected turnless launcher delta before confirmed empty declined
    // must refuse CleanEmpty (retaining both overlap markers), while leaving
    // normal non-declined terminal settlement and foreign/empty delta controls
    // unaffected.
    {
        // (a) Matched turnless delta -> empty confirmed declined -> collision.
        let (turn, worktree) = two_turns("ordinary-reuse-turnless-delta-refuses-declined");
        let worktree_cwd = cwd(&worktree);
        let runtime = shared_runtime(&turn);
        let pending = Arc::new(Mutex::new(HashMap::new()));

        let gen_a = activate_codex_turn(&turn, &runtime, "turn-td-a");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-td-a",
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": FOCUSED_CMD },
                }
            }),
        );
        turn.wait_for_snapshots();
        let exec_a = find_obs_id_for_gen(&turn, ITEM, gen_a);
        turn.finish();
        mark_codex_turn_idle(&turn, &runtime, "turn-td-a");

        dispatch_next_turn(&turn);
        let gen_b = activate_codex_turn(&turn, &runtime, "turn-td-b");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-td-b",
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": FOCUSED_CMD },
                }
            }),
        );
        // Turnless delta matching thread + itemId is rejected by attribution
        // guard on Measured capture, so it must strip CleanEmpty certainty even
        // for neutral payload content (`noise\n`).
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/commandExecution/outputDelta",
                "params": {
                    "threadId": THREAD,
                    "itemId": ITEM,
                    "delta": "noise\n",
                }
            }),
        );
        turn.wait_for_snapshots();
        let exec_b = find_obs_id_for_gen(&turn, ITEM, gen_b);

        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-td-b",
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": FOCUSED_CMD,
                        "status": "declined",
                        "aggregatedOutput": "",
                    }
                }
            }),
        );
        turn.wait_for_snapshots();

        let mut actual_both = running_exec_ids(&turn, ITEM);
        actual_both.sort();
        let mut expected_both = vec![Some(exec_a.clone()), Some(exec_b.clone())];
        expected_both.sort();
        assert_eq!(
            actual_both, expected_both,
            "rejected turnless delta must keep B on conservative collision path with both markers"
        );
        turn.record(|record| {
            assert!(
                record.engram.is_collision_retained_codex_execution(&exec_b),
                "B must stay collision-retained after rejected turnless delta + declined"
            );
        });
    }
    {
        // (b) Ordinary terminal control after a rejected turnless delta: B
        // still settles normally via its own tagged RUN + completed terminal
        // while A stays Running.
        let (turn, worktree) = two_turns("ordinary-reuse-turnless-delta-normal-terminal-control");
        let worktree_cwd = cwd(&worktree);
        let runtime = shared_runtime(&turn);
        let pending = Arc::new(Mutex::new(HashMap::new()));
        let run_id_a = "test-1111aaaa-2222-4333-8444-111111111111";
        let run_id_b = "test-2222bbbb-2222-4333-8444-222222222222";
        let dir_a = write_ordinary_focused_run(&worktree, &turn.session_id, run_id_a);
        let dir_b = write_ordinary_focused_run(&worktree, &turn.session_id, run_id_b);

        let gen_a = activate_codex_turn(&turn, &runtime, "turn-tdn-a");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-tdn-a",
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": FOCUSED_CMD },
                }
            }),
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/commandExecution/outputDelta",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-tdn-a",
                    "itemId": ITEM,
                    "delta": format!("RUN {}\n", dir_a.display()),
                }
            }),
        );
        turn.wait_for_snapshots();
        let exec_a = find_obs_id_for_gen(&turn, ITEM, gen_a);
        turn.finish();
        mark_codex_turn_idle(&turn, &runtime, "turn-tdn-a");

        dispatch_next_turn(&turn);
        let gen_b = activate_codex_turn(&turn, &runtime, "turn-tdn-b");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-tdn-b",
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": FOCUSED_CMD },
                }
            }),
        );
        // Rejected turnless delta must NOT globally invalidate capture for a
        // normal non-declined terminal.
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/commandExecution/outputDelta",
                "params": {
                    "threadId": THREAD,
                    "itemId": ITEM,
                    "delta": "noise\n",
                }
            }),
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/commandExecution/outputDelta",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-tdn-b",
                    "itemId": ITEM,
                    "delta": format!("RUN {}\n", dir_b.display()),
                }
            }),
        );
        turn.wait_for_snapshots();
        let exec_b = find_obs_id_for_gen(&turn, ITEM, gen_b);

        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-tdn-b",
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": FOCUSED_CMD,
                        "status": "completed",
                        "exitCode": 0,
                        "aggregatedOutput": format!("RUN {}\nPASS {run_id_b} exit=0\n", dir_b.display()),
                    }
                }
            }),
        );
        turn.wait_for_snapshots();
        assert_eq!(
            running_exec_ids(&turn, ITEM),
            vec![Some(exec_a.clone())],
            "normal B completion after rejected turnless delta must settle only B and preserve A"
        );
        {
            let inner = turn.state.inner.lock().unwrap();
            assert_eq!(
                inner.test_run_observations[&exec_a].summary.state,
                TestRunState::Running,
                "A must stay Running when normal B settles after rejected turnless delta"
            );
            assert_eq!(
                inner.test_run_observations[&exec_b].summary.state,
                TestRunState::Passed,
                "B must settle Passed normally after rejected turnless delta"
            );
        }
    }
    {
        // (c) Foreign/empty delta controls must NOT strip CleanEmpty certainty.
        let (turn, worktree) = two_turns("ordinary-reuse-foreign-delta-clean-declined-control");
        let worktree_cwd = cwd(&worktree);
        let runtime = shared_runtime(&turn);
        let pending = Arc::new(Mutex::new(HashMap::new()));

        let gen_a = activate_codex_turn(&turn, &runtime, "turn-tdf-a");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-tdf-a",
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": FOCUSED_CMD },
                }
            }),
        );
        turn.wait_for_snapshots();
        let exec_a = find_obs_id_for_gen(&turn, ITEM, gen_a);
        turn.finish();
        mark_codex_turn_idle(&turn, &runtime, "turn-tdf-a");

        dispatch_next_turn(&turn);
        let gen_b = activate_codex_turn(&turn, &runtime, "turn-tdf-b");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-tdf-b",
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": FOCUSED_CMD },
                }
            }),
        );
        // Foreign thread, foreign key, explicit earlier turn, and empty turnless delta:
        for foreign in [
            json!({
                "method": "item/commandExecution/outputDelta",
                "params": { "threadId": "other-thread", "itemId": ITEM, "delta": "RUN /x\n" }
            }),
            json!({
                "method": "item/commandExecution/outputDelta",
                "params": { "threadId": THREAD, "itemId": "other-item", "delta": "RUN /x\n" }
            }),
            json!({
                "method": "item/commandExecution/outputDelta",
                "params": { "threadId": THREAD, "turnId": "turn-tdf-a", "itemId": ITEM, "delta": "RUN /x\n" }
            }),
            json!({
                "method": "item/commandExecution/outputDelta",
                "params": { "threadId": THREAD, "itemId": ITEM, "delta": "" }
            }),
        ] {
            send_codex_msg(&turn, &runtime, &pending, &foreign);
        }
        turn.wait_for_snapshots();
        let exec_b = find_obs_id_for_gen(&turn, ITEM, gen_b);

        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-tdf-b",
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": FOCUSED_CMD,
                        "status": "declined",
                        "aggregatedOutput": "",
                    }
                }
            }),
        );
        turn.wait_for_snapshots();
        assert_eq!(
            running_exec_ids(&turn, ITEM),
            vec![Some(exec_a.clone())],
            "foreign and empty deltas must not strip CleanEmpty for confirmed declined B"
        );
        let inner = turn.state.inner.lock().unwrap();
        assert_eq!(
            inner.test_run_observations[&exec_a].summary.state,
            TestRunState::Running
        );
        assert!(
            inner.test_run_observations[&exec_b]
                .summary
                .ended_at
                .is_some()
        );
    }
    // Single-delta bare unfinished locator prefixes (`RUN `, `  RUN `,
    // `STARTED `, `results: `) with no newline and `saw_run == false` must NOT
    // classify as CleanEmpty when confirmed empty declined arrives.
    for (idx, bare_prefix) in ["RUN ", "  RUN ", "STARTED ", "results: "]
        .into_iter()
        .enumerate()
    {
        let (turn, worktree) = two_turns(&format!("ordinary-reuse-bare-prefix-{idx}"));
        let worktree_cwd = cwd(&worktree);
        let runtime = shared_runtime(&turn);
        let pending = Arc::new(Mutex::new(HashMap::new()));

        let gen_a = activate_codex_turn(&turn, &runtime, "turn-bp-a");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-bp-a",
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": FOCUSED_CMD },
                }
            }),
        );
        turn.wait_for_snapshots();
        let exec_a = find_obs_id_for_gen(&turn, ITEM, gen_a);
        turn.finish();
        mark_codex_turn_idle(&turn, &runtime, "turn-bp-a");

        dispatch_next_turn(&turn);
        let gen_b = activate_codex_turn(&turn, &runtime, "turn-bp-b");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-bp-b",
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": FOCUSED_CMD },
                }
            }),
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/commandExecution/outputDelta",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-bp-b",
                    "itemId": ITEM,
                    "delta": bare_prefix,
                }
            }),
        );
        turn.wait_for_snapshots();
        let exec_b = find_obs_id_for_gen(&turn, ITEM, gen_b);

        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-bp-b",
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": FOCUSED_CMD,
                        "status": "declined",
                        "aggregatedOutput": "",
                    }
                }
            }),
        );
        turn.wait_for_snapshots();

        let mut actual_both = running_exec_ids(&turn, ITEM);
        actual_both.sort();
        let mut expected_both = vec![Some(exec_a.clone()), Some(exec_b.clone())];
        expected_both.sort();
        assert_eq!(
            actual_both, expected_both,
            "bare unfinished prefix `{bare_prefix}` must refuse CleanEmpty and retain both collision markers"
        );
        turn.record(|record| {
            assert!(
                record.engram.is_collision_retained_codex_execution(&exec_b),
                "B must stay collision-retained after bare prefix `{bare_prefix}` + declined"
            );
        });
    }
    // M1: Locatorless B-tagged completion mirror of an already-settled active
    // execution B (same ITEM, command, cwd, exitCode) must return AlreadyHandled
    // ahead of Step 4 (`EarlierUniqueNoLocator`) even after the retired-call
    // table saturates and drops B's retirement record, leaving carried A
    // untouched until A's own terminal settles A once; a contradictory exitCode
    // on that locatorless B-tagged frame must never blindly attribute to A or
    // release A's overlap protection.
    for (retired_saturated, contradictory_mirror_exit) in
        [(false, false), (false, true), (true, false), (true, true)]
    {
        let label = format!(
            "ordinary-reuse-locatorless-mirror-{}-{}",
            if retired_saturated {
                "saturated"
            } else {
                "normal"
            },
            if contradictory_mirror_exit {
                "contradictory-exit"
            } else {
                "exact-idempotent"
            }
        );
        let (turn, worktree) = two_turns(&label);
        let worktree_cwd = cwd(&worktree);
        let runtime = shared_runtime(&turn);
        let pending = Arc::new(Mutex::new(HashMap::new()));

        let run_id_a = "test-3333aaaa-2222-4333-8444-333333333333";
        let run_id_b = "test-4444bbbb-2222-4333-8444-444444444444";
        let dir_a = write_ordinary_focused_run(&worktree, &turn.session_id, run_id_a);
        let dir_b = write_ordinary_focused_run(&worktree, &turn.session_id, run_id_b);

        let gen_a = activate_codex_turn(&turn, &runtime, "turn-mir-a");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-mir-a",
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": FOCUSED_CMD },
                }
            }),
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/commandExecution/outputDelta",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-mir-a",
                    "itemId": ITEM,
                    "delta": format!("RUN {}\n", dir_a.display()),
                }
            }),
        );
        turn.wait_for_snapshots();
        let exec_a = find_obs_id_for_gen(&turn, ITEM, gen_a);
        turn.finish();
        mark_codex_turn_idle(&turn, &runtime, "turn-mir-a");

        dispatch_next_turn(&turn);
        let gen_b = activate_codex_turn(&turn, &runtime, "turn-mir-b");
        if retired_saturated {
            {
                let mut sessions = runtime.sessions.lock().unwrap();
                sessions
                    .get_mut(&turn.session_id)
                    .expect("shared codex session")
                    .launch_calls
                    .set_retired_limit_for_test(1);
            }
            send_codex_msg(
                &turn,
                &runtime,
                &pending,
                &json!({
                    "method": "item/started",
                    "params": {
                        "threadId": THREAD,
                        "turnId": "turn-mir-b",
                        "item": { "type": "commandExecution", "id": "item-fill-retired", "cwd": worktree_cwd, "command": "echo fill" },
                    }
                }),
            );
            send_codex_msg(
                &turn,
                &runtime,
                &pending,
                &json!({
                    "method": "item/completed",
                    "params": {
                        "threadId": THREAD,
                        "turnId": "turn-mir-b",
                        "item": {
                            "type": "commandExecution",
                            "id": "item-fill-retired",
                            "cwd": worktree_cwd,
                            "command": "echo fill",
                            "status": "completed",
                            "exitCode": 0,
                            "aggregatedOutput": "fill\n",
                        }
                    }
                }),
            );
        }
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-mir-b",
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": FOCUSED_CMD },
                }
            }),
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/commandExecution/outputDelta",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-mir-b",
                    "itemId": ITEM,
                    "delta": format!("RUN {}\n", dir_b.display()),
                }
            }),
        );
        turn.wait_for_snapshots();
        let exec_b = find_obs_id_for_gen(&turn, ITEM, gen_b);

        // B settles cleanly with its own RUN B terminal while A stays carried.
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-mir-b",
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": FOCUSED_CMD,
                        "status": "completed",
                        "exitCode": 0,
                        "aggregatedOutput": format!("RUN {}\nPASS {run_id_b} exit=0\n", dir_b.display()),
                    }
                }
            }),
        );
        turn.wait_for_snapshots();
        assert_eq!(running_exec_ids(&turn, ITEM), vec![Some(exec_a.clone())]);

        // Deliver a B-tagged locatorless completion mirror while B's turn is
        // still active (exact exit 0 vs contradictory exit 1).
        let mirror_exit = if contradictory_mirror_exit { 1 } else { 0 };
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-mir-b",
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": FOCUSED_CMD,
                        "status": "completed",
                        "exitCode": mirror_exit,
                        "aggregatedOutput": "",
                    }
                }
            }),
        );
        turn.wait_for_snapshots();

        assert_eq!(
            running_exec_ids(&turn, ITEM),
            vec![Some(exec_a.clone())],
            "locatorless B-tagged mirror must never remove A's running marker (contradictory={contradictory_mirror_exit})"
        );
        if !contradictory_mirror_exit {
            {
                let inner = turn.state.inner.lock().unwrap();
                assert_eq!(
                    inner.test_run_observations[&exec_a].summary.state,
                    TestRunState::Running,
                    "exact locatorless B mirror must leave A Running untouched"
                );
                assert_eq!(
                    inner.test_run_observations[&exec_b].summary.state,
                    TestRunState::Passed,
                    "B must stay Passed after locatorless B mirror"
                );
            }
            // Turn A's own terminal now settles A cleanly once.
            send_codex_msg(
                &turn,
                &runtime,
                &pending,
                &json!({
                    "method": "item/completed",
                    "params": {
                        "threadId": THREAD,
                        "turnId": "turn-mir-a",
                        "item": {
                            "type": "commandExecution",
                            "id": ITEM,
                            "cwd": worktree_cwd,
                            "command": FOCUSED_CMD,
                            "status": "completed",
                            "exitCode": 0,
                            "aggregatedOutput": format!("RUN {}\nPASS {run_id_a} exit=0\n", dir_a.display()),
                        }
                    }
                }),
            );
            wait_for_carried_snapshots(&turn);
            assert!(
                running_exec_ids(&turn, ITEM).is_empty(),
                "A's own terminal must clear A's running marker after B mirror"
            );
            let inner = turn.state.inner.lock().unwrap();
            assert_eq!(
                inner.test_run_observations[&exec_a].summary.state,
                TestRunState::Passed,
                "A must settle Passed once on its own terminal after B mirror"
            );
        } else {
            turn.record(|record| {
                assert!(
                    record.engram.is_collision_retained_codex_execution(&exec_a),
                    "contradictory locatorless B-tagged exit must retain A's overlap protection instead of blindly settling A"
                );
            });
            let inner = turn.state.inner.lock().unwrap();
            assert_eq!(
                inner.test_run_observations[&exec_a].summary.state,
                TestRunState::Unknown,
                "contradictory locatorless B-tagged exit must settle A conservatively Unknown, not Failed"
            );
        }
    }
    // Unconfirmed (turnless or provisional-tagged) locatorless mirror after B
    // already settled — on both active and idle (`!turn_started`) routes — must
    // drop as `Ambiguous`/`DropNoOp` ahead of earlier-count fallbacks, leaving
    // A and its overlap marker unchanged (zero credit, no protection-period
    // reset); a subsequent proven RUN A terminal settles A cleanly once, and
    // without any further frame the existing bounded runtime-exit path settles
    // both A's carried check and its observation to Unknown.
    for variant in [
        "active_proven_a",
        "active_runtime_exit",
        "idle_after_b_turn_completed",
        "provisional_tagged_duplicate",
    ] {
        let label = format!("ordinary-reuse-unconfirmed-mirror-{variant}");
        let (turn, worktree) = two_turns(&label);
        let worktree_cwd = cwd(&worktree);
        let runtime = shared_runtime(&turn);
        let pending = Arc::new(Mutex::new(HashMap::new()));

        let run_id_a = "test-3333cccc-2222-4333-8444-333333333333";
        let run_id_b = "test-4444dddd-2222-4333-8444-444444444444";
        let dir_a = write_ordinary_focused_run(&worktree, &turn.session_id, run_id_a);
        let dir_b = write_ordinary_focused_run(&worktree, &turn.session_id, run_id_b);

        let gen_a = activate_codex_turn(&turn, &runtime, "turn-tm-a");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-tm-a",
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": FOCUSED_CMD },
                }
            }),
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/commandExecution/outputDelta",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-tm-a",
                    "itemId": ITEM,
                    "delta": format!("RUN {}\n", dir_a.display()),
                }
            }),
        );
        turn.wait_for_snapshots();
        let exec_a = find_obs_id_for_gen(&turn, ITEM, gen_a);
        turn.finish();
        mark_codex_turn_idle(&turn, &runtime, "turn-tm-a");

        let mut provisional_reply_tx = None;
        let mut provisional_waiter_done = None;
        let gen_b = if variant == "provisional_tagged_duplicate" {
            let (gen_b, _req_b, resp_b_tx, waiter_b_done) = make_start_turn(
                &turn,
                &runtime,
                &pending,
                &worktree_cwd,
                "Turn B provisional mirror",
            );
            send_codex_msg(
                &turn,
                &runtime,
                &pending,
                &json!({
                    "method": "turn/started",
                    "params": { "threadId": THREAD, "turn": { "id": "turn-tm-b" } }
                }),
            );
            provisional_reply_tx = Some(resp_b_tx);
            provisional_waiter_done = Some(waiter_b_done);
            gen_b
        } else {
            dispatch_next_turn(&turn);
            activate_codex_turn(&turn, &runtime, "turn-tm-b")
        };
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-tm-b",
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": FOCUSED_CMD },
                }
            }),
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/commandExecution/outputDelta",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-tm-b",
                    "itemId": ITEM,
                    "delta": format!("RUN {}\n", dir_b.display()),
                }
            }),
        );
        turn.wait_for_snapshots();
        let exec_b = find_obs_id_for_gen(&turn, ITEM, gen_b);

        // Settle B cleanly on its own bound RUN B while A remains carried.
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-tm-b",
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": FOCUSED_CMD,
                        "status": "completed",
                        "exitCode": 0,
                        "aggregatedOutput": format!("RUN {}\nPASS {run_id_b} exit=0\n", dir_b.display()),
                    }
                }
            }),
        );
        turn.wait_for_snapshots();
        assert_eq!(running_exec_ids(&turn, ITEM), vec![Some(exec_a.clone())]);

        if variant == "idle_after_b_turn_completed" {
            // Turn B finishes and session becomes idle while A remains carried.
            turn.finish();
            mark_codex_turn_idle(&turn, &runtime, "turn-tm-b");
        }

        if variant == "provisional_tagged_duplicate" {
            // Direct live classification under provisional_turn=true with a
            // provisional-tagged locatorless duplicate must return Ambiguous
            // (never EarlierUniqueNoLocator), and full delivery must also leave
            // A untouched.
            let rt_token = turn.record(|record| record.runtime.runtime_token().expect("runtime"));
            let dup_item = json!({
                "type": "commandExecution",
                "id": ITEM,
                "cwd": worktree_cwd,
                "command": FOCUSED_CMD,
                "status": "completed",
                "exitCode": 0,
                "aggregatedOutput": "",
            });
            let direct = {
                let sessions = runtime.sessions.lock().unwrap();
                let shared = sessions.get(&turn.session_id).unwrap();
                turn.state.classify_codex_reused_terminal(
                    &turn.session_id,
                    &rt_token,
                    gen_b,
                    ITEM,
                    &dup_item,
                    None,
                    false,
                    true,
                    false,
                    false,
                    true,
                    &shared.launch_calls,
                )
            };
            assert_eq!(
                direct,
                CodexReusedTerminalOwnership::Ambiguous,
                "provisional-tagged locatorless duplicate of settled B must return Ambiguous"
            );
            send_codex_msg(
                &turn,
                &runtime,
                &pending,
                &json!({
                    "method": "item/completed",
                    "params": {
                        "threadId": THREAD,
                        "turnId": "turn-tm-b",
                        "item": dup_item,
                    }
                }),
            );
            provisional_reply_tx
                .take()
                .expect("provisional reply tx")
                .send(Ok(json!({ "turn": { "id": "turn-tm-b" } })))
                .expect("send provisional reply");
            recv_within_guard(
                &provisional_waiter_done.take().expect("waiter"),
                "provisional reply",
            )
            .expect("provisional waiter");
        } else {
            // Deliver B's completion mirror WITHOUT turnId and WITHOUT locator.
            send_codex_msg(
                &turn,
                &runtime,
                &pending,
                &json!({
                    "method": "item/completed",
                    "params": {
                        "threadId": THREAD,
                        "item": {
                            "type": "commandExecution",
                            "id": ITEM,
                            "cwd": worktree_cwd,
                            "command": FOCUSED_CMD,
                            "status": "completed",
                            "exitCode": 0,
                            "aggregatedOutput": "",
                        }
                    }
                }),
            );
        }
        turn.wait_for_snapshots();

        assert_eq!(
            running_exec_ids(&turn, ITEM),
            vec![Some(exec_a.clone())],
            "unconfirmed locatorless B mirror must not remove A's overlap marker ({label})"
        );
        {
            let inner = turn.state.inner.lock().unwrap();
            assert_eq!(
                inner.test_run_observations[&exec_a].summary.state,
                TestRunState::Running,
                "unconfirmed locatorless B mirror must leave A Running untouched ({label})"
            );
            assert!(
                inner.test_run_observations[&exec_a]
                    .summary
                    .ended_at
                    .is_none(),
                "unconfirmed locatorless B mirror must not end A ({label})"
            );
            assert_eq!(
                inner.test_run_observations[&exec_b].summary.state,
                TestRunState::Passed,
                "B must stay Passed after unconfirmed locatorless mirror ({label})"
            );
        }
        if variant != "active_runtime_exit" {
            send_codex_msg(
                &turn,
                &runtime,
                &pending,
                &json!({
                    "method": "item/completed",
                    "params": {
                        "threadId": THREAD,
                        "turnId": "turn-tm-a",
                        "item": {
                            "type": "commandExecution",
                            "id": ITEM,
                            "cwd": worktree_cwd,
                            "command": FOCUSED_CMD,
                            "status": "completed",
                            "exitCode": 0,
                            "aggregatedOutput": format!("RUN {}\nPASS {run_id_a} exit=0\n", dir_a.display()),
                        }
                    }
                }),
            );
            wait_for_carried_snapshots(&turn);
            assert!(
                running_exec_ids(&turn, ITEM).is_empty(),
                "proven RUN A terminal must clear A's running marker after unconfirmed B mirror ({label})"
            );
            let inner = turn.state.inner.lock().unwrap();
            assert_eq!(
                inner.test_run_observations[&exec_a].summary.state,
                TestRunState::Passed,
                "proven RUN A terminal must settle A Passed once after unconfirmed B mirror ({label})"
            );
        } else {
            let token = turn.record(|record| record.runtime.runtime_token().expect("runtime"));
            turn.state
                .handle_runtime_exit_if_matches(&turn.session_id, &token, Some("runtime exited"))
                .expect("runtime exit handled");
            turn.state.step_test_command_observation_persistence();
            wait_for_carried_snapshots(&turn);
            assert!(
                running_exec_ids(&turn, ITEM).is_empty(),
                "bounded runtime exit must clear A's running marker when no further frame arrives"
            );
            turn.record(|record| {
                assert!(
                    record.engram.carried_checks.is_empty(),
                    "bounded runtime exit must settle A's carried check"
                );
            });
            let inner = turn.state.inner.lock().unwrap();
            let obs_a = &inner.test_run_observations[&exec_a];
            assert_eq!(
                obs_a.summary.state,
                TestRunState::Unknown,
                "bounded runtime exit + observation persistence step must settle A's observation to Unknown"
            );
            assert!(
                obs_a.summary.interrupted && obs_a.monitoring_interrupted_at.is_some(),
                "bounded runtime exit + observation persistence step must mark A's observation interrupted"
            );
        }
    }
    // Symmetric clean-closed protection across active (T3 without ITEM) and
    // idle (after T2): when T1 settles A cleanly and T2 carries B on the same
    // `(ITEM, command, cwd)`, an unconfirmed turnless/locatorless frame cannot
    // settle B on EITHER active T3 or idle; later proven B settles B Passed
    // once, and without any further frame bounded runtime exit settles both B's
    // carried check and observation to Unknown.
    for variant in [
        "active_t3_proven_b",
        "active_t3_runtime_exit",
        "idle_after_t2_proven_b",
    ] {
        let label = format!("ordinary-reuse-earlier-closed-symmetry-{variant}");
        let (turn, worktree) = two_turns(&label);
        let worktree_cwd = cwd(&worktree);
        let runtime = shared_runtime(&turn);
        let pending = Arc::new(Mutex::new(HashMap::new()));

        let run_id_a = "test-5555aaaa-2222-4333-8444-555555555555";
        let run_id_b = "test-6666bbbb-2222-4333-8444-666666666666";
        let dir_a = write_ordinary_focused_run(&worktree, &turn.session_id, run_id_a);
        let dir_b = write_ordinary_focused_run(&worktree, &turn.session_id, run_id_b);

        // Turn 1 (A): completes cleanly on ITEM.
        let gen_a = activate_codex_turn(&turn, &runtime, "turn-ec-a");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-ec-a",
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": FOCUSED_CMD },
                }
            }),
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-ec-a",
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": FOCUSED_CMD,
                        "status": "completed",
                        "exitCode": 0,
                        "aggregatedOutput": format!("RUN {}\nPASS {run_id_a} exit=0\n", dir_a.display()),
                    }
                }
            }),
        );
        turn.wait_for_snapshots();
        let exec_a = find_obs_id_for_gen(&turn, ITEM, gen_a);
        turn.finish();
        mark_codex_turn_idle(&turn, &runtime, "turn-ec-a");

        // Turn 2 (B): reuses ITEM/command/cwd and remains carried open.
        dispatch_next_turn(&turn);
        let gen_b = activate_codex_turn(&turn, &runtime, "turn-ec-b");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-ec-b",
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": FOCUSED_CMD },
                }
            }),
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/commandExecution/outputDelta",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-ec-b",
                    "itemId": ITEM,
                    "delta": format!("RUN {}\n", dir_b.display()),
                }
            }),
        );
        turn.wait_for_snapshots();
        let exec_b = find_obs_id_for_gen(&turn, ITEM, gen_b);
        turn.finish();
        mark_codex_turn_idle(&turn, &runtime, "turn-ec-b");

        if variant != "idle_after_t2_proven_b" {
            // Turn 3 (C): active turn that does NOT start ITEM.
            dispatch_next_turn(&turn);
            let _gen_c = activate_codex_turn(&turn, &runtime, "turn-ec-c");
        }

        // Turnless, locatorless duplicate of A arrives -> must drop without
        // settling B or removing B's overlap marker on BOTH active T3 and idle.
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": FOCUSED_CMD,
                        "status": "completed",
                        "exitCode": 0,
                        "aggregatedOutput": "",
                    }
                }
            }),
        );
        turn.wait_for_snapshots();
        assert_eq!(
            running_exec_ids(&turn, ITEM),
            vec![Some(exec_b.clone())],
            "turnless locatorless A duplicate must not remove B's overlap marker ({label})"
        );
        {
            let inner = turn.state.inner.lock().unwrap();
            assert_eq!(
                inner.test_run_observations[&exec_a].summary.state,
                TestRunState::Passed
            );
            assert_eq!(
                inner.test_run_observations[&exec_b].summary.state,
                TestRunState::Running,
                "turnless locatorless A duplicate must leave carried B Running untouched ({label})"
            );
            assert!(
                inner.test_run_observations[&exec_b]
                    .summary
                    .ended_at
                    .is_none(),
                "turnless locatorless A duplicate must not end B ({label})"
            );
        }

        if variant == "active_t3_runtime_exit" {
            let token = turn.record(|record| record.runtime.runtime_token().expect("runtime"));
            turn.state
                .handle_runtime_exit_if_matches(&turn.session_id, &token, Some("runtime exited"))
                .expect("runtime exit handled");
            turn.state.step_test_command_observation_persistence();
            wait_for_carried_snapshots(&turn);
            assert!(running_exec_ids(&turn, ITEM).is_empty());
            turn.record(|record| assert!(record.engram.carried_checks.is_empty()));
            let inner = turn.state.inner.lock().unwrap();
            let obs_b = &inner.test_run_observations[&exec_b];
            assert_eq!(obs_b.summary.state, TestRunState::Unknown);
            assert!(obs_b.summary.interrupted && obs_b.monitoring_interrupted_at.is_some());
        } else {
            // Later proven RUN B settles B Passed exactly once and clears marker.
            send_codex_msg(
                &turn,
                &runtime,
                &pending,
                &json!({
                    "method": "item/completed",
                    "params": {
                        "threadId": THREAD,
                        "turnId": "turn-ec-b",
                        "item": {
                            "type": "commandExecution",
                            "id": ITEM,
                            "cwd": worktree_cwd,
                            "command": FOCUSED_CMD,
                            "status": "completed",
                            "exitCode": 0,
                            "aggregatedOutput": format!("RUN {}\nPASS {run_id_b} exit=0\n", dir_b.display()),
                        }
                    }
                }),
            );
            wait_for_carried_snapshots(&turn);
            assert!(
                running_exec_ids(&turn, ITEM).is_empty(),
                "proven RUN B must clear B's marker ({label})"
            );
            let inner = turn.state.inner.lock().unwrap();
            assert_eq!(
                inner.test_run_observations[&exec_b].summary.state,
                TestRunState::Passed,
                "proven RUN B must settle B Passed once ({label})"
            );
        }
    }
    // Under retired-call saturation, an accepted clean confirmed `declined` B:
    // - followed by an identical B-tagged `declined` duplicate (still in FIFO)
    //   returns `AlreadyHandled`, leaving carried A Running untouched until A's
    //   own terminal settles A once;
    // - followed by a contradictory non-declined B-tagged exit (still in FIFO)
    //   returns `Contradictory` -> `Collision`, settling A Unknown with overlap
    //   protection retained;
    // - after FIFO eviction (lack of proof, not positive contradiction) and a
    //   confirmed B-tagged locatorless exit-0 frame returns `Ambiguous` without
    //   side effects, leaving carried A Running with its overlap marker intact
    //   until A's own terminal settles A Passed exactly once.
    for mode in ["exact_declined", "contradictory_exit", "fifo_evicted_exit"] {
        let label = format!("ordinary-reuse-saturated-declined-{mode}");
        let (turn, worktree) = two_turns(&label);
        let worktree_cwd = cwd(&worktree);
        let runtime = shared_runtime(&turn);
        let pending = Arc::new(Mutex::new(HashMap::new()));

        let run_id_a = "test-3333eeee-2222-4333-8444-333333333333";
        let dir_a = write_ordinary_focused_run(&worktree, &turn.session_id, run_id_a);

        let gen_a = activate_codex_turn(&turn, &runtime, "turn-sd-a");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-sd-a",
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": FOCUSED_CMD },
                }
            }),
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/commandExecution/outputDelta",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-sd-a",
                    "itemId": ITEM,
                    "delta": format!("RUN {}\n", dir_a.display()),
                }
            }),
        );
        turn.wait_for_snapshots();
        let exec_a = find_obs_id_for_gen(&turn, ITEM, gen_a);
        turn.finish();
        mark_codex_turn_idle(&turn, &runtime, "turn-sd-a");

        dispatch_next_turn(&turn);
        let gen_b = activate_codex_turn(&turn, &runtime, "turn-sd-b");
        {
            let mut sessions = runtime.sessions.lock().unwrap();
            sessions
                .get_mut(&turn.session_id)
                .expect("shared codex session")
                .launch_calls
                .set_retired_limit_for_test(1);
        }
        // Saturate the retired table with one unrelated completed command.
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-sd-b",
                    "item": { "type": "commandExecution", "id": "item-fill-declined", "cwd": worktree_cwd, "command": "echo fill" },
                }
            }),
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-sd-b",
                    "item": {
                        "type": "commandExecution",
                        "id": "item-fill-declined",
                        "cwd": worktree_cwd,
                        "command": "echo fill",
                        "status": "completed",
                        "exitCode": 0,
                        "aggregatedOutput": "fill\n",
                    }
                }
            }),
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-sd-b",
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": FOCUSED_CMD },
                }
            }),
        );
        turn.wait_for_snapshots();
        let exec_b = find_obs_id_for_gen(&turn, ITEM, gen_b);
        // First clean confirmed declined abandons B while leaving A intact.
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-sd-b",
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": FOCUSED_CMD,
                        "status": "declined",
                        "aggregatedOutput": "",
                    }
                }
            }),
        );
        turn.wait_for_snapshots();
        assert_eq!(running_exec_ids(&turn, ITEM), vec![Some(exec_a.clone())]);

        if mode == "fifo_evicted_exit" {
            // Controlled FIFO-boundary eviction via in-memory state (256 later
            // distinct terminal records evict B while B's ended Unknown row
            // remains present).
            turn.record_mut(|record| {
                for i in 0..256 {
                    record
                        .engram
                        .mark_codex_terminal_consumed(&format!("fifo-evict-boundary-{i}"));
                }
                assert!(
                    !record.engram.has_consumed_codex_terminal(&exec_b),
                    "256 subsequent FIFO entries must evict B's consumed record"
                );
            });
            let inner = turn.state.inner.lock().unwrap();
            assert!(
                inner.test_run_observations[&exec_b]
                    .summary
                    .ended_at
                    .is_some(),
                "evicted B's ended observation row must remain present"
            );
        }

        // Second B-tagged frame: identical declined mirror vs exit-0 frame.
        let second_item = if mode == "exact_declined" {
            json!({
                "type": "commandExecution",
                "id": ITEM,
                "cwd": worktree_cwd,
                "command": FOCUSED_CMD,
                "status": "declined",
                "aggregatedOutput": "",
            })
        } else {
            json!({
                "type": "commandExecution",
                "id": ITEM,
                "cwd": worktree_cwd,
                "command": FOCUSED_CMD,
                "status": "completed",
                "exitCode": 0,
                "aggregatedOutput": "",
            })
        };
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-sd-b",
                    "item": second_item,
                }
            }),
        );
        turn.wait_for_snapshots();

        assert_eq!(
            running_exec_ids(&turn, ITEM),
            vec![Some(exec_a.clone())],
            "saturated declined mirror/contradiction/evicted exit must never clear A's running marker ({label})"
        );
        if mode != "contradictory_exit" {
            turn.record(|record| {
                assert!(
                    !record.engram.is_collision_retained_codex_execution(&exec_a),
                    "exact mirror or evicted-FIFO lack-of-proof must not collision-retain A ({label})"
                );
            });
            {
                let inner = turn.state.inner.lock().unwrap();
                assert_eq!(
                    inner.test_run_observations[&exec_a].summary.state,
                    TestRunState::Running,
                    "exact mirror or evicted-FIFO exit must leave A Running untouched ({label})"
                );
                assert!(
                    inner.test_run_observations[&exec_a]
                        .summary
                        .ended_at
                        .is_none(),
                    "exact mirror or evicted-FIFO exit must not end A ({label})"
                );
            }
            send_codex_msg(
                &turn,
                &runtime,
                &pending,
                &json!({
                    "method": "item/completed",
                    "params": {
                        "threadId": THREAD,
                        "turnId": "turn-sd-a",
                        "item": {
                            "type": "commandExecution",
                            "id": ITEM,
                            "cwd": worktree_cwd,
                            "command": FOCUSED_CMD,
                            "status": "completed",
                            "exitCode": 0,
                            "aggregatedOutput": format!("RUN {}\nPASS {run_id_a} exit=0\n", dir_a.display()),
                        }
                    }
                }),
            );
            wait_for_carried_snapshots(&turn);
            assert!(
                running_exec_ids(&turn, ITEM).is_empty(),
                "A's own terminal must clear A's marker ({label})"
            );
            let inner = turn.state.inner.lock().unwrap();
            assert_eq!(
                inner.test_run_observations[&exec_a].summary.state,
                TestRunState::Passed,
                "A must settle Passed once on its own terminal ({label})"
            );
        } else {
            turn.record(|record| {
                assert!(
                    record.engram.is_collision_retained_codex_execution(&exec_a),
                    "contradictory non-declined exit after saturated declined B must retain A's overlap protection"
                );
            });
            let inner = turn.state.inner.lock().unwrap();
            assert_eq!(
                inner.test_run_observations[&exec_a].summary.state,
                TestRunState::Unknown,
                "contradictory non-declined exit after saturated declined B must settle A Unknown, not Passed"
            );
        }
    }
    // M2: Provisional `Native` measured capture (ID-less `turn/started` +
    // tagged foreground launcher `item/started` before `turn/start` RPC reply,
    // including when an intervening duplicate ID-less `turn/started` clears
    // `turn_id` and `turn_id_provisional`) must record
    // `declined_clean_empty_lost` when a matching non-empty turnless
    // `outputDelta` arrives before RPC confirmation, while leaving normal
    // non-declined completions and foreign/empty deltas unaffected.
    for (duplicate_idless_start, variant) in [
        (false, "declined_refused"),
        (false, "normal_control"),
        (false, "foreign_clean_control"),
        (true, "declined_refused"),
        (true, "normal_control"),
        (true, "foreign_clean_control"),
    ] {
        let (turn, worktree) = two_turns(&format!(
            "ordinary-reuse-provisional-native-{}-{variant}",
            if duplicate_idless_start {
                "dup-idless"
            } else {
                "direct"
            }
        ));
        let worktree_cwd = cwd(&worktree);
        let runtime = shared_runtime(&turn);
        let pending = Arc::new(Mutex::new(HashMap::new()));
        let run_id_a = "test-5555aaaa-2222-4333-8444-555555555555";
        let run_id_b = "test-6666bbbb-2222-4333-8444-666666666666";
        let dir_a = write_ordinary_focused_run(&worktree, &turn.session_id, run_id_a);
        let dir_b = write_ordinary_focused_run(&worktree, &turn.session_id, run_id_b);

        let gen_a = activate_codex_turn(&turn, &runtime, "turn-pm-a");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-pm-a",
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": FOCUSED_CMD },
                }
            }),
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/commandExecution/outputDelta",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-pm-a",
                    "itemId": ITEM,
                    "delta": format!("RUN {}\n", dir_a.display()),
                }
            }),
        );
        turn.wait_for_snapshots();
        let exec_a = find_obs_id_for_gen(&turn, ITEM, gen_a);
        turn.finish();
        mark_codex_turn_idle(&turn, &runtime, "turn-pm-a");

        // Turn B: ID-less `turn/started` + B-tagged `item/started` before RPC
        // reply -> provisionally adopts "turn-pm-b" and stores Measured capture
        // under `Native("turn-pm-b")`.
        let (gen_b, _req_b, resp_b_tx, waiter_b_done) = make_start_turn(
            &turn,
            &runtime,
            &pending,
            &worktree_cwd,
            "Turn B prov native",
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({ "method": "turn/started", "params": { "threadId": THREAD, "turn": {} } }),
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-pm-b",
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": FOCUSED_CMD },
                }
            }),
        );
        turn.wait_for_snapshots();
        let rt_token = turn.record(|record| record.runtime.runtime_token().expect("runtime"));
        let exec_b = turn.record(|record| {
            test_run_command_execution_id(
                record,
                &EngramObservationProvenance::Runtime {
                    token: rt_token.clone(),
                    turn_generation: gen_b,
                },
                ITEM,
            )
        });

        if duplicate_idless_start {
            // A duplicate ID-less `turn/started` clears `turn_id` and
            // `turn_id_provisional` while leaving B's provisional `Native`
            // capture intact for the same `(thread, item, generation)`.
            send_codex_msg(
                &turn,
                &runtime,
                &pending,
                &json!({ "method": "turn/started", "params": { "threadId": THREAD, "turn": {} } }),
            );
        }

        if variant == "foreign_clean_control" {
            for foreign in [
                json!({
                    "method": "item/commandExecution/outputDelta",
                    "params": { "threadId": "other-thread", "itemId": ITEM, "delta": "noise\n" }
                }),
                json!({
                    "method": "item/commandExecution/outputDelta",
                    "params": { "threadId": THREAD, "itemId": "other-item", "delta": "noise\n" }
                }),
                json!({
                    "method": "item/commandExecution/outputDelta",
                    "params": { "threadId": THREAD, "turnId": "turn-pm-a", "itemId": ITEM, "delta": "noise\n" }
                }),
                json!({
                    "method": "item/commandExecution/outputDelta",
                    "params": { "threadId": THREAD, "itemId": ITEM, "delta": "" }
                }),
            ] {
                send_codex_msg(&turn, &runtime, &pending, &foreign);
            }
        } else {
            // Matching non-empty turnless delta while `turn_id_provisional` is true.
            send_codex_msg(
                &turn,
                &runtime,
                &pending,
                &json!({
                    "method": "item/commandExecution/outputDelta",
                    "params": {
                        "threadId": THREAD,
                        "itemId": ITEM,
                        "delta": "noise\n",
                    }
                }),
            );
        }

        // Confirm "turn-pm-b" via `turn/start` RPC reply.
        resp_b_tx
            .send(Ok(json!({ "turn": { "id": "turn-pm-b" } })))
            .expect("send turn-pm-b reply");
        recv_within_guard(&waiter_b_done, "turn-pm-b reply").expect("turn-pm-b waiter");

        if variant == "normal_control" {
            send_codex_msg(
                &turn,
                &runtime,
                &pending,
                &json!({
                    "method": "item/commandExecution/outputDelta",
                    "params": {
                        "threadId": THREAD,
                        "turnId": "turn-pm-b",
                        "itemId": ITEM,
                        "delta": format!("RUN {}\n", dir_b.display()),
                    }
                }),
            );
            send_codex_msg(
                &turn,
                &runtime,
                &pending,
                &json!({
                    "method": "item/completed",
                    "params": {
                        "threadId": THREAD,
                        "turnId": "turn-pm-b",
                        "item": {
                            "type": "commandExecution",
                            "id": ITEM,
                            "cwd": worktree_cwd,
                            "command": FOCUSED_CMD,
                            "status": "completed",
                            "exitCode": 0,
                            "aggregatedOutput": format!("RUN {}\nPASS {run_id_b} exit=0\n", dir_b.display()),
                        }
                    }
                }),
            );
            turn.wait_for_snapshots();
            assert_eq!(running_exec_ids(&turn, ITEM), vec![Some(exec_a.clone())]);
            turn.record(|record| {
                assert!(
                    record
                        .engram
                        .active_turn_checks
                        .iter()
                        .any(|check| check.key == ITEM && check.end.is_some()),
                    "normal B completion after provisional-Native turnless delta must settle B's active check"
                );
            });
            let inner = turn.state.inner.lock().unwrap();
            assert_eq!(
                inner.test_run_observations[&exec_a].summary.state,
                TestRunState::Running
            );
        } else {
            send_codex_msg(
                &turn,
                &runtime,
                &pending,
                &json!({
                    "method": "item/completed",
                    "params": {
                        "threadId": THREAD,
                        "turnId": "turn-pm-b",
                        "item": {
                            "type": "commandExecution",
                            "id": ITEM,
                            "cwd": worktree_cwd,
                            "command": FOCUSED_CMD,
                            "status": "declined",
                            "aggregatedOutput": "",
                        }
                    }
                }),
            );
            turn.wait_for_snapshots();
            if variant == "declined_refused" {
                let mut actual_both = running_exec_ids(&turn, ITEM);
                actual_both.sort();
                let mut expected_both = vec![Some(exec_a.clone()), Some(exec_b.clone())];
                expected_both.sort();
                assert_eq!(
                    actual_both, expected_both,
                    "provisional-Native rejected turnless delta must refuse CleanEmpty and retain both collision markers"
                );
                turn.record(|record| {
                    assert!(
                        record.engram.is_collision_retained_codex_execution(&exec_b),
                        "B must stay collision-retained after provisional-Native turnless delta + declined"
                    );
                });
            } else {
                assert_eq!(
                    running_exec_ids(&turn, ITEM),
                    vec![Some(exec_a.clone())],
                    "foreign/empty deltas during provisional-Native window must preserve CleanEmpty"
                );
                turn.record(|record| {
                    assert!(
                        record
                            .engram
                            .active_turn_checks
                            .iter()
                            .all(|check| check.key != ITEM),
                        "foreign/empty deltas during provisional-Native window must allow abandoning B's active check"
                    );
                    assert!(
                        !record.engram.is_collision_retained_codex_execution(&exec_b),
                        "foreign/empty deltas during provisional-Native window must not collision-retain B"
                    );
                });
                let inner = turn.state.inner.lock().unwrap();
                assert_eq!(
                    inner.test_run_observations[&exec_a].summary.state,
                    TestRunState::Running
                );
            }
        }
    }
    // M3: Indented locator lines crossing `TEST_RUN_PATH_MAX_BYTES + 16` —
    // whether the prefix sits before the cap, straddles the cap (including on
    // the required separator space), or follows `> TEST_RUN_PATH_MAX_BYTES + 16`
    // leading whitespace — must record bounded loss so an empty confirmed
    // `declined` does NOT see CleanEmpty, while overflowing ordinary indented
    // text stays CleanEmpty.
    let overflow_cases: Vec<(String, String, bool)> = vec![
        (
            "indented-run".to_owned(),
            format!(
                "  RUN {}\n",
                "a".repeat((TEST_RUN_PATH_MAX_BYTES + 16).saturating_sub(6) + 1)
            ),
            true,
        ),
        (
            "indented-started".to_owned(),
            format!(
                "\tSTARTED {}\n",
                "a".repeat((TEST_RUN_PATH_MAX_BYTES + 16).saturating_sub(9) + 1)
            ),
            true,
        ),
        (
            "indented-results".to_owned(),
            format!(
                "  results: {}\n",
                "a".repeat((TEST_RUN_PATH_MAX_BYTES + 16).saturating_sub(11) + 1)
            ),
            true,
        ),
        (
            "straddle-run-separator".to_owned(),
            format!(
                "{}RUN /absolute/path\n",
                " ".repeat(TEST_RUN_PATH_MAX_BYTES + 13)
            ),
            true,
        ),
        (
            "straddle-started-prefix".to_owned(),
            format!(
                "{}STARTED /absolute/path\n",
                " ".repeat(TEST_RUN_PATH_MAX_BYTES + 12)
            ),
            true,
        ),
        (
            "straddle-results-prefix".to_owned(),
            format!(
                "{}results: /absolute/path/results.json\n",
                " ".repeat(TEST_RUN_PATH_MAX_BYTES + 11)
            ),
            true,
        ),
        (
            "whitespace-over-cap-then-run".to_owned(),
            format!(
                "{}RUN /absolute/path\n",
                " ".repeat(TEST_RUN_PATH_MAX_BYTES + 20)
            ),
            true,
        ),
        (
            "indented-ordinary".to_owned(),
            format!(
                "  compiling {}\n",
                "a".repeat((TEST_RUN_PATH_MAX_BYTES + 16).saturating_sub(12) + 1)
            ),
            false,
        ),
        (
            "whitespace-over-cap-then-ordinary".to_owned(),
            format!(
                "{}compiling /absolute/path\n",
                " ".repeat(TEST_RUN_PATH_MAX_BYTES + 20)
            ),
            false,
        ),
    ];
    for (idx, (case_label, overflow_line, expect_collision)) in
        overflow_cases.into_iter().enumerate()
    {
        let (turn, worktree) = two_turns(&format!("ordinary-reuse-indented-overflow-{idx}"));
        let worktree_cwd = cwd(&worktree);
        let runtime = shared_runtime(&turn);
        let pending = Arc::new(Mutex::new(HashMap::new()));

        let gen_a = activate_codex_turn(&turn, &runtime, "turn-io-a");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-io-a",
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": FOCUSED_CMD },
                }
            }),
        );
        turn.wait_for_snapshots();
        let exec_a = find_obs_id_for_gen(&turn, ITEM, gen_a);
        turn.finish();
        mark_codex_turn_idle(&turn, &runtime, "turn-io-a");

        dispatch_next_turn(&turn);
        let gen_b = activate_codex_turn(&turn, &runtime, "turn-io-b");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-io-b",
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": FOCUSED_CMD },
                }
            }),
        );
        assert!(
            overflow_line.len() - 1 > TEST_RUN_PATH_MAX_BYTES + 16,
            "indented overflow line `{case_label}` must exceed TEST_RUN_PATH_MAX_BYTES + 16"
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/commandExecution/outputDelta",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-io-b",
                    "itemId": ITEM,
                    "delta": overflow_line,
                }
            }),
        );
        turn.wait_for_snapshots();
        let exec_b = find_obs_id_for_gen(&turn, ITEM, gen_b);

        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-io-b",
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": FOCUSED_CMD,
                        "status": "declined",
                        "aggregatedOutput": "",
                    }
                }
            }),
        );
        turn.wait_for_snapshots();

        if expect_collision {
            let mut actual_both = running_exec_ids(&turn, ITEM);
            actual_both.sort();
            let mut expected_both = vec![Some(exec_a.clone()), Some(exec_b.clone())];
            expected_both.sort();
            assert_eq!(
                actual_both, expected_both,
                "indented overflowing locator `{case_label}` must refuse CleanEmpty and retain both collision markers"
            );
            turn.record(|record| {
                assert!(
                    record.engram.is_collision_retained_codex_execution(&exec_b),
                    "B must stay collision-retained after indented overflowing `{case_label}` + declined"
                );
            });
        } else {
            assert_eq!(
                running_exec_ids(&turn, ITEM),
                vec![Some(exec_a.clone())],
                "ordinary indented overflowing text `{case_label}` must remain CleanEmpty for confirmed declined B"
            );
            let inner = turn.state.inner.lock().unwrap();
            assert_eq!(
                inner.test_run_observations[&exec_a].summary.state,
                TestRunState::Running
            );
            assert!(
                inner.test_run_observations[&exec_b]
                    .summary
                    .ended_at
                    .is_some()
            );
        }
    }
    // Over-cap indented `RUN` delivered inside `aggregatedOutput` of a
    // B-tagged `declined` terminal (with B's delta stream capture still clean)
    // must disqualify the CleanEmpty decline shortcut identically on both live
    // delivery and >64 KiB deferred compaction replay, while preserving ordinary
    // overflowing indented text as CleanEmpty and never letting a post-settle
    // mirror with over-cap indented `RUN` fall through to settle A.
    for (deferred_large, expect_collision) in
        [(false, true), (true, true), (false, false), (true, false)]
    {
        let mode = format!(
            "agg-overflow-{}-{}",
            if deferred_large { "deferred" } else { "live" },
            if expect_collision { "run" } else { "ordinary" }
        );
        let (turn, worktree) = two_turns(&mode);
        let worktree_cwd = cwd(&worktree);
        let runtime = shared_runtime(&turn);
        let pending = Arc::new(Mutex::new(HashMap::new()));

        let gen_a = activate_codex_turn(&turn, &runtime, "turn-ao-a");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-ao-a",
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": FOCUSED_CMD },
                }
            }),
        );
        turn.wait_for_snapshots();
        let exec_a = find_obs_id_for_gen(&turn, ITEM, gen_a);
        turn.finish();
        mark_codex_turn_idle(&turn, &runtime, "turn-ao-a");

        let overflow_line = if expect_collision {
            format!(
                "{}RUN /absolute/path\n",
                " ".repeat(TEST_RUN_PATH_MAX_BYTES + 20)
            )
        } else {
            format!(
                "{}compiling /absolute/path\n",
                " ".repeat(TEST_RUN_PATH_MAX_BYTES + 20)
            )
        };
        let aggregate = if deferred_large {
            format!(
                "{overflow_line}{}\n",
                "q".repeat(CODEX_DEFERRED_TERMINAL_BYTES + 2048)
            )
        } else {
            overflow_line
        };
        let terminal = json!({
            "method": "item/completed",
            "params": {
                "threadId": THREAD,
                "turnId": "turn-ao-b",
                "item": {
                    "type": "commandExecution",
                    "id": ITEM,
                    "cwd": worktree_cwd,
                    "command": FOCUSED_CMD,
                    "status": "declined",
                    "aggregatedOutput": aggregate,
                }
            }
        });
        dispatch_next_turn(&turn);
        let gen_b = activate_codex_turn(&turn, &runtime, "turn-ao-b");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-ao-b",
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": FOCUSED_CMD },
                }
            }),
        );
        turn.wait_for_snapshots();
        let exec_b = find_obs_id_for_gen(&turn, ITEM, gen_b);

        if deferred_large {
            let rt_token = turn.record(|record| record.runtime.runtime_token().expect("runtime"));
            let mut launch_calls = CodexLaunchCalls::default();
            let compacted = launch_calls
                .compact_deferred_ordinary_terminal_and_arm_reply_locator_for_test(
                    "req-ao-b",
                    rt_token.clone(),
                    gen_b,
                    &terminal,
                );
            assert_eq!(
                compacted
                    .pointer("/params/item/aggregatedOutput")
                    .and_then(Value::as_str),
                Some("[output truncated while awaiting turn confirmation]"),
                "compaction must strip the raw >64 KiB body so replay relies on deferred_reply_locator ({mode})"
            );
            let stream_status = {
                let sessions = runtime.sessions.lock().unwrap();
                let shared = sessions.get(&turn.session_id).unwrap();
                shared
                    .turn_state
                    .launcher_output
                    .values()
                    .find(|output| output.matches_generation(Some(gen_b)))
                    .expect("Turn B must have a CleanEmpty launcher capture")
                    .observed_stream_status()
            };
            let decision = turn.state.classify_codex_reused_terminal(
                &turn.session_id,
                &rt_token,
                gen_b,
                ITEM,
                compacted.pointer("/params/item").expect("compacted item"),
                Some(&stream_status),
                true,
                false,
                true,
                false,
                false,
                &launch_calls,
            );
            if expect_collision {
                assert_eq!(
                    decision,
                    CodexReusedTerminalOwnership::AmbiguousOrdinarySettled {
                        affects_current: true
                    },
                    "compacted >64 KiB over-cap indented RUN must refuse CleanEmpty identically to live ({mode})"
                );
            } else {
                assert_eq!(
                    decision,
                    CodexReusedTerminalOwnership::CurrentGeneration {
                        execution_id: Some(exec_b.clone()),
                        locator_key: None,
                    },
                    "compacted >64 KiB ordinary over-cap indented text must preserve CleanEmpty ({mode})"
                );
            }
        } else {
            send_codex_msg(&turn, &runtime, &pending, &terminal);
            turn.wait_for_snapshots();
        }

        if expect_collision {
            let mut actual_both = running_exec_ids(&turn, ITEM);
            actual_both.sort();
            let mut expected_both = vec![Some(exec_a.clone()), Some(exec_b.clone())];
            expected_both.sort();
            assert_eq!(
                actual_both, expected_both,
                "over-cap indented RUN in aggregatedOutput must refuse CleanEmpty and retain both collision markers ({mode})"
            );
            turn.record(|record| {
                assert!(
                    record.engram.is_collision_retained_codex_execution(&exec_b),
                    "B must stay collision-retained after over-cap indented RUN in aggregatedOutput ({mode})"
                );
            });
        } else {
            assert_eq!(
                running_exec_ids(&turn, ITEM),
                vec![Some(exec_a.clone())],
                "ordinary over-cap indented text in aggregatedOutput must preserve CleanEmpty ({mode})"
            );
            turn.record(|record| {
                assert!(
                    !record.engram.is_collision_retained_codex_execution(&exec_b),
                    "ordinary over-cap indented text must not collision-retain B ({mode})"
                );
            });
            let inner = turn.state.inner.lock().unwrap();
            assert_eq!(
                inner.test_run_observations[&exec_a].summary.state,
                TestRunState::Running,
                "ordinary over-cap indented text must leave A Running ({mode})"
            );
            if !deferred_large {
                assert!(
                    inner.test_run_observations[&exec_b]
                        .summary
                        .ended_at
                        .is_some(),
                    "live ordinary over-cap indented text must end declined B ({mode})"
                );
            }
        }
    }
    // Control: after B cleanly settles (declined), a confirmed B-tagged mirror
    // carrying over-cap indented RUN must still be recognized as handled (or
    // dropped) without falling through to Step 4 (`EarlierUniqueNoLocator`) to
    // settle open earlier A.
    {
        let (turn, worktree) = two_turns("agg-overflow-post-settle-mirror-leaves-a-open");
        let worktree_cwd = cwd(&worktree);
        let runtime = shared_runtime(&turn);
        let pending = Arc::new(Mutex::new(HashMap::new()));

        let gen_a = activate_codex_turn(&turn, &runtime, "turn-pm-a");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-pm-a",
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": FOCUSED_CMD },
                }
            }),
        );
        turn.wait_for_snapshots();
        let exec_a = find_obs_id_for_gen(&turn, ITEM, gen_a);
        turn.finish();
        mark_codex_turn_idle(&turn, &runtime, "turn-pm-a");

        dispatch_next_turn(&turn);
        let _gen_b = activate_codex_turn(&turn, &runtime, "turn-pm-b");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-pm-b",
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": FOCUSED_CMD },
                }
            }),
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-pm-b",
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": FOCUSED_CMD,
                        "status": "declined",
                        "aggregatedOutput": "",
                    }
                }
            }),
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-pm-b",
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": FOCUSED_CMD,
                        "status": "declined",
                        "aggregatedOutput": format!(
                            "{}RUN /absolute/path\n",
                            " ".repeat(TEST_RUN_PATH_MAX_BYTES + 20)
                        ),
                    }
                }
            }),
        );
        turn.wait_for_snapshots();
        assert_eq!(
            running_exec_ids(&turn, ITEM),
            vec![Some(exec_a.clone())],
            "post-settle B-tagged mirror with over-cap indented RUN must leave A's marker intact"
        );
        let inner = turn.state.inner.lock().unwrap();
        assert_eq!(
            inner.test_run_observations[&exec_a].summary.state,
            TestRunState::Running,
            "post-settle B-tagged mirror with over-cap indented RUN must never fall through to settle A"
        );
    }
}

/// Distinct commands and distinct RUN locators on a reused ordinary Codex
/// item ID settle ONLY their exact owner, even in reverse completion order
/// (T2 finishes before T1).
#[test]
fn ordinary_reused_item_distinct_commands_and_run_locators_settle_independently_in_reverse_order() {
    const ALPHA: &str = "cargo test --lib alpha";
    const BETA: &str = "cargo test --lib beta";

    // Part 1: distinct direct commands in reverse order (T2 finishes first, then T1).
    {
        let (turn, worktree) = two_turns("ordinary-reuse-distinct-reverse");
        let worktree_cwd = cwd(&worktree);
        let runtime = shared_runtime(&turn);
        let pending = Arc::new(Mutex::new(HashMap::new()));

        let gen1 = activate_codex_turn(&turn, &runtime, "turn-1-alpha");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-1-alpha",
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": ALPHA },
                }
            }),
        );
        turn.wait_for_snapshots();
        let exec1 = find_obs_id_for_gen(&turn, ITEM, gen1);
        turn.finish();
        mark_codex_turn_idle(&turn, &runtime, "turn-1-alpha");

        dispatch_next_turn(&turn);
        let gen2 = activate_codex_turn(&turn, &runtime, "turn-2-beta");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-2-beta",
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": BETA },
                }
            }),
        );
        turn.wait_for_snapshots();
        let exec2 = find_obs_id_for_gen(&turn, ITEM, gen2);

        // Turn 2's beta finishes FIRST (untagged). Must settle ONLY beta, leaving alpha open.
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": BETA,
                        "status": "completed",
                        "exitCode": 0,
                        "aggregatedOutput": PASSING,
                    },
                }
            }),
        );
        {
            let inner = turn.state.inner.lock().unwrap();
            assert_eq!(
                inner.test_run_observations[&exec2].summary.state,
                TestRunState::Passed
            );
            assert_eq!(
                inner.test_run_observations[&exec1].summary.state,
                TestRunState::Running
            );
            assert!(
                inner.test_run_observations[&exec1]
                    .summary
                    .ended_at
                    .is_none()
            );
        }
        turn.record(|record| {
            assert!(
                record.engram.carried_checks[0].check.end.is_none(),
                "alpha carry must remain open"
            );
            assert!(
                record
                    .engram
                    .active_turn_checks
                    .iter()
                    .any(|c| c.key == ITEM && c.end.is_some()),
                "beta check must finish"
            );
        });
        assert_eq!(running_exec_ids(&turn, ITEM), vec![Some(exec1.clone())]);

        // Now Turn 1's late alpha terminal arrives while Turn 2 is still active (after beta retired).
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": ALPHA,
                        "status": "completed",
                        "exitCode": 0,
                        "aggregatedOutput": PASSING,
                    },
                }
            }),
        );
        {
            let inner = turn.state.inner.lock().unwrap();
            assert_eq!(
                inner.test_run_observations[&exec1].summary.state,
                TestRunState::Passed
            );
            assert_eq!(
                inner.test_run_observations[&exec2].summary.state,
                TestRunState::Passed
            );
        }
        assert!(running_exec_ids(&turn, ITEM).is_empty());
    }

    // Part 2: identical ordinary focused launchers with distinct RUN locators in reverse order.
    {
        const FOCUSED_CMD: &str = "node scripts/test-launcher.mjs focused -- cargo test --lib";
        let (turn, worktree) = two_turns("ordinary-reuse-run-locator-reverse");
        let worktree_cwd = cwd(&worktree);
        let runtime = shared_runtime(&turn);
        let pending = Arc::new(Mutex::new(HashMap::new()));
        let run_a = "test-cccc1111-2222-4333-8444-aaaaaaaaaaaa";
        let run_b = "test-dddd1111-2222-4333-8444-bbbbbbbbbbbb";
        let dir_a = write_ordinary_focused_run(&worktree, &turn.session_id, run_a);
        let dir_b = write_ordinary_focused_run(&worktree, &turn.session_id, run_b);

        let gen1 = activate_codex_turn(&turn, &runtime, "turn-1-run-a");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-1-run-a",
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": FOCUSED_CMD },
                }
            }),
        );
        turn.wait_for_snapshots();
        let exec1 = find_obs_id_for_gen(&turn, ITEM, gen1);
        {
            let mut inner = turn.state.inner.lock().unwrap();
            let req = TestRunDisk::read(&dir_a, None).unwrap().request_identity;
            inner.test_run_observations.update(&exec1, |row| {
                row.artifact = Some(TestRunObservedArtifact {
                    run_id: run_a.to_owned(),
                    run_directory: test_run_display_path(&dir_a),
                    request_identity: req,
                    terminal_digest: None,
                });
                row.clone()
            });
        }
        turn.finish();
        mark_codex_turn_idle(&turn, &runtime, "turn-1-run-a");

        dispatch_next_turn(&turn);
        let gen2 = activate_codex_turn(&turn, &runtime, "turn-2-run-b");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-2-run-b",
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": FOCUSED_CMD },
                }
            }),
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/commandExecution/outputDelta",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-2-run-b",
                    "itemId": ITEM,
                    "delta": format!("RUN {}\n", dir_b.display()),
                }
            }),
        );
        turn.wait_for_snapshots();
        let exec2 = find_obs_id_for_gen(&turn, ITEM, gen2);

        // Turn 2's RUN B finishes FIRST -> settles ONLY exec2, leaves exec1 open.
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": FOCUSED_CMD,
                        "status": "completed",
                        "exitCode": 0,
                        "aggregatedOutput": format!("RUN {}\n{PASSING}\n", dir_b.display()),
                    },
                }
            }),
        );
        {
            let inner = turn.state.inner.lock().unwrap();
            assert_eq!(
                inner.test_run_observations[&exec2].summary.state,
                TestRunState::Passed
            );
            assert_eq!(
                inner.test_run_observations[&exec1].summary.state,
                TestRunState::Running
            );
        }
        assert_eq!(running_exec_ids(&turn, ITEM), vec![Some(exec1.clone())]);

        // Turn 1's RUN A finishes SECOND -> settles ONLY exec1.
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": FOCUSED_CMD,
                        "status": "completed",
                        "exitCode": 0,
                        "aggregatedOutput": format!("RUN {}\n{PASSING}\n", dir_a.display()),
                    },
                }
            }),
        );
        {
            let inner = turn.state.inner.lock().unwrap();
            assert_eq!(
                inner.test_run_observations[&exec1].summary.state,
                TestRunState::Passed
            );
        }
        assert!(running_exec_ids(&turn, ITEM).is_empty());
    }

    // Part 3: active B has streamed `RUN B` (without trailing newline, before
    // artifact binding) while earlier A is bound to `RUN A`. A turnless
    // completion naming a third unbound directory `RUN C` must NOT settle B or
    // A; B and A remain open and settle cleanly on their own real `RUN` ends.
    {
        const FOCUSED_CMD: &str = "node scripts/test-launcher.mjs focused -- cargo test --lib";
        let (turn, worktree) = two_turns("ordinary-reuse-stream-locator-conflict-fence");
        let worktree_cwd = cwd(&worktree);
        let runtime = shared_runtime(&turn);
        let rt_token = RuntimeToken::Codex(runtime.runtime_id.clone());
        let pending = Arc::new(Mutex::new(HashMap::new()));
        let run_a = "test-eeee1111-2222-4333-8444-aaaaaaaaaaaa";
        let run_b = "test-ffff1111-2222-4333-8444-bbbbbbbbbbbb";
        let run_c = "test-00001111-2222-4333-8444-cccccccccccc";
        let dir_a = write_ordinary_focused_run(&worktree, &turn.session_id, run_a);
        let dir_b = write_ordinary_focused_run(&worktree, &turn.session_id, run_b);
        let dir_c = write_ordinary_focused_run(&worktree, &turn.session_id, run_c);

        let gen1 = activate_codex_turn(&turn, &runtime, "turn-1-stream-a");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-1-stream-a",
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": FOCUSED_CMD },
                }
            }),
        );
        turn.wait_for_snapshots();
        let exec1 = find_obs_id_for_gen(&turn, ITEM, gen1);
        {
            let mut inner = turn.state.inner.lock().unwrap();
            let req = TestRunDisk::read(&dir_a, None).unwrap().request_identity;
            inner.test_run_observations.update(&exec1, |row| {
                row.artifact = Some(TestRunObservedArtifact {
                    run_id: run_a.to_owned(),
                    run_directory: test_run_display_path(&dir_a),
                    request_identity: req,
                    terminal_digest: None,
                });
                row.clone()
            });
        }
        turn.finish();
        mark_codex_turn_idle(&turn, &runtime, "turn-1-stream-a");

        dispatch_next_turn(&turn);
        let gen2 = activate_codex_turn(&turn, &runtime, "turn-2-stream-b");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-2-stream-b",
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": FOCUSED_CMD },
                }
            }),
        );
        // Delta without trailing newline: `observed_stream_status` seals
        // `RUN B` on a copy before `exec2` binds `row.artifact`.
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/commandExecution/outputDelta",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-2-stream-b",
                    "itemId": ITEM,
                    "delta": format!("RUN {}", dir_b.display()),
                }
            }),
        );
        turn.wait_for_snapshots();
        let exec2 = find_obs_id_for_gen(&turn, ITEM, gen2);
        let card_b = {
            let sessions = runtime.sessions.lock().unwrap();
            sessions
                .get(&turn.session_id)
                .unwrap()
                .recorder
                .command_messages
                .get(ITEM)
                .cloned()
                .expect("B created a command card")
        };
        {
            let inner = turn.state.inner.lock().unwrap();
            assert!(
                inner.test_run_observations[&exec2].artifact.is_none(),
                "B must have streamed RUN B before observation artifact binding"
            );
        }

        // Foreign third unbound directory `RUN C` in a turnless terminal must
        // NOT settle active B or earlier A.
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": FOCUSED_CMD,
                        "status": "completed",
                        "exitCode": 0,
                        "aggregatedOutput": format!("RUN {}\nPASS {run_c} exit=0\n", dir_c.display()),
                    },
                }
            }),
        );
        {
            let inner = turn.state.inner.lock().unwrap();
            assert_eq!(
                inner.test_run_observations[&exec2].summary.state,
                TestRunState::Running,
                "active B with conflicting streamed RUN B must NOT adopt foreign RUN C verdict"
            );
            assert!(
                inner.test_run_observations[&exec2]
                    .summary
                    .ended_at
                    .is_none()
            );
            assert_eq!(
                inner.test_run_observations[&exec1].summary.state,
                TestRunState::Running,
                "earlier A bound to RUN A must NOT be settled by foreign RUN C"
            );
            assert!(
                inner.test_run_observations[&exec1]
                    .summary
                    .ended_at
                    .is_none()
            );
        }
        assert!(!turn.state.has_consumed_codex_terminal_for_turn(
            &turn.session_id,
            &rt_token,
            Some(gen2),
            ITEM
        ));
        assert_eq!(running_exec_ids(&turn, ITEM), vec![Some(exec1.clone())]);
        let card_b_status = turn.record(|record| {
            record.session.messages.iter().find_map(|msg| match msg {
                Message::Command {
                    id: msg_id, status, ..
                } if msg_id == &card_b => Some(*status),
                _ => None,
            })
        });
        assert_eq!(
            card_b_status,
            Some(CommandStatus::Running),
            "B card must stay Running after foreign RUN C"
        );

        // Real RUN B and RUN A terminals still settle B and A independently.
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": FOCUSED_CMD,
                        "status": "completed",
                        "exitCode": 0,
                        "aggregatedOutput": format!("RUN {}\n{PASSING}\n", dir_b.display()),
                    },
                }
            }),
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": FOCUSED_CMD,
                        "status": "completed",
                        "exitCode": 0,
                        "aggregatedOutput": format!("RUN {}\n{PASSING}\n", dir_a.display()),
                    },
                }
            }),
        );
        {
            let inner = turn.state.inner.lock().unwrap();
            assert_eq!(
                inner.test_run_observations[&exec2].summary.state,
                TestRunState::Passed
            );
            assert_eq!(
                inner.test_run_observations[&exec1].summary.state,
                TestRunState::Passed
            );
        }
        assert!(running_exec_ids(&turn, ITEM).is_empty());
    }
}

/// Two identical carried ordinary checks settling while idle (no RUN locator),
/// plus successor-tagged (turnId=turn-2) and legacy codex/event/item_completed
/// collision variants, all fail closed to Unknown with both markers retained.
#[test]
fn ordinary_reused_item_two_carried_idle_and_successor_tagged_or_legacy_settle_unknown() {
    // Variant 1: Two carried identical direct `cargo test` commands, idle no-locator terminal.
    {
        let (turn, worktree) = two_turns("ordinary-reuse-two-carried-idle");
        let worktree_cwd = cwd(&worktree);
        let runtime = shared_runtime(&turn);
        let pending = Arc::new(Mutex::new(HashMap::new()));

        let gen1 = activate_codex_turn(&turn, &runtime, "turn-1");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-1",
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": SIZE_TEST },
                }
            }),
        );
        turn.wait_for_snapshots();
        let exec1 = find_obs_id_for_gen(&turn, ITEM, gen1);
        turn.finish();
        mark_codex_turn_idle(&turn, &runtime, "turn-1");

        dispatch_next_turn(&turn);
        let gen2 = activate_codex_turn(&turn, &runtime, "turn-2");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-2",
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": SIZE_TEST },
                }
            }),
        );
        turn.wait_for_snapshots();
        let exec2 = find_obs_id_for_gen(&turn, ITEM, gen2);
        turn.finish();
        mark_codex_turn_idle(&turn, &runtime, "turn-2");

        // Idle no-locator terminal arrives: both settle Unknown, both markers retained.
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": SIZE_TEST,
                        "status": "completed",
                        "exitCode": 0,
                        "aggregatedOutput": PASSING,
                    },
                }
            }),
        );
        wait_for_carried_snapshots(&turn);
        {
            let inner = turn.state.inner.lock().unwrap();
            assert_eq!(
                inner.test_run_observations[&exec1].summary.state,
                TestRunState::Unknown
            );
            assert_eq!(inner.test_run_observations[&exec1].summary.exit_code, None);
            assert_eq!(
                inner.test_run_observations[&exec2].summary.state,
                TestRunState::Unknown
            );
            assert_eq!(inner.test_run_observations[&exec2].summary.exit_code, None);
        }
        // Turn 1 (exec1) was carried; Turn 2 (exec2) was refused carry due to
        // overlap by exec1 while retaining its open observation and running
        // marker. Idle collision settles BOTH observations Unknown, ends
        // exec1's carry Unknown, and retains BOTH markers.
        turn.record(|record| {
            assert_eq!(record.engram.carried_checks.len(), 1);
            let carried = &record.engram.carried_checks[0];
            assert_eq!(carried.execution_id.as_deref(), Some(exec1.as_str()));
            assert_eq!(
                carried.check.end.as_ref().expect("ended").exit,
                EngramCommandExit::Unknown
            );
        });
        let markers = running_exec_ids(&turn, ITEM);
        assert_eq!(
            markers.len(),
            2,
            "both carried markers must remain after idle collision: {markers:?}"
        );
        assert!(markers.contains(&Some(exec1.clone())));
        assert!(markers.contains(&Some(exec2.clone())));

        // A second idle duplicate without locator STILL releases neither marker.
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": SIZE_TEST,
                        "status": "completed",
                        "exitCode": 0,
                        "aggregatedOutput": PASSING,
                    },
                }
            }),
        );
        assert_eq!(running_exec_ids(&turn, ITEM).len(), 2);

        // Runtime exit clears both.
        let token = turn.record(|record| record.runtime.runtime_token().expect("runtime"));
        turn.state
            .handle_runtime_exit_if_matches(&turn.session_id, &token, Some("runtime exited"))
            .unwrap();
        assert!(running_exec_ids(&turn, ITEM).is_empty());
    }

    // Variant 2: T2-tagged terminal and legacy codex/event/item_completed both fail closed Unknown.
    for legacy in [false, true] {
        let label = if legacy {
            "ordinary-reuse-legacy-collision"
        } else {
            "ordinary-reuse-t2-tagged-collision"
        };
        let (turn, worktree) = two_turns(label);
        let worktree_cwd = cwd(&worktree);
        let runtime = shared_runtime(&turn);
        let pending = Arc::new(Mutex::new(HashMap::new()));

        let gen1 = activate_codex_turn(&turn, &runtime, "turn-1");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-1",
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": SIZE_TEST },
                }
            }),
        );
        turn.wait_for_snapshots();
        let exec1 = find_obs_id_for_gen(&turn, ITEM, gen1);
        turn.finish();
        mark_codex_turn_idle(&turn, &runtime, "turn-1");

        dispatch_next_turn(&turn);
        let gen2 = activate_codex_turn(&turn, &runtime, "turn-2");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-2",
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": SIZE_TEST },
                }
            }),
        );
        turn.wait_for_snapshots();
        let exec2 = find_obs_id_for_gen(&turn, ITEM, gen2);

        let terminal = if legacy {
            json!({
                "method": "codex/event/item_completed",
                "params": {
                    "conversationId": THREAD,
                    "msg": {
                        "turn_id": "turn-2",
                        "item": {
                            "type": "CommandExecution",
                            "id": ITEM,
                            "cwd": worktree_cwd,
                            "command": SIZE_TEST,
                            "status": "completed",
                            "exitCode": 0,
                            "aggregatedOutput": PASSING,
                        }
                    }
                }
            })
        } else {
            json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-2",
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": SIZE_TEST,
                        "status": "completed",
                        "exitCode": 0,
                        "aggregatedOutput": PASSING,
                    },
                }
            })
        };
        send_codex_msg(&turn, &runtime, &pending, &terminal);
        {
            let inner = turn.state.inner.lock().unwrap();
            assert_eq!(
                inner.test_run_observations[&exec1].summary.state,
                TestRunState::Unknown,
                "{label}"
            );
            assert_eq!(
                inner.test_run_observations[&exec2].summary.state,
                TestRunState::Unknown,
                "{label}"
            );
        }
        assert_eq!(
            running_exec_ids(&turn, ITEM).len(),
            2,
            "{label}: both markers retained"
        );
    }
}

/// Settled-earlier boundary: when A is cleanly settled (no open carry, no
/// unresolved collision), an explicit earlier-turn duplicate or bound RUN A
/// duplicate is ignored as AlreadyHandledEarlier without touching C, while C's
/// genuine turnless no-locator terminal routes to CurrentGeneration.
#[test]
fn ordinary_reused_item_settled_a_boundary_preserves_c_and_ignores_proven_a_duplicates() {
    let (turn, worktree) = two_turns("ordinary-reuse-boundary-39");
    let worktree_cwd = cwd(&worktree);
    let runtime = shared_runtime(&turn);
    let pending = Arc::new(Mutex::new(HashMap::new()));

    // Turn 1 (A): settled ordinary `cargo test`.
    let gen1 = activate_codex_turn(&turn, &runtime, "turn-1-a");
    send_codex_msg(
        &turn,
        &runtime,
        &pending,
        &json!({
            "method": "item/started",
            "params": {
                "threadId": THREAD,
                "turnId": "turn-1-a",
                "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": SIZE_TEST },
            }
        }),
    );
    send_codex_msg(
        &turn,
        &runtime,
        &pending,
        &json!({
            "method": "item/completed",
            "params": {
                "threadId": THREAD,
                "turnId": "turn-1-a",
                "item": {
                    "type": "commandExecution",
                    "id": ITEM,
                    "cwd": worktree_cwd,
                    "command": SIZE_TEST,
                    "status": "completed",
                    "exitCode": 0,
                    "aggregatedOutput": PASSING,
                },
            }
        }),
    );
    turn.wait_for_snapshots();
    let exec1 = find_obs_id_for_gen(&turn, ITEM, gen1);
    turn.finish();
    mark_codex_turn_idle(&turn, &runtime, "turn-1-a");

    // Turn 2 (C): active ordinary `cargo test` reusing ITEM.
    dispatch_next_turn(&turn);
    let gen2 = activate_codex_turn(&turn, &runtime, "turn-2-c");
    send_codex_msg(
        &turn,
        &runtime,
        &pending,
        &json!({
            "method": "item/started",
            "params": {
                "threadId": THREAD,
                "turnId": "turn-2-c",
                "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": SIZE_TEST },
            }
        }),
    );
    turn.wait_for_snapshots();
    let exec2 = find_obs_id_for_gen(&turn, ITEM, gen2);

    // Explicit earlier-turn duplicate of A must NOT touch C.
    send_codex_msg(
        &turn,
        &runtime,
        &pending,
        &json!({
            "method": "item/completed",
            "params": {
                "threadId": THREAD,
                "turnId": "turn-1-a",
                "item": {
                    "type": "commandExecution",
                    "id": ITEM,
                    "cwd": worktree_cwd,
                    "command": SIZE_TEST,
                    "status": "failed",
                    "exitCode": 1,
                    "aggregatedOutput": "FAILED",
                },
            }
        }),
    );
    {
        let inner = turn.state.inner.lock().unwrap();
        assert_eq!(
            inner.test_run_observations[&exec1].summary.state,
            TestRunState::Passed
        );
        assert_eq!(
            inner.test_run_observations[&exec2].summary.state,
            TestRunState::Running
        );
    }

    // Genuine turnless terminal for C routes to CurrentGeneration and settles C Passed.
    send_codex_msg(
        &turn,
        &runtime,
        &pending,
        &json!({
            "method": "item/completed",
            "params": {
                "threadId": THREAD,
                "item": {
                    "type": "commandExecution",
                    "id": ITEM,
                    "cwd": worktree_cwd,
                    "command": SIZE_TEST,
                    "status": "completed",
                    "exitCode": 0,
                    "aggregatedOutput": PASSING,
                },
            }
        }),
    );
    {
        let inner = turn.state.inner.lock().unwrap();
        assert_eq!(
            inner.test_run_observations[&exec1].summary.state,
            TestRunState::Passed
        );
        assert_eq!(
            inner.test_run_observations[&exec2].summary.state,
            TestRunState::Passed
        );
    }

    // Bound RUN A duplicate on cleanly settled focused A must also be ignored
    // without touching active C.
    let (turn_run, worktree_run) = two_turns("ordinary-reuse-boundary-39-run-a");
    let wt_cwd = cwd(&worktree_run);
    let rt_run = shared_runtime(&turn_run);
    let pending_run = Arc::new(Mutex::new(HashMap::new()));
    const FOCUSED_CMD: &str = "node scripts/test-launcher.mjs focused -- cargo test --lib";
    let run_id_a = "test-39aa1111-2222-4333-8444-aaaaaaaaaaaa";
    let dir_a = write_ordinary_focused_run(&worktree_run, &turn_run.session_id, run_id_a);

    let g1 = activate_codex_turn(&turn_run, &rt_run, "turn-1-a");
    send_codex_msg(
        &turn_run,
        &rt_run,
        &pending_run,
        &json!({
            "method": "item/started",
            "params": {
                "threadId": THREAD,
                "turnId": "turn-1-a",
                "item": { "type": "commandExecution", "id": ITEM, "cwd": wt_cwd, "command": FOCUSED_CMD },
            }
        }),
    );
    turn_run.wait_for_snapshots();
    let e1 = find_obs_id_for_gen(&turn_run, ITEM, g1);
    {
        let mut inner = turn_run.state.inner.lock().unwrap();
        let req = TestRunDisk::read(&dir_a, None).unwrap().request_identity;
        inner.test_run_observations.update(&e1, |row| {
            row.artifact = Some(TestRunObservedArtifact {
                run_id: run_id_a.to_owned(),
                run_directory: test_run_display_path(&dir_a),
                request_identity: req,
                terminal_digest: None,
            });
            row.clone()
        });
    }
    send_codex_msg(
        &turn_run,
        &rt_run,
        &pending_run,
        &json!({
            "method": "item/completed",
            "params": {
                "threadId": THREAD,
                "turnId": "turn-1-a",
                "item": {
                    "type": "commandExecution",
                    "id": ITEM,
                    "cwd": wt_cwd,
                    "command": FOCUSED_CMD,
                    "status": "completed",
                    "exitCode": 0,
                    "aggregatedOutput": format!("RUN {}\n{PASSING}\n", dir_a.display()),
                },
            }
        }),
    );
    turn_run.finish();
    mark_codex_turn_idle(&turn_run, &rt_run, "turn-1-a");

    dispatch_next_turn(&turn_run);
    let g2 = activate_codex_turn(&turn_run, &rt_run, "turn-2-c");
    send_codex_msg(
        &turn_run,
        &rt_run,
        &pending_run,
        &json!({
            "method": "item/started",
            "params": {
                "threadId": THREAD,
                "turnId": "turn-2-c",
                "item": { "type": "commandExecution", "id": ITEM, "cwd": wt_cwd, "command": FOCUSED_CMD },
            }
        }),
    );
    turn_run.wait_for_snapshots();
    let e2 = find_obs_id_for_gen(&turn_run, ITEM, g2);

    // Late duplicate carrying RUN A arrives while C is running -> ignored, C stays Running.
    send_codex_msg(
        &turn_run,
        &rt_run,
        &pending_run,
        &json!({
            "method": "item/completed",
            "params": {
                "threadId": THREAD,
                "item": {
                    "type": "commandExecution",
                    "id": ITEM,
                    "cwd": wt_cwd,
                    "command": FOCUSED_CMD,
                    "status": "failed",
                    "exitCode": 1,
                    "aggregatedOutput": format!("RUN {}\nFAILED\n", dir_a.display()),
                },
            }
        }),
    );
    {
        let inner = turn_run.state.inner.lock().unwrap();
        assert_eq!(
            inner.test_run_observations[&e1].summary.state,
            TestRunState::Passed
        );
        assert_eq!(
            inner.test_run_observations[&e2].summary.state,
            TestRunState::Running
        );
    }

    // Genuine turnless terminal for C settles C Passed.
    send_codex_msg(
        &turn_run,
        &rt_run,
        &pending_run,
        &json!({
            "method": "item/completed",
            "params": {
                "threadId": THREAD,
                "item": {
                    "type": "commandExecution",
                    "id": ITEM,
                    "cwd": wt_cwd,
                    "command": FOCUSED_CMD,
                    "status": "completed",
                    "exitCode": 0,
                    "aggregatedOutput": PASSING,
                },
            }
        }),
    );
    {
        let inner = turn_run.state.inner.lock().unwrap();
        assert_eq!(
            inner.test_run_observations[&e2].summary.state,
            TestRunState::Passed
        );
    }

    // Unowned turnless duplicate on a cleanly settled Turn-1 key during Turn 2
    // (where Turn 2 never started `ITEM`, only a distinct check) drops without
    // adding a command card, observation, or check credit in Turn 2, across
    // both typed (`item/completed`) and legacy (`codex/event/item_completed`)
    // envelopes.
    for (variant, legacy) in [("typed", false), ("legacy", true)] {
        let (turn_dup, wt_dup) = two_turns(&format!("ordinary-reuse-unowned-dup-{variant}"));
        let dup_cwd = cwd(&wt_dup);
        let rt_dup = shared_runtime(&turn_dup);
        let pending_dup = Arc::new(Mutex::new(HashMap::new()));

        // Turn 1: settle `ITEM` cleanly.
        let dup_g1 = activate_codex_turn(&turn_dup, &rt_dup, "turn-dup-1");
        send_codex_msg(
            &turn_dup,
            &rt_dup,
            &pending_dup,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-dup-1",
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": dup_cwd, "command": SIZE_TEST },
                }
            }),
        );
        send_codex_msg(
            &turn_dup,
            &rt_dup,
            &pending_dup,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-dup-1",
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": dup_cwd,
                        "command": SIZE_TEST,
                        "status": "completed",
                        "exitCode": 0,
                        "aggregatedOutput": PASSING,
                    },
                }
            }),
        );
        turn_dup.wait_for_snapshots();
        let dup_e1 = find_obs_id_for_gen(&turn_dup, ITEM, dup_g1);
        turn_dup.finish();
        mark_codex_turn_idle(&turn_dup, &rt_dup, "turn-dup-1");

        // Turn 2: active with NO start on `ITEM` (only a distinct key), plus a
        // peer session with an open carried gate in the same worktree.
        dispatch_next_turn(&turn_dup);
        let dup_g2 = activate_codex_turn(&turn_dup, &rt_dup, "turn-dup-2");
        send_codex_msg(
            &turn_dup,
            &rt_dup,
            &pending_dup,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-dup-2",
                    "item": { "type": "commandExecution", "id": "other-turn-2-item", "cwd": dup_cwd, "command": SIZE_TEST },
                }
            }),
        );
        turn_dup.wait_for_snapshots();

        let peer_id = {
            let project_id = turn_dup.record(|record| record.session.project_id.clone().unwrap());
            let peer =
                create_test_project_session(&turn_dup.state, Agent::Codex, &project_id, &wt_dup);
            let mut inner = turn_dup.state.inner.lock().unwrap();
            let owner_idx = inner.find_session_index(&turn_dup.session_id).unwrap();
            let seed_check = inner.sessions[owner_idx]
                .engram
                .active_turn_checks
                .iter()
                .find(|c| c.key == "other-turn-2-item")
                .expect("Turn 2 check present")
                .clone();
            let mut peer_carried = engram_new_carried_check(
                &EngramControlWorkBinding {
                    root_execution_id: format!("exec-peer-{variant}"),
                    work_id: format!("work-peer-{variant}"),
                    run_id: format!("run-peer-{variant}"),
                    work_revision: 1,
                    claim_id: format!("claim-peer-{variant}"),
                    claim_fence: 1,
                },
                1,
                seed_check,
                None,
            );
            peer_carried.check.key = "peer-gate".to_owned();
            peer_carried.check.end = None;
            peer_carried.check.ended_at = None;
            peer_carried.terminal_at = None;
            peer_carried.fence = None;
            let peer_idx = inner.find_session_index(&peer).unwrap();
            inner.sessions[peer_idx]
                .engram
                .carried_checks
                .push(peer_carried);
            peer
        };

        let cards_before = turn_dup.record(|record| {
            record
                .session
                .messages
                .iter()
                .filter(|m| matches!(m, Message::Command { .. }))
                .count()
        });
        let dup_frame = if legacy {
            json!({
                "method": "codex/event/item_completed",
                "params": {
                    "conversationId": THREAD,
                    "msg": {
                        "item": {
                            "type": "CommandExecution",
                            "id": ITEM,
                            "cwd": dup_cwd,
                            "command": SIZE_TEST,
                            "status": "completed",
                            "exitCode": 0,
                            "aggregatedOutput": PASSING,
                        }
                    }
                }
            })
        } else {
            json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": dup_cwd,
                        "command": SIZE_TEST,
                        "status": "completed",
                        "exitCode": 0,
                        "aggregatedOutput": PASSING,
                    },
                }
            })
        };
        send_codex_msg(&turn_dup, &rt_dup, &pending_dup, &dup_frame);
        turn_dup.wait_for_snapshots();

        let cards_after = turn_dup.record(|record| {
            record
                .session
                .messages
                .iter()
                .filter(|m| matches!(m, Message::Command { .. }))
                .count()
        });
        assert_eq!(
            cards_after, cards_before,
            "{variant}: unowned turnless duplicate must not add a command card in Turn 2"
        );
        let (obs_gen2_for_item, e1_state, peer_fence) = {
            let inner = turn_dup.state.inner.lock().unwrap();
            let gen2_count = inner
                .test_run_observations
                .values()
                .filter(|row| {
                    row.tool_identity == sha256_hex(ITEM.as_bytes())
                        && row.turn_generation == dup_g2
                })
                .count();
            let peer_idx = inner.find_session_index(&peer_id).unwrap();
            (
                gen2_count,
                inner.test_run_observations[&dup_e1].summary.state,
                inner.sessions[peer_idx].engram.carried_checks[0]
                    .fence
                    .clone(),
            )
        };
        assert_eq!(
            obs_gen2_for_item, 0,
            "{variant}: unowned turnless duplicate must not create a Turn-2 observation"
        );
        assert_eq!(e1_state, TestRunState::Passed);
        assert!(
            peer_fence.as_deref().is_some_and(
                |line| line.contains("ran a command there whose start TermAl was not told")
            ),
            "{variant}: unowned turnless duplicate must still fence peer carried gate, got: {peer_fence:?}"
        );
        turn_dup.record(|record| {
            let current_turn_ref = record.engram.observed_turn_ref().unwrap().to_owned();
            let current_checks: Vec<_> = record
                .engram
                .active_turn_checks
                .iter()
                .filter(|c| c.host_turn_ref == current_turn_ref)
                .collect();
            assert_eq!(
                current_checks.len(),
                1,
                "{variant}: Turn 2 must have only its own started check"
            );
            assert_eq!(current_checks[0].key, "other-turn-2-item");
            assert!(
                current_checks[0].end.is_none(),
                "{variant}: unowned turnless duplicate must neither end nor credit Turn 2 checks"
            );
        });
    }
}

/// Unresolved collision tail shielding, same-turn exact RUN cleanup,
/// contradictory RUN non-downgrade, and non-test command isolation.
#[test]
fn ordinary_reused_item_shields_unresolved_tail_ignores_contradictory_run_and_isolates_non_test() {
    const FOCUSED_CMD: &str = "node scripts/test-launcher.mjs focused -- cargo test --lib";

    // Part 1: unresolved collision-retained B shields same-command active C
    // from a turnless no-locator tail, and exact RUN B clears B even before
    // the colliding turn closes.
    {
        let (turn, worktree) = two_turns("ordinary-reuse-unresolved-tail-shield");
        let worktree_cwd = cwd(&worktree);
        let runtime = shared_runtime(&turn);
        let pending = Arc::new(Mutex::new(HashMap::new()));

        let run_id_a = "test-51aa1111-2222-4333-8444-aaaaaaaaaaaa";
        let run_id_b = "test-51bb1111-2222-4333-8444-bbbbbbbbbbbb";
        let dir_a = write_ordinary_focused_run(&worktree, &turn.session_id, run_id_a);
        let dir_b = write_ordinary_focused_run(&worktree, &turn.session_id, run_id_b);

        let gen_a = activate_codex_turn(&turn, &runtime, "turn-1-a");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-1-a",
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": FOCUSED_CMD },
                }
            }),
        );
        turn.wait_for_snapshots();
        let exec_a = find_obs_id_for_gen(&turn, ITEM, gen_a);
        {
            let mut inner = turn.state.inner.lock().unwrap();
            let req = TestRunDisk::read(&dir_a, None).unwrap().request_identity;
            inner.test_run_observations.update(&exec_a, |row| {
                row.artifact = Some(TestRunObservedArtifact {
                    run_id: run_id_a.to_owned(),
                    run_directory: test_run_display_path(&dir_a),
                    request_identity: req,
                    terminal_digest: None,
                });
                row.clone()
            });
        }
        turn.finish();
        mark_codex_turn_idle(&turn, &runtime, "turn-1-a");

        dispatch_next_turn(&turn);
        let gen_b = activate_codex_turn(&turn, &runtime, "turn-2-b");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-2-b",
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": FOCUSED_CMD },
                }
            }),
        );
        turn.wait_for_snapshots();
        let exec_b = find_obs_id_for_gen(&turn, ITEM, gen_b);
        {
            let mut inner = turn.state.inner.lock().unwrap();
            let req = TestRunDisk::read(&dir_b, None).unwrap().request_identity;
            inner.test_run_observations.update(&exec_b, |row| {
                row.artifact = Some(TestRunObservedArtifact {
                    run_id: run_id_b.to_owned(),
                    run_directory: test_run_display_path(&dir_b),
                    request_identity: req,
                    terminal_digest: None,
                });
                row.clone()
            });
        }

        // Collide A and B without locator -> both Unknown, both markers retained.
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": FOCUSED_CMD,
                        "status": "completed",
                        "exitCode": 0,
                        "aggregatedOutput": PASSING,
                    },
                }
            }),
        );
        assert_eq!(running_exec_ids(&turn, ITEM).len(), 2);

        // Exact RUN B arrives BEFORE Turn 2 closes -> clears ONLY exec_b, retains exec_a.
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": FOCUSED_CMD,
                        "status": "completed",
                        "exitCode": 0,
                        "aggregatedOutput": format!("RUN {}\n{PASSING}\n", dir_b.display()),
                    },
                }
            }),
        );
        assert_eq!(running_exec_ids(&turn, ITEM), vec![Some(exec_a.clone())]);
        turn.finish();
        mark_codex_turn_idle(&turn, &runtime, "turn-2-b");

        // Turn 3 (C): starts SAME FOCUSED_CMD while exec_a is STILL collision-retained.
        // A no-locator FOCUSED_CMD terminal must NOT credit C as Passed; C settles Unknown
        // and retains its own marker alongside exec_a.
        dispatch_next_turn(&turn);
        let gen_c = activate_codex_turn(&turn, &runtime, "turn-3-c");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-3-c",
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": FOCUSED_CMD },
                }
            }),
        );
        turn.wait_for_snapshots();
        let exec_c = find_obs_id_for_gen(&turn, ITEM, gen_c);
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": FOCUSED_CMD,
                        "status": "completed",
                        "exitCode": 0,
                        "aggregatedOutput": PASSING,
                    },
                }
            }),
        );
        {
            let inner = turn.state.inner.lock().unwrap();
            assert_eq!(
                inner.test_run_observations[&exec_c].summary.state,
                TestRunState::Unknown
            );
            assert_eq!(inner.test_run_observations[&exec_c].summary.exit_code, None);
        }
        let markers = running_exec_ids(&turn, ITEM);
        assert_eq!(
            markers.len(),
            2,
            "exec_a and exec_c must both be retained: {markers:?}"
        );
        assert!(markers.contains(&Some(exec_a)));
        assert!(markers.contains(&Some(exec_c)));
    }

    // Part 2: Non-test `echo ok` reusing ITEM while carried cargo test is open
    // finishes `echo ok` card cleanly without disturbing carried cargo test;
    // contradictory RUN locator owned by another session never downgrades to
    // weaker matching.
    {
        let (turn, worktree) = two_turns("ordinary-reuse-non-test-and-contradictory-run");
        let worktree_cwd = cwd(&worktree);
        let runtime = shared_runtime(&turn);
        let pending = Arc::new(Mutex::new(HashMap::new()));

        let foreign_run_id = "test-52ff1111-2222-4333-8444-ffffffffffff";
        let foreign_dir = write_ordinary_focused_run(&worktree, "other-session", foreign_run_id);
        {
            let mut inner = turn.state.inner.lock().unwrap();
            let req = TestRunDisk::read(&foreign_dir, None)
                .unwrap()
                .request_identity;
            inner.test_run_registrations.insert(
                foreign_run_id.to_owned(),
                TestRunRegistration {
                    run_id: foreign_run_id.to_owned(),
                    native_origin: None,
                    causal_binding: None,
                    typed_launch_admitted: false,
                    pending_plain_writer: Default::default(),
                    native_completion: None,
                    native_completion_refusal: None,
                    source_owner: None,
                    project_id: None,
                    run_directory: test_run_display_path(&foreign_dir),
                    locator_identity: None,
                    worktree: worktree_cwd.clone(),
                    request_identity: req.unwrap_or_else(|| "other-session-req".to_owned()),
                    initiating_session_id: "other-session".to_owned(),
                    owning_session_id: "other-session".to_owned(),
                    creator_pid: None,
                    registered_at: test_run_timestamp(),
                    started_at: None,
                    preset: TestRunPreset::Focused,
                    detached: Some(false),
                    stage_names: Vec::new(),
                    declared: None,
                    declared_native: None,
                    declared_terminal: None,
                    work_binding: None,
                    named_root: None,
                    authority_store: None,
                    validated_unbound: true,
                    monitoring_interrupted_at: None,
                    verification_record: None,
                    retired_check_disposition: None,
                    settlement_notice_undelivered: false,
                },
            );
        }

        let gen1 = activate_codex_turn(&turn, &runtime, "turn-1-a");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-1-a",
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": FOCUSED_CMD },
                }
            }),
        );
        turn.wait_for_snapshots();
        let exec1 = find_obs_id_for_gen(&turn, ITEM, gen1);
        turn.finish();
        mark_codex_turn_idle(&turn, &runtime, "turn-1-a");

        // Contradictory RUN owned by another session arrives idle -> dropped,
        // never downgrades to settle exec1.
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": FOCUSED_CMD,
                        "status": "completed",
                        "exitCode": 0,
                        "aggregatedOutput": format!("RUN {}\n{PASSING}\n", foreign_dir.display()),
                    },
                }
            }),
        );
        {
            let inner = turn.state.inner.lock().unwrap();
            assert_eq!(
                inner.test_run_observations[&exec1].summary.state,
                TestRunState::Running
            );
        }

        // Turn 2: non-test `echo ok` reuses ITEM -> finishes Success without
        // disturbing carried FOCUSED_CMD.
        dispatch_next_turn(&turn);
        let _gen2 = activate_codex_turn(&turn, &runtime, "turn-2-echo");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-2-echo",
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": "echo ok" },
                }
            }),
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": "echo ok",
                        "status": "completed",
                        "exitCode": 0,
                        "aggregatedOutput": "ok\n",
                    },
                }
            }),
        );
        {
            let inner = turn.state.inner.lock().unwrap();
            assert_eq!(
                inner.test_run_observations[&exec1].summary.state,
                TestRunState::Running
            );
        }
        turn.record(|record| {
            assert_eq!(record.engram.carried_checks.len(), 1);
            assert!(record.engram.carried_checks[0].check.end.is_none());
            assert!(record.session.messages.iter().any(|m| {
                matches!(
                    m,
                    Message::Command { command, status, .. }
                        if command == "echo ok" && *status == CommandStatus::Success
                )
            }));
        });
    }

    // Part 3: Completion-only distinct command `echo ok` (no `item/started`)
    // reusing ITEM while earlier ordinary FOCUSED_CMD (A) is still open:
    // - on a provisional turn or without a matching turn tag, stays Ambiguous
    //   (no card created, A untouched);
    // - with an explicit tag matching confirmed active Turn B, records B's
    //   card/status/output once without touching A's observation, carried
    //   check, or running marker;
    // - delivering a duplicate completion-only `echo ok` updates in place and
    //   does not create a second command card.
    {
        let (turn, worktree) = two_turns("ordinary-reuse-completion-only-non-test");
        let worktree_cwd = cwd(&worktree);
        let runtime = shared_runtime(&turn);
        let pending = Arc::new(Mutex::new(HashMap::new()));

        let gen_a = activate_codex_turn(&turn, &runtime, "turn-1-a");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-1-a",
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": FOCUSED_CMD },
                }
            }),
        );
        turn.wait_for_snapshots();
        let exec_a = find_obs_id_for_gen(&turn, ITEM, gen_a);
        turn.finish();
        mark_codex_turn_idle(&turn, &runtime, "turn-1-a");

        // Provisional turn control: completion-only `echo provisional` without
        // confirmed turn tag must remain Ambiguous (no card, A untouched).
        dispatch_next_turn(&turn);
        let gen_prov = turn.record(|record| record.active_turn_generation);
        {
            let mut sessions = runtime.sessions.lock().unwrap();
            let shared = sessions.get_mut(&turn.session_id).unwrap();
            shared.turn_id = Some("turn-2-provisional".to_owned());
            shared.turn_started = true;
            shared.turn_started_before_response = false;
            shared.turn_id_provisional = true;
            shared.completed_turn_id = None;
            shared.active_turn_generation = Some(gen_prov);
            shared.launch_calls = Default::default();
            shared.recorder = Default::default();
        }
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-2-provisional",
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": "echo provisional",
                        "status": "completed",
                        "exitCode": 0,
                        "aggregatedOutput": "provisional\n",
                    },
                }
            }),
        );
        turn.record(|record| {
            assert!(!record.session.messages.iter().any(|m| {
                matches!(m, Message::Command { command, .. } if command == "echo provisional")
            }));
        });
        turn.finish();
        mark_codex_turn_idle(&turn, &runtime, "turn-2-provisional");

        // Confirmed active Turn B: untagged completion-only `echo untagged`
        // must remain Ambiguous, while explicitly tagged completion-only
        // `echo ok` renders one card and leaves A completely untouched.
        dispatch_next_turn(&turn);
        let _gen_b = activate_codex_turn(&turn, &runtime, "turn-3-echo");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": "echo untagged",
                        "status": "completed",
                        "exitCode": 0,
                        "aggregatedOutput": "untagged\n",
                    },
                }
            }),
        );
        turn.record(|record| {
            assert!(!record.session.messages.iter().any(|m| {
                matches!(m, Message::Command { command, .. } if command == "echo untagged")
            }));
        });

        let completion_only_echo = json!({
            "method": "item/completed",
            "params": {
                "threadId": THREAD,
                "turnId": "turn-3-echo",
                "item": {
                    "type": "commandExecution",
                    "id": ITEM,
                    "cwd": worktree_cwd,
                    "command": "echo ok",
                    "status": "completed",
                    "exitCode": 0,
                    "aggregatedOutput": "ok\n",
                },
            }
        });
        send_codex_msg(&turn, &runtime, &pending, &completion_only_echo);
        let first_msg_count = turn.record(|record| {
            let echo_cards: Vec<_> = record
                .session
                .messages
                .iter()
                .filter_map(|m| match m {
                    Message::Command {
                        command,
                        output,
                        status,
                        ..
                    } if command == "echo ok" => Some((output.as_str(), *status)),
                    _ => None,
                })
                .collect();
            assert_eq!(echo_cards, vec![("ok\n", CommandStatus::Success)]);
            assert_eq!(record.engram.carried_checks.len(), 1);
            assert!(record.engram.carried_checks[0].check.end.is_none());
            record.session.messages.len()
        });
        {
            let inner = turn.state.inner.lock().unwrap();
            assert_eq!(
                inner.test_run_observations[&exec_a].summary.state,
                TestRunState::Running
            );
            assert!(
                inner.test_run_observations[&exec_a]
                    .summary
                    .ended_at
                    .is_none()
            );
        }
        assert_eq!(running_exec_ids(&turn, ITEM), vec![Some(exec_a.clone())]);

        // Duplicate delivery of the exact same completion-only `echo ok` must
        // not create a second command card or disturb A.
        send_codex_msg(&turn, &runtime, &pending, &completion_only_echo);
        turn.record(|record| {
            assert_eq!(record.session.messages.len(), first_msg_count);
            let echo_cards: Vec<_> = record
                .session
                .messages
                .iter()
                .filter_map(|m| match m {
                    Message::Command {
                        command,
                        output,
                        status,
                        ..
                    } if command == "echo ok" => Some((output.as_str(), *status)),
                    _ => None,
                })
                .collect();
            assert_eq!(echo_cards, vec![("ok\n", CommandStatus::Success)]);
            assert_eq!(record.engram.carried_checks.len(), 1);
            assert!(record.engram.carried_checks[0].check.end.is_none());
        });
        {
            let inner = turn.state.inner.lock().unwrap();
            assert_eq!(
                inner.test_run_observations[&exec_a].summary.state,
                TestRunState::Running
            );
            assert!(
                inner.test_run_observations[&exec_a]
                    .summary
                    .ended_at
                    .is_none()
            );
        }
        assert_eq!(running_exec_ids(&turn, ITEM), vec![Some(exec_a.clone())]);

        // Delayed same-key `inProgress` snapshot after accepted completion-only
        // `echo ok` must be dropped and must NOT reopen the finished card back
        // to `Running` or overwrite its output.
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-3-echo",
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": "echo ok",
                        "status": "inProgress",
                        "aggregatedOutput": "stale progress\n",
                    },
                }
            }),
        );
        turn.record(|record| {
            assert_eq!(record.session.messages.len(), first_msg_count);
            let echo_cards: Vec<_> = record
                .session
                .messages
                .iter()
                .filter_map(|m| match m {
                    Message::Command {
                        command,
                        output,
                        status,
                        ..
                    } if command == "echo ok" => Some((output.as_str(), *status)),
                    _ => None,
                })
                .collect();
            assert_eq!(
                echo_cards,
                vec![("ok\n", CommandStatus::Success)],
                "delayed inProgress snapshot must not reopen accepted completion-only card"
            );
            assert_eq!(record.engram.carried_checks.len(), 1);
            assert!(record.engram.carried_checks[0].check.end.is_none());
        });
        assert_eq!(running_exec_ids(&turn, ITEM), vec![Some(exec_a.clone())]);

        // A real next-turn start on the same ITEM after completion-only retirement
        // must still work normally without touching A.
        turn.finish();
        mark_codex_turn_idle(&turn, &runtime, "turn-3-echo");
        dispatch_next_turn(&turn);
        let _gen_next = activate_codex_turn(&turn, &runtime, "turn-4-next");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-4-next",
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": "echo next",
                    },
                }
            }),
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-4-next",
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": "echo next",
                        "status": "completed",
                        "exitCode": 0,
                        "aggregatedOutput": "next\n",
                    },
                }
            }),
        );
        turn.record(|record| {
            assert!(record.session.messages.iter().any(|m| {
                matches!(
                    m,
                    Message::Command { command, output, status, .. }
                        if command == "echo next" && output == "next\n" && *status == CommandStatus::Success
                )
            }));
            assert_eq!(record.engram.carried_checks.len(), 1);
            assert!(record.engram.carried_checks[0].check.end.is_none());
        });

        // Completion-only recognized test command (`cargo test --lib beta`)
        // explicitly tagged with a confirmed active turn while A is open:
        // records B's card without touching A's observation/carried check/marker
        // and without creating a Passed observation or awarding test credit.
        turn.finish();
        mark_codex_turn_idle(&turn, &runtime, "turn-4-next");
        dispatch_next_turn(&turn);
        let gen_test = activate_codex_turn(&turn, &runtime, "turn-5-recognized-test");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-5-recognized-test",
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": "cargo test --lib beta",
                        "status": "completed",
                        "exitCode": 0,
                        "aggregatedOutput": PASSING,
                    },
                }
            }),
        );
        turn.record(|record| {
            assert!(record.session.messages.iter().any(|m| {
                matches!(
                    m,
                    Message::Command { command, status, .. }
                        if command == "cargo test --lib beta" && *status == CommandStatus::Success
                )
            }));
            assert_eq!(record.engram.carried_checks.len(), 1);
            assert!(record.engram.carried_checks[0].check.end.is_none());
            assert!(
                record.engram.active_turn_checks.is_empty(),
                "completion-only recognized test must not create or credit an active check"
            );
        });
        {
            let inner = turn.state.inner.lock().unwrap();
            assert_eq!(
                inner.test_run_observations[&exec_a].summary.state,
                TestRunState::Running
            );
            assert!(
                inner.test_run_observations[&exec_a]
                    .summary
                    .ended_at
                    .is_none()
            );
            assert!(
                !inner
                    .test_run_observations
                    .values()
                    .any(|row| row.turn_generation == gen_test),
                "completion-only recognized test must not create a Passed observation for turn 5"
            );
        }
        assert_eq!(running_exec_ids(&turn, ITEM), vec![Some(exec_a)]);
    }
}

/// Regression coverage for explicit earlier-turn fencing, like-for-like
/// provider cwd matching (`pushd`), literal `RUN:` marker-cleanup proof,
/// conflicting/unregistered locator non-downgrade, and mixed selected-key
/// preservation.
#[test]
fn ordinary_reused_item_fences_earlier_turn_pushd_cwd_literal_run_and_mixed_selected() {
    const FOCUSED_CMD: &str = "node scripts/test-launcher.mjs focused -- cargo test --lib";

    // 1. Settled A ("turn-1-a") + open carried B ("turn-2-b"): duplicate tagged
    //    "turn-1-a" (both while idle and while Turn 3 C is active) must NOT
    //    settle B or drop B's overlap marker.
    {
        let (turn, worktree) = two_turns("ordinary-reuse-explicit-turn-fence");
        let worktree_cwd = cwd(&worktree);
        let runtime = shared_runtime(&turn);
        let pending = Arc::new(Mutex::new(HashMap::new()));

        let gen_a = activate_codex_turn(&turn, &runtime, "turn-1-a");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-1-a",
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": SIZE_TEST },
                }
            }),
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-1-a",
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": SIZE_TEST,
                        "status": "completed",
                        "exitCode": 0,
                        "aggregatedOutput": PASSING,
                    },
                }
            }),
        );
        turn.wait_for_snapshots();
        let exec_a = find_obs_id_for_gen(&turn, ITEM, gen_a);
        turn.finish();
        mark_codex_turn_idle(&turn, &runtime, "turn-1-a");

        // Turn 2 (B): open carried execution reusing ITEM with same command.
        dispatch_next_turn(&turn);
        let gen_b = activate_codex_turn(&turn, &runtime, "turn-2-b");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-2-b",
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": SIZE_TEST },
                }
            }),
        );
        turn.wait_for_snapshots();
        let exec_b = find_obs_id_for_gen(&turn, ITEM, gen_b);
        turn.finish();
        mark_codex_turn_idle(&turn, &runtime, "turn-2-b");

        // Idle duplicate explicitly tagged "turn-1-a" -> must leave B Running + marker intact.
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-1-a",
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": SIZE_TEST,
                        "status": "failed",
                        "exitCode": 1,
                        "aggregatedOutput": "FAILED",
                    },
                }
            }),
        );
        {
            let inner = turn.state.inner.lock().unwrap();
            assert_eq!(
                inner.test_run_observations[&exec_a].summary.state,
                TestRunState::Passed
            );
            assert_eq!(
                inner.test_run_observations[&exec_b].summary.state,
                TestRunState::Running
            );
        }
        assert_eq!(running_exec_ids(&turn, ITEM), vec![Some(exec_b.clone())]);

        // Active Turn 3 (C): another duplicate explicitly tagged "turn-1-a" -> still no-op.
        dispatch_next_turn(&turn);
        let _gen_c = activate_codex_turn(&turn, &runtime, "turn-3-c");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-1-a",
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": SIZE_TEST,
                        "status": "failed",
                        "exitCode": 1,
                        "aggregatedOutput": "FAILED",
                    },
                }
            }),
        );
        {
            let inner = turn.state.inner.lock().unwrap();
            assert_eq!(
                inner.test_run_observations[&exec_b].summary.state,
                TestRunState::Running
            );
        }
        assert_eq!(running_exec_ids(&turn, ITEM), vec![Some(exec_b)]);
    }

    // 2. Carried `pushd "<sub_dir>" && cargo test` with provider cwd == worktree:
    //    late terminal in Turn 2 (with no current call on ITEM) MUST settle it Passed.
    {
        let (turn, worktree) = two_turns("ordinary-reuse-pushd-provider-cwd");
        let worktree_cwd = cwd(&worktree);
        let sub_dir = worktree.join("subpkg");
        fs::create_dir_all(&sub_dir).unwrap();
        let pushd_cmd = format!("pushd \"{}\" && {SIZE_TEST}", sub_dir.display());
        let runtime = shared_runtime(&turn);
        let pending = Arc::new(Mutex::new(HashMap::new()));

        let gen1 = activate_codex_turn(&turn, &runtime, "turn-1-pushd");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-1-pushd",
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": pushd_cmd },
                }
            }),
        );
        turn.wait_for_snapshots();
        let exec1 = find_obs_id_for_gen(&turn, ITEM, gen1);
        turn.finish();
        mark_codex_turn_idle(&turn, &runtime, "turn-1-pushd");

        dispatch_next_turn(&turn);
        let _gen2 = activate_codex_turn(&turn, &runtime, "turn-2-other");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": pushd_cmd,
                        "status": "completed",
                        "exitCode": 0,
                        "aggregatedOutput": PASSING,
                    },
                }
            }),
        );
        wait_for_carried_snapshots(&turn);
        {
            let inner = turn.state.inner.lock().unwrap();
            assert_eq!(
                inner.test_run_observations[&exec1].summary.state,
                TestRunState::Passed,
                "pushd carried check must settle Passed via like-for-like provider cwd"
            );
        }
        assert!(running_exec_ids(&turn, ITEM).is_empty());
    }

    // 3. Literal RUN proof for marker cleanup (results:-only and STARTED-only
    //    must NOT release a collision-retained marker; literal RUN DOES) +
    //    conflicting RUN lines and third unregistered RUN never downgrade to
    //    collision against two already-bound open launchers.
    {
        let (turn, worktree) = two_turns("ordinary-reuse-literal-run-and-third-dir");
        let worktree_cwd = cwd(&worktree);
        let runtime = shared_runtime(&turn);
        let pending = Arc::new(Mutex::new(HashMap::new()));

        let run_id_a = "test-61aa1111-2222-4333-8444-aaaaaaaaaaaa";
        let run_id_b = "test-61bb1111-2222-4333-8444-bbbbbbbbbbbb";
        let run_id_c = "test-61cc1111-2222-4333-8444-cccccccccccc";
        let dir_a = write_ordinary_focused_run(&worktree, &turn.session_id, run_id_a);
        let dir_b = write_ordinary_focused_run(&worktree, &turn.session_id, run_id_b);
        let dir_c = write_ordinary_focused_run(&worktree, &turn.session_id, run_id_c);

        // Two open bound launchers (A and B) both carried/open on ITEM.
        let gen_a = activate_codex_turn(&turn, &runtime, "turn-1-a");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-1-a",
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": FOCUSED_CMD },
                }
            }),
        );
        turn.wait_for_snapshots();
        let exec_a = find_obs_id_for_gen(&turn, ITEM, gen_a);
        {
            let mut inner = turn.state.inner.lock().unwrap();
            let req = TestRunDisk::read(&dir_a, None).unwrap().request_identity;
            inner.test_run_observations.update(&exec_a, |row| {
                row.artifact = Some(TestRunObservedArtifact {
                    run_id: run_id_a.to_owned(),
                    run_directory: test_run_display_path(&dir_a),
                    request_identity: req,
                    terminal_digest: None,
                });
                row.clone()
            });
        }
        turn.finish();
        mark_codex_turn_idle(&turn, &runtime, "turn-1-a");

        dispatch_next_turn(&turn);
        let gen_b = activate_codex_turn(&turn, &runtime, "turn-2-b");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-2-b",
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": FOCUSED_CMD },
                }
            }),
        );
        turn.wait_for_snapshots();
        let exec_b = find_obs_id_for_gen(&turn, ITEM, gen_b);
        {
            let mut inner = turn.state.inner.lock().unwrap();
            let req = TestRunDisk::read(&dir_b, None).unwrap().request_identity;
            inner.test_run_observations.update(&exec_b, |row| {
                row.artifact = Some(TestRunObservedArtifact {
                    run_id: run_id_b.to_owned(),
                    run_directory: test_run_display_path(&dir_b),
                    request_identity: req,
                    terminal_digest: None,
                });
                row.clone()
            });
        }
        turn.finish();
        mark_codex_turn_idle(&turn, &runtime, "turn-2-b");

        // Idle terminal with third unregistered RUN C must NOT invalidate bound A or B!
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": FOCUSED_CMD,
                        "status": "completed",
                        "exitCode": 0,
                        "aggregatedOutput": format!("RUN {}\n{PASSING}\n", dir_c.display()),
                    },
                }
            }),
        );
        // Idle terminal with conflicting RUN A + RUN B must NOT invalidate bound A or B!
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": FOCUSED_CMD,
                        "status": "completed",
                        "exitCode": 0,
                        "aggregatedOutput": format!("RUN {}\nRUN {}\n{PASSING}\n", dir_a.display(), dir_b.display()),
                    },
                }
            }),
        );
        {
            let inner = turn.state.inner.lock().unwrap();
            assert_eq!(
                inner.test_run_observations[&exec_a].summary.state,
                TestRunState::Running
            );
            assert_eq!(
                inner.test_run_observations[&exec_b].summary.state,
                TestRunState::Running
            );
        }

        // Now deliver a genuinely no-locator idle terminal -> collides A and B to Unknown.
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": FOCUSED_CMD,
                        "status": "completed",
                        "exitCode": 0,
                        "aggregatedOutput": PASSING,
                    },
                }
            }),
        );
        assert_eq!(running_exec_ids(&turn, ITEM).len(), 2);

        // results:-only and STARTED-only terminals MUST NOT clear exec_a's marker!
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": FOCUSED_CMD,
                        "status": "completed",
                        "exitCode": 0,
                        "aggregatedOutput": format!("results: {}/results.json\n", dir_a.display()),
                    },
                }
            }),
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": FOCUSED_CMD,
                        "status": "completed",
                        "exitCode": 0,
                        "aggregatedOutput": format!("STARTED {}\n", dir_a.display()),
                    },
                }
            }),
        );
        assert_eq!(
            running_exec_ids(&turn, ITEM).len(),
            2,
            "results:-only and STARTED-only frames must NOT release collision-retained markers"
        );
        let (ended_a_before, ended_b_before) = {
            let inner = turn.state.inner.lock().unwrap();
            let obs_a = &inner.test_run_observations[&exec_a];
            let obs_b = &inner.test_run_observations[&exec_b];
            assert_eq!(obs_a.summary.state, TestRunState::Unknown);
            assert_eq!(obs_a.summary.exit_code, None);
            assert_eq!(obs_b.summary.state, TestRunState::Unknown);
            assert_eq!(obs_b.summary.exit_code, None);
            (
                obs_a.summary.ended_at.clone(),
                obs_b.summary.ended_at.clone(),
            )
        };

        let assert_both_markers_unknown_no_credit = |stage: &str| {
            assert_eq!(
                running_exec_ids(&turn, ITEM).len(),
                2,
                "{stage}: RUN A + over-cap indented RUN B must keep both collision-retained markers intact"
            );
            let inner = turn.state.inner.lock().unwrap();
            let obs_a = &inner.test_run_observations[&exec_a];
            let obs_b = &inner.test_run_observations[&exec_b];
            assert_eq!(
                obs_a.summary.state,
                TestRunState::Unknown,
                "{stage}: exec_a must stay Unknown without credit"
            );
            assert_eq!(obs_a.summary.exit_code, None);
            assert_eq!(obs_a.summary.ended_at, ended_a_before);
            assert_eq!(
                obs_b.summary.state,
                TestRunState::Unknown,
                "{stage}: exec_b must stay Unknown without credit"
            );
            assert_eq!(obs_b.summary.exit_code, None);
            assert_eq!(obs_b.summary.ended_at, ended_b_before);
        };

        let overcap_run_b = format!(
            "{}RUN {}\n",
            " ".repeat(TEST_RUN_PATH_MAX_BYTES + 20),
            dir_b.display()
        );
        let run_a_then_overcap_b = format!("RUN {}\n{overcap_run_b}{PASSING}\n", dir_a.display());
        let overcap_b_then_run_a = format!("{overcap_run_b}RUN {}\n{PASSING}\n", dir_a.display());

        // Idle: RUN A + over-cap indented RUN B (in either order) must keep
        // both collision-retained markers intact with no credit.
        for (order, aggregate) in [
            ("idle-a-then-overcap-b", &run_a_then_overcap_b),
            ("idle-overcap-b-then-a", &overcap_b_then_run_a),
        ] {
            send_codex_msg(
                &turn,
                &runtime,
                &pending,
                &json!({
                    "method": "item/completed",
                    "params": {
                        "threadId": THREAD,
                        "item": {
                            "type": "commandExecution",
                            "id": ITEM,
                            "cwd": worktree_cwd,
                            "command": FOCUSED_CMD,
                            "status": "completed",
                            "exitCode": 0,
                            "aggregatedOutput": aggregate,
                        },
                    }
                }),
            );
            assert_both_markers_unknown_no_credit(order);
        }

        // Active: RUN A + over-cap indented RUN B (in either order) while a
        // successor turn is active must also keep both markers intact.
        dispatch_next_turn(&turn);
        let _gen_active = activate_codex_turn(&turn, &runtime, "turn-3-active-overcap");
        for (order, aggregate) in [
            ("active-a-then-overcap-b", &run_a_then_overcap_b),
            ("active-overcap-b-then-a", &overcap_b_then_run_a),
        ] {
            send_codex_msg(
                &turn,
                &runtime,
                &pending,
                &json!({
                    "method": "item/completed",
                    "params": {
                        "threadId": THREAD,
                        "turnId": "turn-3-active-overcap",
                        "item": {
                            "type": "commandExecution",
                            "id": ITEM,
                            "cwd": worktree_cwd,
                            "command": FOCUSED_CMD,
                            "status": "completed",
                            "exitCode": 0,
                            "aggregatedOutput": aggregate,
                        },
                    }
                }),
            );
            assert_both_markers_unknown_no_credit(order);
        }
        turn.finish();
        mark_codex_turn_idle(&turn, &runtime, "turn-3-active-overcap");

        // Compacted deferred replay (>64 KiB): RUN A + over-cap indented RUN B
        // arriving before `turn/start` confirmation must compact without
        // promoting A to valid proof and keep both markers intact on replay.
        dispatch_next_turn(&turn);
        let gen_deferred = turn.record(|record| record.active_turn_generation);
        {
            let mut sessions = runtime.sessions.lock().unwrap();
            let shared = sessions.get_mut(&turn.session_id).unwrap();
            shared.turn_id = None;
            shared.turn_started = true;
            shared.turn_started_before_response = true;
            shared.turn_id_provisional = false;
            shared.completed_turn_id = None;
            shared.pending_turn_start_request_id = Some("req-4-deferred-overcap".to_owned());
            shared.active_turn_generation = Some(gen_deferred);
            shared.launch_calls = Default::default();
            shared.recorder = Default::default();
        }
        let large_overcap_aggregate = format!(
            "RUN {}\n{overcap_run_b}{}\n{PASSING}\n",
            dir_a.display(),
            "p".repeat(CODEX_DEFERRED_TERMINAL_BYTES + 2048)
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-4-deferred-overcap",
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": FOCUSED_CMD,
                        "status": "completed",
                        "exitCode": 0,
                        "aggregatedOutput": large_overcap_aggregate,
                    },
                }
            }),
        );
        assert_both_markers_unknown_no_credit("deferred-queued");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "turn/started",
                "params": {
                    "threadId": THREAD,
                    "turn": { "id": "turn-4-deferred-overcap" },
                }
            }),
        );
        assert_both_markers_unknown_no_credit("deferred-replayed");
        turn.finish();
        mark_codex_turn_idle(&turn, &runtime, "turn-4-deferred-overcap");

        // Literal uncontradicted RUN A terminal clears ONLY exec_a without
        // changing Unknown or re-crediting.
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": FOCUSED_CMD,
                        "status": "completed",
                        "exitCode": 0,
                        "aggregatedOutput": format!("RUN {}\n{PASSING}\n", dir_a.display()),
                    },
                }
            }),
        );
        assert_eq!(running_exec_ids(&turn, ITEM), vec![Some(exec_b.clone())]);
        {
            let inner = turn.state.inner.lock().unwrap();
            let obs_a = &inner.test_run_observations[&exec_a];
            let obs_b = &inner.test_run_observations[&exec_b];
            assert_eq!(
                obs_a.summary.state,
                TestRunState::Unknown,
                "clean RUN A cleanup must preserve exec_a Unknown without re-crediting"
            );
            assert_eq!(obs_a.summary.exit_code, None);
            assert_eq!(obs_a.summary.ended_at, ended_a_before);
            assert_eq!(obs_b.summary.state, TestRunState::Unknown);
            assert_eq!(obs_b.summary.exit_code, None);
            assert_eq!(obs_b.summary.ended_at, ended_b_before);
        }
        turn.record(|record| {
            assert!(record.engram.active_turn_checks.is_empty());
            assert!(
                record
                    .engram
                    .carried_checks
                    .iter()
                    .all(|carried| carried.check.end.is_some()),
                "clean RUN A cleanup must leave no open carried checks"
            );
        });
    }

    // 4. Mixed selected-involvement preservation: two older open ordinary
    //    executions on ITEM + active Turn 3 selected launch on ITEM with a
    //    different command (`active_call_mismatch`). A late ordinary no-locator
    //    terminal must preserve base selected-key behavior (leave both older
    //    ordinary observations untouched rather than colliding them Unknown).
    {
        let (turn, worktree) = two_turns("ordinary-reuse-mixed-selected-preserved");
        let worktree_cwd = cwd(&worktree);
        let runtime = shared_runtime(&turn);
        let pending = Arc::new(Mutex::new(HashMap::new()));

        let gen1 = activate_codex_turn(&turn, &runtime, "turn-1-ord");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-1-ord",
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": SIZE_TEST },
                }
            }),
        );
        turn.wait_for_snapshots();
        let exec1 = find_obs_id_for_gen(&turn, ITEM, gen1);
        turn.finish();
        mark_codex_turn_idle(&turn, &runtime, "turn-1-ord");

        dispatch_next_turn(&turn);
        let gen2 = activate_codex_turn(&turn, &runtime, "turn-2-ord");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-2-ord",
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": SIZE_TEST },
                }
            }),
        );
        turn.wait_for_snapshots();
        let exec2 = find_obs_id_for_gen(&turn, ITEM, gen2);
        turn.finish();
        mark_codex_turn_idle(&turn, &runtime, "turn-2-ord");

        // Turn 3: active SELECTED launch reuses ITEM with a different command.
        dispatch_next_turn(&turn);
        let _gen3 = activate_codex_turn(&turn, &runtime, "turn-3-sel");
        let selected_cmd = "node scripts/test-launcher.mjs full --detach --input commit --request-message-id mailbox-message-11111111-2222-4333-8444-555555555555";
        assert!(is_selected_codex_launcher_command(selected_cmd));
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-3-sel",
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": selected_cmd },
                }
            }),
        );
        turn.wait_for_snapshots();

        // Late ordinary no-locator terminal hits active_call_mismatch while
        // Turn 3 is selected -> base selected behavior drops ambiguity without
        // colliding the two older ordinary observations into Unknown.
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": SIZE_TEST,
                        "status": "completed",
                        "exitCode": 0,
                        "aggregatedOutput": PASSING,
                    },
                }
            }),
        );
        {
            let inner = turn.state.inner.lock().unwrap();
            assert_eq!(
                inner.test_run_observations[&exec1].summary.state,
                TestRunState::Running
            );
            assert_eq!(
                inner.test_run_observations[&exec2].summary.state,
                TestRunState::Running
            );
        }
    }

    // 4b. Mixed selected-involvement with one cleanly settled earlier ordinary
    //     execution A, one open earlier ordinary execution B, and a different
    //     active selected command C on ITEM: an explicit turn-B no-RUN terminal
    //     must preserve base ByCommand routing and settle the sole open B.
    {
        let (turn, worktree) = two_turns("ordinary-reuse-mixed-selected-settles-sole-open-b");
        let worktree_cwd = cwd(&worktree);
        let runtime = shared_runtime(&turn);
        let pending = Arc::new(Mutex::new(HashMap::new()));

        // Turn 1 (A): ordinary command cleanly settled.
        let gen1 = activate_codex_turn(&turn, &runtime, "turn-1-a");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-1-a",
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": SIZE_TEST },
                }
            }),
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-1-a",
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": SIZE_TEST,
                        "status": "completed",
                        "exitCode": 0,
                        "aggregatedOutput": PASSING,
                    },
                }
            }),
        );
        turn.wait_for_snapshots();
        let exec1 = find_obs_id_for_gen(&turn, ITEM, gen1);
        turn.finish();
        mark_codex_turn_idle(&turn, &runtime, "turn-1-a");

        // Turn 2 (B): same ordinary command, still open (carried).
        dispatch_next_turn(&turn);
        let gen2 = activate_codex_turn(&turn, &runtime, "turn-2-b");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-2-b",
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": SIZE_TEST },
                }
            }),
        );
        turn.wait_for_snapshots();
        let exec2 = find_obs_id_for_gen(&turn, ITEM, gen2);
        turn.finish();
        mark_codex_turn_idle(&turn, &runtime, "turn-2-b");

        // Turn 3 (C): active SELECTED launch on ITEM with a different command.
        dispatch_next_turn(&turn);
        let _gen3 = activate_codex_turn(&turn, &runtime, "turn-3-sel");
        let selected_cmd = "node scripts/test-launcher.mjs full --detach --input commit --request-message-id mailbox-message-22222222-3333-4444-8555-666666666666";
        assert!(is_selected_codex_launcher_command(selected_cmd));
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-3-sel",
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": selected_cmd },
                }
            }),
        );
        turn.wait_for_snapshots();

        // Explicit turn-2-b no-RUN terminal arrives while selected C is active ->
        // preserves base ByCommand routing and settles open B Passed without
        // disturbing settled A or active C.
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-2-b",
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": SIZE_TEST,
                        "status": "completed",
                        "exitCode": 0,
                        "aggregatedOutput": PASSING,
                    },
                }
            }),
        );
        wait_for_carried_snapshots(&turn);
        {
            let inner = turn.state.inner.lock().unwrap();
            assert_eq!(
                inner.test_run_observations[&exec1].summary.state,
                TestRunState::Passed
            );
            assert_eq!(
                inner.test_run_observations[&exec2].summary.state,
                TestRunState::Passed,
                "sole open earlier ordinary B must settle via base ByCommand while selected C is active"
            );
        }
        assert!(
            !running_exec_ids(&turn, ITEM).contains(&Some(exec2)),
            "open B overlap marker must clear when B settles"
        );
    }
}

/// Covers turn-ID cache-miss fencing (keeping a tagged cache miss distinct
/// from a tagless terminal), guarded provider cwd filtering in artifact-settled
/// and active current-generation ordinary fallbacks, and settling an open
/// current ordinary launcher Unknown with an Error card when its terminal
/// carries contradictory launcher output.
#[test]
fn ordinary_reused_item_turn_cache_miss_cwd_fallback_and_contradictory_active() {
    const FOCUSED_CMD: &str = "node scripts/test-launcher.mjs focused -- cargo test --lib";

    // 1. Explicit earlier turn-ID cache miss (FIFO eviction) must stay distinct
    //    from a tagless terminal so an evicted A duplicate never settles open B.
    {
        let (turn, worktree) = two_turns("ordinary-reuse-turn-id-cache-miss");
        let worktree_cwd = cwd(&worktree);
        let runtime = shared_runtime(&turn);
        let pending = Arc::new(Mutex::new(HashMap::new()));
        let token = RuntimeToken::Codex(runtime.runtime_id.clone());

        let gen1 = activate_codex_turn(&turn, &runtime, "turn-1-a");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-1-a",
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": SIZE_TEST },
                }
            }),
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-1-a",
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": SIZE_TEST,
                        "status": "completed",
                        "exitCode": 0,
                        "aggregatedOutput": PASSING,
                    },
                }
            }),
        );
        turn.wait_for_snapshots();
        let exec1 = find_obs_id_for_gen(&turn, ITEM, gen1);
        turn.finish();
        mark_codex_turn_idle(&turn, &runtime, "turn-1-a");

        dispatch_next_turn(&turn);
        let gen2 = activate_codex_turn(&turn, &runtime, "turn-2-b");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-2-b",
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": SIZE_TEST },
                }
            }),
        );
        turn.wait_for_snapshots();
        let exec2 = find_obs_id_for_gen(&turn, ITEM, gen2);
        turn.finish();
        mark_codex_turn_idle(&turn, &runtime, "turn-2-b");

        // Evict "turn-1-a" from the bounded 256-entry turn-generation cache.
        for i in 0..300u64 {
            turn.state.note_codex_turn_and_command_cwd(
                &turn.session_id,
                &token,
                1000 + i,
                Some(&format!("turn-evict-{i}")),
                None,
                None,
            );
        }
        assert!(turn.record(|record| {
            record
                .engram
                .codex_turn_generation(&token, "turn-1-a")
                .is_none()
        }));

        // Idle duplicate explicitly tagged "turn-1-a" hits UnknownTagged ->
        // dropped as no-op without settling carried B.
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-1-a",
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": SIZE_TEST,
                        "status": "completed",
                        "exitCode": 0,
                        "aggregatedOutput": PASSING,
                    },
                }
            }),
        );
        {
            let inner = turn.state.inner.lock().unwrap();
            assert_eq!(
                inner.test_run_observations[&exec1].summary.state,
                TestRunState::Passed
            );
            assert_eq!(
                inner.test_run_observations[&exec2].summary.state,
                TestRunState::Running,
                "tagged cache-miss duplicate must NOT settle open B via weak matching"
            );
        }
    }

    // 2. Guarded provider cwd filtering in artifact-settled (pending_settled)
    //    and active current-generation ordinary fallbacks:
    //    - A settled in /a, B carried in /b with observation already settled by
    //      bound results.json (still needing provider terminal for carry/marker).
    //    - Idle AND active turnless no-RUN replays of A with cwd /a must NOT
    //      close B's carry or remove B's overlap marker.
    //    - Active Turn 2 open B in /b must NOT be settled by a turnless replay
    //      of settled A with cwd /a.
    {
        let (turn, worktree) = two_turns("ordinary-reuse-cwd-artifact-settled-fallback");
        let dir_a = worktree.join("sub-a");
        let dir_b = worktree.join("sub-b");
        fs::create_dir_all(&dir_a).unwrap();
        fs::create_dir_all(&dir_b).unwrap();
        let cwd_a = cwd(&dir_a);
        let cwd_b = cwd(&dir_b);
        let runtime = shared_runtime(&turn);
        let pending = Arc::new(Mutex::new(HashMap::new()));

        // Turn 1 (A): settled ordinary launcher in /a.
        let gen_a = activate_codex_turn(&turn, &runtime, "turn-1-a");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-1-a",
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": cwd_a, "command": FOCUSED_CMD },
                }
            }),
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-1-a",
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": cwd_a,
                        "command": FOCUSED_CMD,
                        "status": "completed",
                        "exitCode": 0,
                        "aggregatedOutput": PASSING,
                    },
                }
            }),
        );
        turn.wait_for_snapshots();
        let exec_a = find_obs_id_for_gen(&turn, ITEM, gen_a);
        turn.finish();
        mark_codex_turn_idle(&turn, &runtime, "turn-1-a");

        // Turn 2 (B): same ordinary launcher in /b.
        dispatch_next_turn(&turn);
        let gen_b = activate_codex_turn(&turn, &runtime, "turn-2-b");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-2-b",
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": cwd_b, "command": FOCUSED_CMD },
                }
            }),
        );
        turn.wait_for_snapshots();
        let exec_b = find_obs_id_for_gen(&turn, ITEM, gen_b);

        // Active Turn 2: turnless no-RUN replay of settled A with cwd /a must
        // NOT settle open current B in /b.
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": cwd_a,
                        "command": FOCUSED_CMD,
                        "status": "completed",
                        "exitCode": 0,
                        "aggregatedOutput": PASSING,
                    },
                }
            }),
        );
        {
            let inner = turn.state.inner.lock().unwrap();
            assert_eq!(
                inner.test_run_observations[&exec_a].summary.state,
                TestRunState::Passed
            );
            assert_eq!(
                inner.test_run_observations[&exec_b].summary.state,
                TestRunState::Running,
                "active B in /b must NOT be settled by a turnless replay of A in /a"
            );
        }

        // Carry B across Turn 2 close, then simulate bound results.json settling
        // B's observation before B's provider terminal arrives.
        turn.finish();
        mark_codex_turn_idle(&turn, &runtime, "turn-2-b");
        {
            let mut inner = turn.state.inner.lock().unwrap();
            inner.test_run_observations.update(&exec_b, |row| {
                row.summary.state = TestRunState::Passed;
                row.summary.exit_code = Some(0);
                row.summary.ended_at = Some(test_run_timestamp());
                row.clone()
            });
        }
        assert!(
            running_exec_ids(&turn, ITEM).contains(&Some(exec_b.clone())),
            "B still holds its running overlap marker before its provider terminal"
        );
        turn.record(|record| {
            assert_eq!(record.engram.carried_checks.len(), 1);
            assert!(record.engram.carried_checks[0].check.end.is_none());
        });

        // Idle turnless no-RUN replay of A with cwd /a must NOT close B's carry
        // or remove B's overlap marker via pending_settled_matching.
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": cwd_a,
                        "command": FOCUSED_CMD,
                        "status": "completed",
                        "exitCode": 0,
                        "aggregatedOutput": PASSING,
                    },
                }
            }),
        );
        assert!(
            running_exec_ids(&turn, ITEM).contains(&Some(exec_b.clone())),
            "idle replay of A in /a must NOT remove B's overlap marker"
        );
        turn.record(|record| {
            assert!(
                record.engram.carried_checks[0].check.end.is_none(),
                "idle replay of A in /a must NOT end B's carried check"
            );
        });

        // Active Turn 3 (no current command on ITEM): turnless no-RUN replay of
        // A with cwd /a must also NOT close B's carry or remove B's marker via
        // pending_settled_earlier.
        dispatch_next_turn(&turn);
        let _gen_c = activate_codex_turn(&turn, &runtime, "turn-3-c");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": cwd_a,
                        "command": FOCUSED_CMD,
                        "status": "completed",
                        "exitCode": 0,
                        "aggregatedOutput": PASSING,
                    },
                }
            }),
        );
        assert!(
            running_exec_ids(&turn, ITEM).contains(&Some(exec_b.clone())),
            "active-turn replay of A in /a must NOT remove B's overlap marker"
        );
        turn.record(|record| {
            assert!(
                record.engram.carried_checks[0].check.end.is_none(),
                "active-turn replay of A in /a must NOT end B's carried check"
            );
        });

        // Genuine turnless terminal of B with cwd /b DOES close B's carry and
        // clears B's overlap marker.
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": cwd_b,
                        "command": FOCUSED_CMD,
                        "status": "completed",
                        "exitCode": 0,
                        "aggregatedOutput": PASSING,
                    },
                }
            }),
        );
        wait_for_carried_snapshots(&turn);
        assert!(
            !running_exec_ids(&turn, ITEM).contains(&Some(exec_b)),
            "B's own terminal with cwd /b must clear B's overlap marker"
        );
        turn.record(|record| {
            assert!(
                record.engram.carried_checks[0].check.end.is_some(),
                "B's own terminal with cwd /b must close B's carried check"
            );
        });
    }

    // 2b. R11 M2 (POSIX): two real distinct subdirectories `sub\pkg` (literal
    //     backslash in filename) and `sub/pkg` MUST NOT alias at either
    //     provider cwd ownership check (`codex_guarded_provider_cwd_key` and
    //     `item_cwd_mismatches`). A turnless duplicate from settled A in
    //     `sub\pkg` must leave active B in `sub/pkg` Running, and B's own
    //     terminal in `sub/pkg` must then settle B Passed.
    #[cfg(not(windows))]
    {
        let (turn, worktree) = two_turns("ordinary-reuse-posix-backslash-cwd-distinct");
        let dir_backslash = worktree.join(r"sub\pkg");
        let dir_slash = worktree.join("sub").join("pkg");
        fs::create_dir_all(&dir_backslash).unwrap();
        fs::create_dir_all(&dir_slash).unwrap();
        let cwd_backslash = cwd(&dir_backslash);
        let cwd_slash = cwd(&dir_slash);
        assert_ne!(cwd_backslash, cwd_slash);
        let runtime = shared_runtime(&turn);
        let pending = Arc::new(Mutex::new(HashMap::new()));
        let rt_token = RuntimeToken::Codex(runtime.runtime_id.clone());

        // Turn 1 (A): settled ordinary command in `sub\pkg`.
        let gen_a = activate_codex_turn(&turn, &runtime, "turn-posix-cwd-a");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-posix-cwd-a",
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": cwd_backslash, "command": SIZE_TEST },
                }
            }),
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-posix-cwd-a",
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": cwd_backslash,
                        "command": SIZE_TEST,
                        "status": "completed",
                        "exitCode": 0,
                        "aggregatedOutput": PASSING,
                    },
                }
            }),
        );
        turn.wait_for_snapshots();
        let exec_a = find_obs_id_for_gen(&turn, ITEM, gen_a);
        turn.finish();
        mark_codex_turn_idle(&turn, &runtime, "turn-posix-cwd-a");

        // Turn 2 (B): active ordinary command in `sub/pkg` with same item ID.
        dispatch_next_turn(&turn);
        let gen_b = activate_codex_turn(&turn, &runtime, "turn-posix-cwd-b");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-posix-cwd-b",
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": cwd_slash, "command": SIZE_TEST },
                }
            }),
        );
        turn.wait_for_snapshots();
        let exec_b = find_obs_id_for_gen(&turn, ITEM, gen_b);

        // Turnless duplicate from settled A (`sub\pkg`) MUST NOT settle active B (`sub/pkg`).
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": cwd_backslash,
                        "command": SIZE_TEST,
                        "status": "completed",
                        "exitCode": 0,
                        "aggregatedOutput": PASSING,
                    },
                }
            }),
        );
        {
            let inner = turn.state.inner.lock().unwrap();
            assert_eq!(
                inner.test_run_observations[&exec_a].summary.state,
                TestRunState::Passed
            );
            assert_eq!(
                inner.test_run_observations[&exec_b].summary.state,
                TestRunState::Running,
                "POSIX literal-backslash cwd `sub\\pkg` must not alias `sub/pkg` and settle active B"
            );
            assert!(
                inner.test_run_observations[&exec_b]
                    .summary
                    .ended_at
                    .is_none()
            );
        }
        assert!(!turn.state.has_consumed_codex_terminal_for_turn(
            &turn.session_id,
            &rt_token,
            Some(gen_b),
            ITEM
        ));
        assert!(turn.record(|record| {
            record
                .engram
                .active_turn_checks
                .iter()
                .any(|check| check.key == ITEM && check.end.is_none())
        }));

        // B's own turnless terminal (`sub/pkg`) settles B Passed cleanly.
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": cwd_slash,
                        "command": SIZE_TEST,
                        "status": "completed",
                        "exitCode": 0,
                        "aggregatedOutput": PASSING,
                    },
                }
            }),
        );
        turn.wait_for_snapshots();
        {
            let inner = turn.state.inner.lock().unwrap();
            assert_eq!(
                inner.test_run_observations[&exec_b].summary.state,
                TestRunState::Passed
            );
            assert!(
                inner.test_run_observations[&exec_b]
                    .summary
                    .ended_at
                    .is_some()
            );
        }
        assert!(turn.state.has_consumed_codex_terminal_for_turn(
            &turn.session_id,
            &rt_token,
            Some(gen_b),
            ITEM
        ));
    }

    // 3. Active current ordinary launcher on a reused item.id with a
    //    contradictory aggregate (two distinct RUN directories) must settle
    //    Unknown and finish its visible command card as Error (not stay Running).
    {
        let (turn, worktree) = two_turns("ordinary-reuse-contradictory-active-current");
        let worktree_cwd = cwd(&worktree);
        let runtime = shared_runtime(&turn);
        let pending = Arc::new(Mutex::new(HashMap::new()));
        let dir_1 = write_ordinary_focused_run(
            &worktree,
            &turn.session_id,
            "test-71aa1111-2222-4333-8444-aaaaaaaaaaaa",
        );
        let dir_2 = write_ordinary_focused_run(
            &worktree,
            &turn.session_id,
            "test-71bb1111-2222-4333-8444-bbbbbbbbbbbb",
        );

        // Turn 1 (A): settled ordinary launcher on ITEM.
        let gen_a = activate_codex_turn(&turn, &runtime, "turn-1-a");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-1-a",
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": FOCUSED_CMD },
                }
            }),
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-1-a",
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": FOCUSED_CMD,
                        "status": "completed",
                        "exitCode": 0,
                        "aggregatedOutput": PASSING,
                    },
                }
            }),
        );
        turn.wait_for_snapshots();
        let exec_a = find_obs_id_for_gen(&turn, ITEM, gen_a);
        turn.finish();
        mark_codex_turn_idle(&turn, &runtime, "turn-1-a");

        // Turn 2 (B): active ordinary launcher reusing ITEM, finishing with
        // contradictory output carrying two distinct RUN directories.
        dispatch_next_turn(&turn);
        let gen_b = activate_codex_turn(&turn, &runtime, "turn-2-b");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-2-b",
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": FOCUSED_CMD },
                }
            }),
        );
        turn.wait_for_snapshots();
        let exec_b = find_obs_id_for_gen(&turn, ITEM, gen_b);

        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-2-b",
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": FOCUSED_CMD,
                        "status": "completed",
                        "exitCode": 0,
                        "aggregatedOutput": format!("RUN {}\nRUN {}\n{PASSING}\n", dir_1.display(), dir_2.display()),
                    },
                }
            }),
        );
        {
            let inner = turn.state.inner.lock().unwrap();
            assert_eq!(
                inner.test_run_observations[&exec_a].summary.state,
                TestRunState::Passed,
                "settled A must remain Passed"
            );
            assert_eq!(
                inner.test_run_observations[&exec_b].summary.state,
                TestRunState::Unknown,
                "contradictory active B must settle Unknown rather than staying Running"
            );
            assert_eq!(inner.test_run_observations[&exec_b].summary.exit_code, None);
        }
        // Active check for B ended Unknown and visible command card finished Error.
        turn.record(|record| {
            let active = record
                .engram
                .active_turn_checks
                .iter()
                .rev()
                .find(|check| check.key == ITEM)
                .expect("active check for B");
            assert_eq!(
                active.end.as_ref().expect("ended").exit,
                EngramCommandExit::Unknown
            );
            let last_command_status =
                record
                    .session
                    .messages
                    .iter()
                    .rev()
                    .find_map(|msg| match msg {
                        Message::Command { status, .. } => Some(*status),
                        _ => None,
                    });
            assert_eq!(
                last_command_status,
                Some(CommandStatus::Error),
                "visible command card for contradictory active B must finish Error"
            );
        });
        // Active call retired in launch_calls.
        {
            let sessions = runtime.sessions.lock().unwrap();
            let shared = sessions.get(&turn.session_id).unwrap();
            let (_, _, retired) = shared.launch_calls.current_call_state(ITEM, Some(gen_b));
            assert!(
                retired,
                "contradictory active B must retire its launch call"
            );
        }
        // Sole contradictory B already ended with no open/retained competitor:
        // it must NOT leave an orphaned collision-retained overlap marker
        // before runtime exit.
        assert!(
            !running_exec_ids(&turn, ITEM).contains(&Some(exec_b)),
            "sole contradictory active B must NOT retain an orphaned overlap marker before exit"
        );
    }

    // 4. Real collision with contradictory output (open carried A + open
    //    current B on the same command and cwd) MUST still retain collision
    //    markers for BOTH A and B; and a sole contradictory current execution
    //    must NOT disturb an unrelated collision-retained marker on the key.
    {
        let (turn, worktree) = two_turns("ordinary-reuse-contradictory-real-collision-retains");
        let worktree_cwd = cwd(&worktree);
        let runtime = shared_runtime(&turn);
        let pending = Arc::new(Mutex::new(HashMap::new()));
        let dir_1 = write_ordinary_focused_run(
            &worktree,
            &turn.session_id,
            "test-72aa1111-2222-4333-8444-aaaaaaaaaaaa",
        );
        let dir_2 = write_ordinary_focused_run(
            &worktree,
            &turn.session_id,
            "test-72bb1111-2222-4333-8444-bbbbbbbbbbbb",
        );

        let gen_a = activate_codex_turn(&turn, &runtime, "turn-1-a");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-1-a",
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": FOCUSED_CMD },
                }
            }),
        );
        turn.wait_for_snapshots();
        let exec_a = find_obs_id_for_gen(&turn, ITEM, gen_a);
        turn.finish();
        mark_codex_turn_idle(&turn, &runtime, "turn-1-a");

        dispatch_next_turn(&turn);
        let gen_b = activate_codex_turn(&turn, &runtime, "turn-2-b");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-2-b",
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": FOCUSED_CMD },
                }
            }),
        );
        turn.wait_for_snapshots();
        let exec_b = find_obs_id_for_gen(&turn, ITEM, gen_b);

        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-2-b",
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": FOCUSED_CMD,
                        "status": "completed",
                        "exitCode": 0,
                        "aggregatedOutput": format!("RUN {}\nRUN {}\n{PASSING}\n", dir_1.display(), dir_2.display()),
                    },
                }
            }),
        );
        {
            let inner = turn.state.inner.lock().unwrap();
            assert_eq!(
                inner.test_run_observations[&exec_a].summary.state,
                TestRunState::Unknown
            );
            assert_eq!(
                inner.test_run_observations[&exec_b].summary.state,
                TestRunState::Unknown
            );
        }
        let markers = running_exec_ids(&turn, ITEM);
        assert_eq!(
            markers.len(),
            2,
            "real collision with contradictory output must retain both markers: {markers:?}"
        );
        assert!(markers.contains(&Some(exec_a.clone())));
        assert!(markers.contains(&Some(exec_b.clone())));

        // Turn 3 (C): a DIFFERENT ordinary launcher command finishes
        // contradictory as the sole open execution for that command -> C ends
        // Unknown with no orphaned marker for C, while A and B's independent
        // collision-retained markers stay intact.
        turn.finish();
        mark_codex_turn_idle(&turn, &runtime, "turn-2-b");
        dispatch_next_turn(&turn);
        let gen_c = activate_codex_turn(&turn, &runtime, "turn-3-c");
        const OTHER_FOCUSED: &str = "node scripts/test-launcher.mjs focused -- cargo test --doc";
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-3-c",
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": OTHER_FOCUSED },
                }
            }),
        );
        turn.wait_for_snapshots();
        let exec_c = find_obs_id_for_gen(&turn, ITEM, gen_c);
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-3-c",
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": OTHER_FOCUSED,
                        "status": "completed",
                        "exitCode": 0,
                        "aggregatedOutput": format!("RUN {}\nRUN {}\n{PASSING}\n", dir_1.display(), dir_2.display()),
                    },
                }
            }),
        );
        let markers_after_c = running_exec_ids(&turn, ITEM);
        assert!(
            !markers_after_c.contains(&Some(exec_c)),
            "sole contradictory C must not leave its own marker"
        );
        assert!(
            markers_after_c.contains(&Some(exec_a)) && markers_after_c.contains(&Some(exec_b)),
            "sole contradictory C must not clear unrelated collision-retained markers: {markers_after_c:?}"
        );
    }
}

/// Covers successor-tagged earlier distinct-command completion on
/// `active_call_mismatch`, cached earlier-generation checks before provisional
/// turn adoption (with deferred unresolved explicit tags bound to
/// request/runtime/generation), and >256 KiB aggregate locator parsing across
/// UTF-8 and line boundaries.
#[test]
fn ordinary_reused_item_successor_mismatch_provisional_cache_and_large_aggregate() {
    const CHUNK_LIMIT: usize = 256 * 1024;

    // 1. Successor-tagged `active_call_mismatch`: carry `alpha` from A, start
    //    `beta` tagless on confirmed turn B; late `alpha` terminal tagged B
    //    must settle `alpha` cleanly without consuming B, and B's separate
    //    terminal must settle B cleanly.
    {
        let (turn, worktree) = two_turns("ordinary-reuse-successor-tagged-mismatch");
        let worktree_cwd = cwd(&worktree);
        let runtime = shared_runtime(&turn);
        let pending = Arc::new(Mutex::new(HashMap::new()));
        const ALPHA: &str = "cargo test --lib alpha";
        const BETA: &str = "cargo test --lib beta";

        let gen_a = activate_codex_turn(&turn, &runtime, "turn-1-a");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-1-a",
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": ALPHA },
                }
            }),
        );
        turn.wait_for_snapshots();
        let exec_a = find_obs_id_for_gen(&turn, ITEM, gen_a);
        turn.finish();
        mark_codex_turn_idle(&turn, &runtime, "turn-1-a");

        dispatch_next_turn(&turn);
        let gen_b = activate_codex_turn(&turn, &runtime, "turn-2-b");
        let token = RuntimeToken::Codex(runtime.runtime_id.clone());
        turn.state.note_codex_turn_and_command_cwd(
            &turn.session_id,
            &token,
            gen_b,
            Some("turn-2-b"),
            None,
            None,
        );
        // Tagless start of beta on confirmed turn B.
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": BETA },
                }
            }),
        );
        turn.wait_for_snapshots();
        let exec_b = find_obs_id_for_gen(&turn, ITEM, gen_b);

        // Late alpha terminal tagged with successor turn B and no RUN locator.
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-2-b",
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": ALPHA,
                        "status": "completed",
                        "exitCode": 0,
                        "aggregatedOutput": PASSING,
                    },
                }
            }),
        );
        wait_for_carried_snapshots(&turn);
        {
            let inner = turn.state.inner.lock().unwrap();
            assert_eq!(
                inner.test_run_observations[&exec_a].summary.state,
                TestRunState::Passed,
                "successor-tagged alpha terminal must settle unique earlier alpha carry"
            );
            assert_eq!(
                inner.test_run_observations[&exec_b].summary.state,
                TestRunState::Running,
                "alpha terminal must not consume active beta"
            );
        }
        assert!(
            !running_exec_ids(&turn, ITEM).contains(&Some(exec_a)),
            "settled alpha overlap marker must clear"
        );

        // Separate end of beta settles beta cleanly.
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-2-b",
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": BETA,
                        "status": "completed",
                        "exitCode": 0,
                        "aggregatedOutput": PASSING,
                    },
                }
            }),
        );
        {
            let inner = turn.state.inner.lock().unwrap();
            assert_eq!(
                inner.test_run_observations[&exec_b].summary.state,
                TestRunState::Passed,
                "separate beta terminal must settle beta Passed"
            );
        }
    }

    // 2a. Provisional turn adoption must check Engram's 256-entry
    //     `codex_turn_generations` cache even after A falls out of the 32-entry
    //     `retired_turn_ids` list.
    {
        let (turn, worktree) = two_turns("ordinary-reuse-provisional-cached-beyond-32");
        let worktree_cwd = cwd(&worktree);
        let runtime = shared_runtime(&turn);
        let pending = Arc::new(Mutex::new(HashMap::new()));
        let token = RuntimeToken::Codex(runtime.runtime_id.clone());

        let gen_a = activate_codex_turn(&turn, &runtime, "turn-1-a");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-1-a",
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": SIZE_TEST },
                }
            }),
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-1-a",
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": SIZE_TEST,
                        "status": "completed",
                        "exitCode": 0,
                        "aggregatedOutput": PASSING,
                    },
                }
            }),
        );
        turn.wait_for_snapshots();
        let exec_a = find_obs_id_for_gen(&turn, ITEM, gen_a);
        turn.finish();
        mark_codex_turn_idle(&turn, &runtime, "turn-1-a");

        // Push 40 unrelated retired turn IDs so "turn-1-a" is evicted from the
        // 32-entry retired_turn_ids list while remaining in the 256-entry
        // codex_turn_generations cache.
        dispatch_next_turn(&turn);
        let gen_b = turn.record(|record| record.active_turn_generation);
        {
            let mut sessions = runtime.sessions.lock().unwrap();
            let shared = sessions.get_mut(&turn.session_id).unwrap();
            shared.retired_turn_ids.clear();
            for i in 0..40 {
                shared
                    .retired_turn_ids
                    .push_back((THREAD.to_owned(), format!("turn-retired-{i}")));
            }
            shared.turn_id = None;
            shared.turn_started = true;
            shared.turn_started_before_response = true;
            shared.turn_id_provisional = false;
            shared.completed_turn_id = None;
            shared.pending_turn_start_request_id = Some("req-b-provisional".to_owned());
            shared.active_turn_generation = Some(gen_b);
            shared.launch_calls = Default::default();
            shared.recorder = Default::default();
        }
        assert_eq!(
            turn.record(|r| r.engram.codex_turn_generation(&token, "turn-1-a")),
            Some(gen_a)
        );

        // Start ID-less B on the same item/command before turn/start reply.
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": SIZE_TEST },
                }
            }),
        );
        turn.wait_for_snapshots();
        let exec_b = find_obs_id_for_gen(&turn, ITEM, gen_b);

        // Late A-tagged no-locator terminal arrives before B's turn/start reply.
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-1-a",
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": SIZE_TEST,
                        "status": "failed",
                        "exitCode": 1,
                        "aggregatedOutput": "FAILED",
                    },
                }
            }),
        );
        {
            let sessions = runtime.sessions.lock().unwrap();
            let shared = sessions.get(&turn.session_id).unwrap();
            assert_eq!(
                shared.turn_id, None,
                "cached earlier turn A must NOT be provisionally adopted as B's turn_id"
            );
        }
        {
            let inner = turn.state.inner.lock().unwrap();
            assert_eq!(
                inner.test_run_observations[&exec_a].summary.state,
                TestRunState::Passed
            );
            assert_eq!(
                inner.test_run_observations[&exec_b].summary.state,
                TestRunState::Running,
                "late A-tagged terminal outside 32 but in 256 cache must NOT settle B"
            );
        }
    }

    // 2b. Unresolved explicit tag (evicted from both 32 and 256 caches) on a
    //     reused key during provisional ID-less start is deferred in the
    //     existing bounded queue bound to (request, runtime, generation):
    //     - discarded on turn/start refusal without attributing A to B;
    //     - on authoritative start with B's ID, an A-tagged frame does NOT
    //       settle B, while a B-tagged frame settles B once.
    {
        let (turn, worktree) = two_turns("ordinary-reuse-provisional-deferred-unresolved");
        let worktree_cwd = cwd(&worktree);
        let runtime = shared_runtime(&turn);
        let pending = Arc::new(Mutex::new(HashMap::new()));
        let token = RuntimeToken::Codex(runtime.runtime_id.clone());

        let gen_a = activate_codex_turn(&turn, &runtime, "turn-1-a");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-1-a",
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": SIZE_TEST },
                }
            }),
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-1-a",
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": SIZE_TEST,
                        "status": "completed",
                        "exitCode": 0,
                        "aggregatedOutput": PASSING,
                    },
                }
            }),
        );
        turn.wait_for_snapshots();
        let _exec_a = find_obs_id_for_gen(&turn, ITEM, gen_a);
        turn.finish();
        mark_codex_turn_idle(&turn, &runtime, "turn-1-a");

        // Evict "turn-1-a" from the 256-entry cache as well as retired_turn_ids.
        for i in 0..300u64 {
            turn.state.note_codex_turn_and_command_cwd(
                &turn.session_id,
                &token,
                2000 + i,
                Some(&format!("turn-evict-2b-{i}")),
                None,
                None,
            );
        }
        dispatch_next_turn(&turn);
        let gen_b = turn.record(|record| record.active_turn_generation);
        {
            let mut sessions = runtime.sessions.lock().unwrap();
            let shared = sessions.get_mut(&turn.session_id).unwrap();
            shared.retired_turn_ids.clear();
            shared.turn_id = None;
            shared.turn_started = true;
            shared.turn_started_before_response = true;
            shared.turn_id_provisional = false;
            shared.pending_turn_start_request_id = Some("req-b-unresolved".to_owned());
            shared.active_turn_generation = Some(gen_b);
            shared.launch_calls = Default::default();
            shared.recorder = Default::default();
        }
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": SIZE_TEST },
                }
            }),
        );
        turn.wait_for_snapshots();
        let exec_b = find_obs_id_for_gen(&turn, ITEM, gen_b);
        let orig_card_id = turn.record(|record| {
            record
                .session
                .messages
                .iter()
                .rev()
                .find_map(|msg| match msg {
                    Message::Command {
                        id,
                        status: CommandStatus::Running,
                        ..
                    } => Some(id.clone()),
                    _ => None,
                })
                .expect("B must have an active Running command card before confirmation")
        });
        let card_count_before_confirm = turn.record(|record| {
            record
                .session
                .messages
                .iter()
                .filter(|msg| matches!(msg, Message::Command { .. }))
                .count()
        });

        // Unresolved A-tagged terminal arrives before handshake -> deferred!
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-1-a",
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": SIZE_TEST,
                        "status": "failed",
                        "exitCode": 1,
                        "aggregatedOutput": "FAILED",
                    },
                }
            }),
        );
        // Unresolved B-tagged terminal also arrives before handshake -> deferred!
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-2-b",
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": SIZE_TEST,
                        "status": "completed",
                        "exitCode": 0,
                        "aggregatedOutput": PASSING,
                    },
                }
            }),
        );
        // Before handshake confirms, B is still Running and turn_id is still None.
        {
            let sessions = runtime.sessions.lock().unwrap();
            assert_eq!(sessions.get(&turn.session_id).unwrap().turn_id, None);
            let inner = turn.state.inner.lock().unwrap();
            assert_eq!(
                inner.test_run_observations[&exec_b].summary.state,
                TestRunState::Running
            );
        }

        // Authoritative `turn/started` with "turn-2-b" confirms the turn and
        // replays the deferred queue ONCE: A-tagged frame does NOT fail B,
        // while B-tagged frame settles B Passed.
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "turn/started",
                "params": {
                    "threadId": THREAD,
                    "turn": { "id": "turn-2-b" },
                }
            }),
        );
        {
            let inner = turn.state.inner.lock().unwrap();
            assert_eq!(
                inner.test_run_observations[&exec_b].summary.state,
                TestRunState::Passed,
                "confirmed B-tagged deferred terminal must settle B Passed while A-tagged does not"
            );
        }
        // Confirming the same armed provisional generation must keep the
        // original command card association and transition `orig_card_id`
        // itself to Success without allocating a duplicate command card.
        turn.record(|record| {
            let card_count_after = record
                .session
                .messages
                .iter()
                .filter(|msg| matches!(msg, Message::Command { .. }))
                .count();
            assert_eq!(
                card_count_after, card_count_before_confirm,
                "confirming the same provisional generation must not allocate a duplicate command card"
            );
            let orig_status = record.session.messages.iter().find_map(|msg| match msg {
                Message::Command { id, status, .. } if id == &orig_card_id => Some(*status),
                _ => None,
            });
            assert_eq!(
                orig_status,
                Some(CommandStatus::Success),
                "original command card {orig_card_id} must become terminal Success"
            );
        });
    }

    // 3. Oversized (>256 KiB) aggregate on a reused ordinary launcher with a
    //    multi-byte UTF-8 character straddling the 256 KiB chunk boundary must
    //    settle B Passed (NOT Contradictory/Error) with no retained marker,
    //    while a contradictory tail past 256 KiB still settles Unknown + Error.
    {
        let (turn, worktree) = two_turns("ordinary-reuse-large-aggregate-utf8-split");
        let worktree_cwd = cwd(&worktree);
        let runtime = shared_runtime(&turn);
        let pending = Arc::new(Mutex::new(HashMap::new()));
        const FOCUSED_CMD: &str = "node scripts/test-launcher.mjs focused -- cargo test --lib";
        let dir_1 = write_ordinary_focused_run(
            &worktree,
            &turn.session_id,
            "test-81aa1111-2222-4333-8444-aaaaaaaaaaaa",
        );
        let dir_2 = write_ordinary_focused_run(
            &worktree,
            &turn.session_id,
            "test-81bb1111-2222-4333-8444-bbbbbbbbbbbb",
        );

        let mut no_loc_large = "x".repeat(CHUNK_LIMIT - 1);
        no_loc_large.push('€');
        no_loc_large.push('\n');
        no_loc_large.push_str(PASSING);
        assert!(no_loc_large.len() > CHUNK_LIMIT);

        let mut contradictory_tail = format!("RUN {}\n", dir_1.display());
        contradictory_tail.push_str(&"z".repeat(CHUNK_LIMIT + 32));
        contradictory_tail.push('\n');
        contradictory_tail.push_str(&format!("RUN {}\n", dir_2.display()));

        // End-to-end: settled A + open current ordinary launcher B reusing
        // ITEM with >256 KiB no-locator aggregate settles B Passed (not Error)
        // with no retained marker.
        let gen_a = activate_codex_turn(&turn, &runtime, "turn-1-a");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-1-a",
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": FOCUSED_CMD },
                }
            }),
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-1-a",
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": FOCUSED_CMD,
                        "status": "completed",
                        "exitCode": 0,
                        "aggregatedOutput": PASSING,
                    },
                }
            }),
        );
        turn.wait_for_snapshots();
        let _exec_a = find_obs_id_for_gen(&turn, ITEM, gen_a);
        turn.finish();
        mark_codex_turn_idle(&turn, &runtime, "turn-1-a");

        dispatch_next_turn(&turn);
        let gen_b = activate_codex_turn(&turn, &runtime, "turn-2-b");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-2-b",
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": FOCUSED_CMD },
                }
            }),
        );
        turn.wait_for_snapshots();
        let exec_b = find_obs_id_for_gen(&turn, ITEM, gen_b);
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-2-b",
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": FOCUSED_CMD,
                        "status": "completed",
                        "exitCode": 0,
                        "aggregatedOutput": no_loc_large,
                    },
                }
            }),
        );
        {
            let inner = turn.state.inner.lock().unwrap();
            assert_eq!(
                inner.test_run_observations[&exec_b].summary.state,
                TestRunState::Passed,
                "valid >256 KiB no-locator aggregate must settle B Passed, not Contradictory"
            );
        }
        assert!(
            running_exec_ids(&turn, ITEM).is_empty(),
            "settled B must leave no retained overlap marker"
        );

        // Turn 3 (C): contradictory tail past 256 KiB still detects the
        // contradiction and settles sole C Unknown without retaining a marker.
        turn.finish();
        mark_codex_turn_idle(&turn, &runtime, "turn-2-b");
        dispatch_next_turn(&turn);
        let gen_c = activate_codex_turn(&turn, &runtime, "turn-3-c");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-3-c",
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": FOCUSED_CMD },
                }
            }),
        );
        turn.wait_for_snapshots();
        let exec_c = find_obs_id_for_gen(&turn, ITEM, gen_c);
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-3-c",
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": FOCUSED_CMD,
                        "status": "completed",
                        "exitCode": 0,
                        "aggregatedOutput": contradictory_tail,
                    },
                }
            }),
        );
        {
            let inner = turn.state.inner.lock().unwrap();
            assert_eq!(
                inner.test_run_observations[&exec_c].summary.state,
                TestRunState::Unknown,
                "contradictory tail past 256 KiB must still settle Unknown"
            );
        }
        assert!(
            running_exec_ids(&turn, ITEM).is_empty(),
            "sole contradictory C must not leave an orphaned overlap marker"
        );

        // Turn 4 (D): identical oversized (>256 KiB) contradictory aggregate
        // arriving BEFORE start confirmation (deferred & compacted to
        // placeholder) must preserve bounded locator-validation evidence and
        // produce the exact same disposition (Unknown + Error card + no
        // orphaned overlap marker) once confirmed.
        turn.finish();
        mark_codex_turn_idle(&turn, &runtime, "turn-3-c");
        dispatch_next_turn(&turn);
        let gen_d = turn.record(|record| record.active_turn_generation);
        {
            let mut sessions = runtime.sessions.lock().unwrap();
            let shared = sessions.get_mut(&turn.session_id).unwrap();
            shared.turn_id = None;
            shared.turn_started = true;
            shared.turn_started_before_response = true;
            shared.turn_id_provisional = false;
            shared.completed_turn_id = None;
            shared.pending_turn_start_request_id = Some("req-d-oversized".to_owned());
            shared.active_turn_generation = Some(gen_d);
            shared.launch_calls = Default::default();
            shared.recorder = Default::default();
        }
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": FOCUSED_CMD },
                }
            }),
        );
        turn.wait_for_snapshots();
        let exec_d = find_obs_id_for_gen(&turn, ITEM, gen_d);
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-4-d",
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": FOCUSED_CMD,
                        "status": "completed",
                        "exitCode": 0,
                        "aggregatedOutput": contradictory_tail,
                    },
                }
            }),
        );
        // Still deferred before confirmation.
        {
            let inner = turn.state.inner.lock().unwrap();
            assert_eq!(
                inner.test_run_observations[&exec_d].summary.state,
                TestRunState::Running
            );
        }
        // Confirm Turn 4 -> replayed compacted frame still preserves
        // Contradictory evidence and settles D Unknown + Error card.
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "turn/started",
                "params": {
                    "threadId": THREAD,
                    "turn": { "id": "turn-4-d" },
                }
            }),
        );
        {
            let inner = turn.state.inner.lock().unwrap();
            assert_eq!(
                inner.test_run_observations[&exec_d].summary.state,
                TestRunState::Unknown,
                "deferred >256 KiB contradictory output must settle Unknown on replay, not Passed"
            );
            assert_eq!(inner.test_run_observations[&exec_d].summary.exit_code, None);
        }
        turn.record(|record| {
            let last_status = record
                .session
                .messages
                .iter()
                .rev()
                .find_map(|msg| match msg {
                    Message::Command { status, .. } => Some(*status),
                    _ => None,
                });
            assert_eq!(
                last_status,
                Some(CommandStatus::Error),
                "deferred >256 KiB contradictory output must finish card Error"
            );
        });
        assert!(
            running_exec_ids(&turn, ITEM).is_empty(),
            "sole contradictory D must not leave an orphaned overlap marker"
        );

        // Turn 5 (E, direct post-confirmation) vs Turn 6 (F, deferred
        // pre-confirmation replay): valid >256 KiB foreground focused Node
        // check with matching launcher records must produce the exact same
        // Engram check Passed outcome on replay as on direct delivery.
        const FOCUSED_NODE_CMD: &str =
            "node scripts/test-launcher.mjs focused -- node --test scripts/sample.test.mjs";
        let run_direct = "test-81ee1111-2222-4333-8444-eeeeeeeeeeee";
        let run_deferred = "test-81ff1111-2222-4333-8444-ffffffffffff";

        turn.finish();
        mark_codex_turn_idle(&turn, &runtime, "turn-4-d");
        dispatch_next_turn(&turn);
        let gen_e = activate_codex_turn(&turn, &runtime, "turn-5-e");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-5-e",
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": FOCUSED_NODE_CMD },
                }
            }),
        );
        turn.wait_for_snapshots();
        let exec_e = find_obs_id_for_gen(&turn, ITEM, gen_e);
        let dir_direct = write_passed_ordinary_focused_run(
            &worktree,
            &turn.session_id,
            run_direct,
            "node",
            &["--test", "scripts/sample.test.mjs"],
            "node-test",
        );
        let valid_large_direct = format!(
            "RUN {}\n{}\nPASS {run_direct} exit=0\nresults: {}\nfocused: passed exit=0 log={}\n",
            dir_direct.display(),
            "p".repeat(CHUNK_LIMIT + 64),
            dir_direct.join("results.json").display(),
            dir_direct.join("focused.log").display()
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-5-e",
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": FOCUSED_NODE_CMD,
                        "status": "completed",
                        "exitCode": 0,
                        "aggregatedOutput": valid_large_direct,
                    },
                }
            }),
        );
        let direct_check = turn.record(|record| {
            let end = record
                .engram
                .active_turn_checks
                .iter()
                .rev()
                .find(|c| c.key == ITEM)
                .and_then(|c| c.end.as_ref())
                .expect("direct >256 KiB focused Node check end");
            (end.exit, end.showed_passing_tests)
        });
        assert_eq!(
            direct_check,
            (EngramCommandExit::Code(0), true),
            "direct >256 KiB focused Node check must record Passed"
        );
        assert_eq!(
            turn.state.inner.lock().unwrap().test_run_observations[&exec_e]
                .summary
                .state,
            TestRunState::Passed
        );

        // Turn 6 (F): same valid >256 KiB focused Node output deferred before
        // start confirmation and compacted -> replayed on confirmation must
        // match direct Passed check outcome.
        turn.finish();
        mark_codex_turn_idle(&turn, &runtime, "turn-5-e");
        dispatch_next_turn(&turn);
        let gen_f = turn.record(|record| record.active_turn_generation);
        {
            let mut sessions = runtime.sessions.lock().unwrap();
            let shared = sessions.get_mut(&turn.session_id).unwrap();
            shared.turn_id = None;
            shared.turn_started = true;
            shared.turn_started_before_response = true;
            shared.turn_id_provisional = false;
            shared.completed_turn_id = None;
            shared.pending_turn_start_request_id = Some("req-f-valid-oversized".to_owned());
            shared.active_turn_generation = Some(gen_f);
            shared.launch_calls = Default::default();
            shared.recorder = Default::default();
        }
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": FOCUSED_NODE_CMD },
                }
            }),
        );
        turn.wait_for_snapshots();
        let exec_f = find_obs_id_for_gen(&turn, ITEM, gen_f);
        let dir_deferred = write_passed_ordinary_focused_run(
            &worktree,
            &turn.session_id,
            run_deferred,
            "node",
            &["--test", "scripts/sample.test.mjs"],
            "node-test",
        );
        let valid_large_deferred = format!(
            "RUN {}\n{}\nPASS {run_deferred} exit=0\nresults: {}\nfocused: passed exit=0 log={}\n",
            dir_deferred.display(),
            "q".repeat(CHUNK_LIMIT + 64),
            dir_deferred.join("results.json").display(),
            dir_deferred.join("focused.log").display()
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-6-f",
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": FOCUSED_NODE_CMD,
                        "status": "completed",
                        "exitCode": 0,
                        "aggregatedOutput": valid_large_deferred,
                    },
                }
            }),
        );
        assert_eq!(
            turn.state.inner.lock().unwrap().test_run_observations[&exec_f]
                .summary
                .state,
            TestRunState::Running
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "turn/started",
                "params": {
                    "threadId": THREAD,
                    "turn": { "id": "turn-6-f" },
                }
            }),
        );
        let replayed_check = turn.record(|record| {
            let end = record
                .engram
                .active_turn_checks
                .iter()
                .rev()
                .find(|c| c.key == ITEM)
                .and_then(|c| c.end.as_ref())
                .expect("replayed >256 KiB focused Node check end");
            (end.exit, end.showed_passing_tests)
        });
        assert_eq!(
            replayed_check, direct_check,
            "deferred & compacted >256 KiB focused Node check must match direct Passed outcome on replay"
        );
        assert_eq!(
            turn.state.inner.lock().unwrap().test_run_observations[&exec_f]
                .summary
                .state,
            TestRunState::Passed
        );
        assert!(
            running_exec_ids(&turn, ITEM).is_empty(),
            "settled F must leave no orphaned overlap marker"
        );

        // Turn 7 (G): earlier `FAIL <run> exit=1` followed by >256 KiB noise
        // and a later `PASS <run> exit=0` + `focused: passed` + valid `results:`
        // must NOT turn into Passed on deferred compaction replay.
        let run_fail_first = "test-81001111-2222-4333-8444-111111111111";
        let dir_fail_first = write_passed_ordinary_focused_run(
            &worktree,
            &turn.session_id,
            run_fail_first,
            "cargo",
            &["test", "--lib"],
            "cargo-libtest",
        );
        let fail_then_pass_large = format!(
            "FAIL {run_fail_first} exit=1\n{}\nPASS {run_fail_first} exit=0\nresults: {}\nfocused: passed exit=0 log={}\n",
            "r".repeat(CHUNK_LIMIT + 64),
            dir_fail_first.join("results.json").display(),
            dir_fail_first.join("focused.log").display()
        );
        turn.finish();
        mark_codex_turn_idle(&turn, &runtime, "turn-6-f");
        dispatch_next_turn(&turn);
        let gen_g = turn.record(|record| record.active_turn_generation);
        {
            let mut sessions = runtime.sessions.lock().unwrap();
            let shared = sessions.get_mut(&turn.session_id).unwrap();
            shared.turn_id = None;
            shared.turn_started = true;
            shared.turn_started_before_response = true;
            shared.turn_id_provisional = false;
            shared.completed_turn_id = None;
            shared.pending_turn_start_request_id = Some("req-g-fail-first".to_owned());
            shared.active_turn_generation = Some(gen_g);
            shared.launch_calls = Default::default();
            shared.recorder = Default::default();
        }
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": FOCUSED_CMD },
                }
            }),
        );
        turn.wait_for_snapshots();
        let _exec_g = find_obs_id_for_gen(&turn, ITEM, gen_g);
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-7-g",
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": FOCUSED_CMD,
                        "status": "completed",
                        "exitCode": 0,
                        "aggregatedOutput": fail_then_pass_large,
                    },
                }
            }),
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "turn/started",
                "params": {
                    "threadId": THREAD,
                    "turn": { "id": "turn-7-g" },
                }
            }),
        );
        turn.record(|record| {
            let end = record
                .engram
                .active_turn_checks
                .iter()
                .rev()
                .find(|c| c.key == ITEM)
                .and_then(|c| c.end.as_ref())
                .expect("replayed fail-first focused check end");
            assert!(
                !end.showed_passing_tests,
                "earlier FAIL verdict before >256 KiB noise must never turn into Passed on replay"
            );
        });
    }
}

/// Covers real `handle_shared_codex_start_turn` response ordering for ordinary
/// reused items:
/// 1. ID-less `turn/started` -> tagless `item/started` -> tagged `item/completed`
///    -> ID-less `turn/completed` (early close carrying B) -> `turn/start` RPC
///    reply supplies B's native ID: closed-turn replay settles B's carried check,
///    observation, and overlap marker cleanly.
/// 2. Real `turn/start` JSON-RPC refusal discards deferred unresolved frames
///    from the launch queue without attributing them to the refused turn.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ordinary_reused_item_closed_early_replays_on_start_reply_and_discards_on_refusal() {
    let (turn, worktree) = two_turns("ordinary-reuse-closed-early-replay-and-refusal");
    let worktree_cwd = cwd(&worktree);
    let runtime = shared_runtime(&turn);
    let pending: CodexPendingRequestMap = Arc::new(Mutex::new(HashMap::new()));

    // Turn 1 (A): cleanly settled ordinary cargo test on ITEM.
    let gen_a = activate_codex_turn(&turn, &runtime, "turn-1-a");
    send_codex_msg(
        &turn,
        &runtime,
        &pending,
        &json!({
            "method": "item/started",
            "params": {
                "threadId": THREAD,
                "turnId": "turn-1-a",
                "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": SIZE_TEST },
            }
        }),
    );
    send_codex_msg(
        &turn,
        &runtime,
        &pending,
        &json!({
            "method": "item/completed",
            "params": {
                "threadId": THREAD,
                "turnId": "turn-1-a",
                "item": {
                    "type": "commandExecution",
                    "id": ITEM,
                    "cwd": worktree_cwd,
                    "command": SIZE_TEST,
                    "status": "completed",
                    "exitCode": 0,
                    "aggregatedOutput": PASSING,
                },
            }
        }),
    );
    turn.wait_for_snapshots();
    let _exec_a = find_obs_id_for_gen(&turn, ITEM, gen_a);
    turn.finish();
    mark_codex_turn_idle(&turn, &runtime, "turn-1-a");

    // Turn 2 (B): start via real `handle_shared_codex_start_turn` so the
    // response waiter thread owns the handshake.
    dispatch_next_turn(&turn);
    let gen_b = turn.record(|record| record.active_turn_generation);
    let mut writer = Vec::new();
    handle_shared_codex_start_turn(
        &mut writer,
        &pending,
        &turn.state,
        &runtime.runtime_id,
        &runtime.sessions,
        &runtime.thread_sessions,
        None,
        &turn.session_id,
        THREAD,
        None,
        CodexPromptCommand {
            active_turn_generation: gen_b,
            approval_policy: CodexApprovalPolicy::Never,
            attachments: Vec::new(),
            cwd: worktree_cwd.clone(),
            model: "gpt-5.4".to_owned(),
            prompt: "Run ordinary test B".to_owned(),
            reasoning_effort: CodexReasoningEffort::Medium,
            service_tier: None,
            resume_thread_id: None,
            sandbox_mode: CodexSandboxMode::WorkspaceWrite,
            delivery_receipt: None,
        },
    )
    .expect("start_turn should arm pending request");
    let (req_b, resp_b_tx) = take_pending_codex_request(&pending);
    let waiter_b_done = register_codex_reply_waiter_done(&req_b);
    assert!(!req_b.is_empty());

    // ID-less `turn/started` arrives before `turn/start` response.
    send_codex_msg(
        &turn,
        &runtime,
        &pending,
        &json!({
            "method": "turn/started",
            "params": { "threadId": THREAD, "turn": {} }
        }),
    );
    // Tagless `item/started` for ordinary cargo test reusing ITEM.
    send_codex_msg(
        &turn,
        &runtime,
        &pending,
        &json!({
            "method": "item/started",
            "params": {
                "threadId": THREAD,
                "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": SIZE_TEST },
            }
        }),
    );
    turn.wait_for_snapshots();
    let exec_b = find_obs_id_for_gen(&turn, ITEM, gen_b);

    // Tagged `item/completed` for B arrives BEFORE `turn/start` response ->
    // deferred in launch_calls.pending.
    send_codex_msg(
        &turn,
        &runtime,
        &pending,
        &json!({
            "method": "item/completed",
            "params": {
                "threadId": THREAD,
                "turnId": "turn-2-b-early-close",
                "item": {
                    "type": "commandExecution",
                    "id": ITEM,
                    "cwd": worktree_cwd,
                    "command": SIZE_TEST,
                    "status": "completed",
                    "exitCode": 0,
                    "aggregatedOutput": PASSING,
                },
            }
        }),
    );
    // ID-less `turn/completed` closes Turn B BEFORE `turn/start` response ->
    // B's check is carried and observation is still Running.
    send_codex_msg(
        &turn,
        &runtime,
        &pending,
        &json!({
            "method": "turn/completed",
            "params": {
                "threadId": THREAD,
                "turn": { "status": "completed" }
            }
        }),
    );
    {
        let inner = turn.state.inner.lock().unwrap();
        assert_eq!(
            inner.test_run_observations[&exec_b].summary.state,
            TestRunState::Running
        );
    }
    assert!(
        running_exec_ids(&turn, ITEM).contains(&Some(exec_b.clone())),
        "early-closed B should still carry its overlap marker before start reply"
    );

    // `turn/start` response now supplies B's native turn ID -> closed-turn
    // replay settles B's carried check, observation, and overlap marker.
    resp_b_tx
        .send(Ok(json!({ "turn": { "id": "turn-2-b-early-close" } })))
        .expect("send start_turn response");
    recv_within_guard(&waiter_b_done, "closed-turn response waiter completion")
        .expect("closed-turn response waiter should complete");
    wait_for_carried_snapshots(&turn);
    {
        let inner = turn.state.inner.lock().unwrap();
        assert_eq!(
            inner.test_run_observations[&exec_b].summary.state,
            TestRunState::Passed,
            "closed-turn replay must settle B Passed"
        );
    }
    assert!(
        !running_exec_ids(&turn, ITEM).contains(&Some(exec_b)),
        "closed-turn replay must clear B's overlap marker"
    );
    turn.record(|record| {
        let carried = record
            .engram
            .carried_checks
            .iter()
            .find(|c| c.check.key == ITEM)
            .expect("carried check for B");
        assert_eq!(
            carried.check.end.as_ref().expect("ended").exit,
            EngramCommandExit::Code(0)
        );
    });

    // Turn 2b (B2): ID-less `turn/completed` closes Turn B2 BEFORE B2's tagged
    // `item/completed` arrives, and BEFORE `turn/start` reply. The terminal
    // arriving in the post-close/pre-reply gap must still be deferred for
    // (req_b2, runtime, gen_b2), settled once on matching reply without
    // reopening the turn, and cleared cleanly.
    dispatch_next_turn(&turn);
    let gen_b2 = turn.record(|record| record.active_turn_generation);
    let mut writer_b2 = Vec::new();
    handle_shared_codex_start_turn(
        &mut writer_b2,
        &pending,
        &turn.state,
        &runtime.runtime_id,
        &runtime.sessions,
        &runtime.thread_sessions,
        None,
        &turn.session_id,
        THREAD,
        None,
        CodexPromptCommand {
            active_turn_generation: gen_b2,
            approval_policy: CodexApprovalPolicy::Never,
            attachments: Vec::new(),
            cwd: worktree_cwd.clone(),
            model: "gpt-5.4".to_owned(),
            prompt: "Run ordinary test B2".to_owned(),
            reasoning_effort: CodexReasoningEffort::Medium,
            service_tier: None,
            resume_thread_id: None,
            sandbox_mode: CodexSandboxMode::WorkspaceWrite,
            delivery_receipt: None,
        },
    )
    .expect("start_turn B2 should arm pending request");
    let (req_b2, resp_b2_tx) = take_pending_codex_request(&pending);
    let waiter_b2_done = register_codex_reply_waiter_done(&req_b2);
    send_codex_msg(
        &turn,
        &runtime,
        &pending,
        &json!({
            "method": "turn/started",
            "params": { "threadId": THREAD, "turn": {} }
        }),
    );
    send_codex_msg(
        &turn,
        &runtime,
        &pending,
        &json!({
            "method": "item/started",
            "params": {
                "threadId": THREAD,
                "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": SIZE_TEST },
            }
        }),
    );
    turn.wait_for_snapshots();
    let exec_b2 = find_obs_id_for_gen(&turn, ITEM, gen_b2);
    // Close Turn B2 via ID-less `turn/completed` BEFORE B2's `item/completed` arrives.
    send_codex_msg(
        &turn,
        &runtime,
        &pending,
        &json!({
            "method": "turn/completed",
            "params": {
                "threadId": THREAD,
                "turn": { "status": "completed" }
            }
        }),
    );
    assert!(
        runtime
            .sessions
            .lock()
            .unwrap()
            .get(&turn.session_id)
            .unwrap()
            .launch_calls
            .has_closed_request(),
        "ID-less early close must retain closed_request + closed_runtime_generation"
    );
    // Now B2's tagged `item/completed` arrives in the post-close/pre-reply gap.
    send_codex_msg(
        &turn,
        &runtime,
        &pending,
        &json!({
            "method": "item/completed",
            "params": {
                "threadId": THREAD,
                "turnId": "turn-2b-post-close",
                "item": {
                    "type": "commandExecution",
                    "id": ITEM,
                    "cwd": worktree_cwd,
                    "command": SIZE_TEST,
                    "status": "completed",
                    "exitCode": 0,
                    "aggregatedOutput": PASSING,
                },
            }
        }),
    );
    assert!(
        runtime
            .sessions
            .lock()
            .unwrap()
            .get(&turn.session_id)
            .unwrap()
            .launch_calls
            .has_pending_request(&req_b2),
        "post-close/pre-reply ordinary reused terminal must be deferred for req_b2"
    );
    assert_eq!(
        turn.state.inner.lock().unwrap().test_run_observations[&exec_b2]
            .summary
            .state,
        TestRunState::Running
    );
    assert!(
        running_exec_ids(&turn, ITEM).contains(&Some(exec_b2.clone())),
        "B2 overlap marker must stay open until matching turn/start reply"
    );
    resp_b2_tx
        .send(Ok(json!({ "turn": { "id": "turn-2b-post-close" } })))
        .expect("send start_turn B2 response");
    recv_within_guard(&waiter_b2_done, "post-close B2 waiter completion")
        .expect("post-close B2 response waiter should complete");
    wait_for_carried_snapshots(&turn);
    {
        let sessions = runtime.sessions.lock().unwrap();
        let shared = sessions.get(&turn.session_id).unwrap();
        assert!(
            !shared.turn_started,
            "closed-turn replay must not reopen Turn B2"
        );
        assert!(!shared.launch_calls.has_pending_request(&req_b2));
        assert!(
            !shared.launch_calls.has_closed_request(),
            "replay take must clear closed_request and closed_runtime_generation"
        );
    }
    assert_eq!(
        turn.state.inner.lock().unwrap().test_run_observations[&exec_b2]
            .summary
            .state,
        TestRunState::Passed,
        "post-close/pre-reply deferred terminal must settle B2 Passed on matching reply"
    );
    assert!(
        !running_exec_ids(&turn, ITEM).contains(&Some(exec_b2)),
        "settled B2 must clear its overlap marker"
    );
    turn.record(|record| {
        let carried = record
            .engram
            .carried_checks
            .iter()
            .rev()
            .find(|c| c.check.key == ITEM)
            .expect("carried check for B2");
        assert_eq!(
            carried.check.end.as_ref().expect("ended").exit,
            EngramCommandExit::Code(0)
        );
    });

    // Turn 3 (C): negative control 1 — real JSON-RPC refusal after an ID-less
    // early close + post-close/pre-reply deferred terminal must discard the
    // queued frame and closed binding without settling C.
    dispatch_next_turn(&turn);
    let gen_c = turn.record(|record| record.active_turn_generation);
    let mut writer_c = Vec::new();
    handle_shared_codex_start_turn(
        &mut writer_c,
        &pending,
        &turn.state,
        &runtime.runtime_id,
        &runtime.sessions,
        &runtime.thread_sessions,
        None,
        &turn.session_id,
        THREAD,
        None,
        CodexPromptCommand {
            active_turn_generation: gen_c,
            approval_policy: CodexApprovalPolicy::Never,
            attachments: Vec::new(),
            cwd: worktree_cwd.clone(),
            model: "gpt-5.4".to_owned(),
            prompt: "Run ordinary test C".to_owned(),
            reasoning_effort: CodexReasoningEffort::Medium,
            service_tier: None,
            resume_thread_id: None,
            sandbox_mode: CodexSandboxMode::WorkspaceWrite,
            delivery_receipt: None,
        },
    )
    .expect("start_turn C should arm pending request");
    let (req_c, resp_c_tx) = take_pending_codex_request(&pending);
    let waiter_c_done = register_codex_reply_waiter_done(&req_c);
    send_codex_msg(
        &turn,
        &runtime,
        &pending,
        &json!({
            "method": "turn/started",
            "params": { "threadId": THREAD, "turn": {} }
        }),
    );
    send_codex_msg(
        &turn,
        &runtime,
        &pending,
        &json!({
            "method": "item/started",
            "params": {
                "threadId": THREAD,
                "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": SIZE_TEST },
            }
        }),
    );
    turn.wait_for_snapshots();
    let exec_c = find_obs_id_for_gen(&turn, ITEM, gen_c);
    send_codex_msg(
        &turn,
        &runtime,
        &pending,
        &json!({
            "method": "turn/completed",
            "params": {
                "threadId": THREAD,
                "turn": { "status": "completed" }
            }
        }),
    );
    send_codex_msg(
        &turn,
        &runtime,
        &pending,
        &json!({
            "method": "item/completed",
            "params": {
                "threadId": THREAD,
                "turnId": "turn-unresolved-refused",
                "item": {
                    "type": "commandExecution",
                    "id": ITEM,
                    "cwd": worktree_cwd,
                    "command": SIZE_TEST,
                    "status": "completed",
                    "exitCode": 0,
                    "aggregatedOutput": PASSING,
                },
            }
        }),
    );
    assert!(
        runtime
            .sessions
            .lock()
            .unwrap()
            .get(&turn.session_id)
            .unwrap()
            .launch_calls
            .has_pending_request(&req_c),
        "deferred frame must be queued for req_c before refusal"
    );
    resp_c_tx
        .send(Err(CodexResponseError::JsonRpc("turn rejected".to_owned())))
        .expect("send start_turn refusal");
    recv_within_guard(&waiter_c_done, "refusal response waiter completion")
        .expect("refusal response waiter should complete");
    {
        let sessions = runtime.sessions.lock().unwrap();
        let shared = sessions.get(&turn.session_id).unwrap();
        assert!(shared.pending_turn_start_request_id.is_none());
        assert!(
            !shared.launch_calls.has_pending_request(&req_c),
            "JSON-RPC refusal must discard queued frames for req_c"
        );
        assert!(
            !shared.launch_calls.has_closed_request(),
            "JSON-RPC refusal must clear closed_request and closed_runtime_generation"
        );
    }
    {
        let inner = turn.state.inner.lock().unwrap();
        assert_eq!(
            inner.test_run_observations[&exec_c].summary.state,
            TestRunState::Running,
            "refused turn must not settle from discarded deferred frame"
        );
    }

    // Turn 4 (D): negative control 2 — mismatched native turn ID in `turn/start`
    // reply for a post-close/pre-reply deferred frame must drop the frame
    // without settling D or leaking it to a successor.
    dispatch_next_turn(&turn);
    let gen_d = turn.record(|record| record.active_turn_generation);
    let mut writer_d = Vec::new();
    handle_shared_codex_start_turn(
        &mut writer_d,
        &pending,
        &turn.state,
        &runtime.runtime_id,
        &runtime.sessions,
        &runtime.thread_sessions,
        None,
        &turn.session_id,
        THREAD,
        None,
        CodexPromptCommand {
            active_turn_generation: gen_d,
            approval_policy: CodexApprovalPolicy::Never,
            attachments: Vec::new(),
            cwd: worktree_cwd.clone(),
            model: "gpt-5.4".to_owned(),
            prompt: "Run ordinary test D".to_owned(),
            reasoning_effort: CodexReasoningEffort::Medium,
            service_tier: None,
            resume_thread_id: None,
            sandbox_mode: CodexSandboxMode::WorkspaceWrite,
            delivery_receipt: None,
        },
    )
    .expect("start_turn D should arm pending request");
    let (req_d, resp_d_tx) = take_pending_codex_request(&pending);
    let waiter_d_done = register_codex_reply_waiter_done(&req_d);
    send_codex_msg(
        &turn,
        &runtime,
        &pending,
        &json!({
            "method": "turn/started",
            "params": { "threadId": THREAD, "turn": {} }
        }),
    );
    send_codex_msg(
        &turn,
        &runtime,
        &pending,
        &json!({
            "method": "item/started",
            "params": {
                "threadId": THREAD,
                "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": SIZE_TEST },
            }
        }),
    );
    turn.wait_for_snapshots();
    let exec_d = find_obs_id_for_gen(&turn, ITEM, gen_d);
    send_codex_msg(
        &turn,
        &runtime,
        &pending,
        &json!({
            "method": "turn/completed",
            "params": {
                "threadId": THREAD,
                "turn": { "status": "completed" }
            }
        }),
    );
    send_codex_msg(
        &turn,
        &runtime,
        &pending,
        &json!({
            "method": "item/completed",
            "params": {
                "threadId": THREAD,
                "turnId": "turn-4-wrong-tag",
                "item": {
                    "type": "commandExecution",
                    "id": ITEM,
                    "cwd": worktree_cwd,
                    "command": SIZE_TEST,
                    "status": "completed",
                    "exitCode": 0,
                    "aggregatedOutput": PASSING,
                },
            }
        }),
    );
    assert!(
        runtime
            .sessions
            .lock()
            .unwrap()
            .get(&turn.session_id)
            .unwrap()
            .launch_calls
            .has_pending_request(&req_d),
        "post-close terminal must be queued for req_d before mismatched reply"
    );
    resp_d_tx
        .send(Ok(json!({ "turn": { "id": "turn-4-actual" } })))
        .expect("send start_turn D mismatched response");
    recv_within_guard(&waiter_d_done, "mismatched D waiter completion")
        .expect("mismatched D response waiter should complete");
    {
        let sessions = runtime.sessions.lock().unwrap();
        let shared = sessions.get(&turn.session_id).unwrap();
        assert!(!shared.turn_started);
        assert!(!shared.launch_calls.has_pending_request(&req_d));
        assert!(!shared.launch_calls.has_closed_request());
    }
    assert_eq!(
        turn.state.inner.lock().unwrap().test_run_observations[&exec_d]
            .summary
            .state,
        TestRunState::Running,
        "mismatched reply must drop post-close deferred frame without settling D"
    );
}

/// Covers real successor `handle_shared_codex_start_turn` dispatch across an
/// ID-less early close:
/// 1. Queued successor C starts on the same attachment/thread/runtime before
///    early-closed B's late tagged terminal and before B's `turn/start` reply:
///    B's retained closed-queue handle receives the terminal and settles ONLY B
///    once on B's matching reply while C remains untouched.
/// 2. Refusal of an early-closed turn after a successor has started cleans up
///    both the detached closed queue and the retained index without affecting C.
/// 3. Exceeding the 4-slot retained closed-queue limit tracks overflow without
///    dropping pending turns or attributing ambiguous terminals to the successor,
///    and drains cleanly back to `(0, 0)` when all pending replies settle.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ordinary_reused_item_closed_queue_survives_successor_start_refusal_and_limit() {
    let (turn, worktree) = two_turns("ordinary-reuse-closed-queue-successor-refusal-limit");
    let worktree_cwd = cwd(&worktree);
    let runtime = shared_runtime(&turn);
    let pending: CodexPendingRequestMap = Arc::new(Mutex::new(HashMap::new()));

    let start_turn = |prompt: &str| {
        dispatch_next_turn(&turn);
        let turn_gen = turn.record(|record| record.active_turn_generation);
        let mut writer = Vec::new();
        handle_shared_codex_start_turn(
            &mut writer,
            &pending,
            &turn.state,
            &runtime.runtime_id,
            &runtime.sessions,
            &runtime.thread_sessions,
            None,
            &turn.session_id,
            THREAD,
            None,
            CodexPromptCommand {
                active_turn_generation: turn_gen,
                approval_policy: CodexApprovalPolicy::Never,
                attachments: Vec::new(),
                cwd: worktree_cwd.clone(),
                model: "gpt-5.4".to_owned(),
                prompt: prompt.to_owned(),
                reasoning_effort: CodexReasoningEffort::Medium,
                service_tier: None,
                resume_thread_id: None,
                sandbox_mode: CodexSandboxMode::WorkspaceWrite,
                delivery_receipt: None,
            },
        )
        .expect("start_turn should arm pending request");
        let (req, tx) = take_pending_codex_request(&pending);
        let done = register_codex_reply_waiter_done(&req);
        (turn_gen, req, tx, done)
    };

    // Turn 1 (A): settled ordinary cargo test on ITEM.
    let gen_a = activate_codex_turn(&turn, &runtime, "turn-1-a");
    send_codex_msg(
        &turn,
        &runtime,
        &pending,
        &json!({
            "method": "item/started",
            "params": {
                "threadId": THREAD,
                "turnId": "turn-1-a",
                "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": SIZE_TEST },
            }
        }),
    );
    send_codex_msg(
        &turn,
        &runtime,
        &pending,
        &json!({
            "method": "item/completed",
            "params": {
                "threadId": THREAD,
                "turnId": "turn-1-a",
                "item": {
                    "type": "commandExecution",
                    "id": ITEM,
                    "cwd": worktree_cwd,
                    "command": SIZE_TEST,
                    "status": "completed",
                    "exitCode": 0,
                    "aggregatedOutput": PASSING,
                },
            }
        }),
    );
    turn.wait_for_snapshots();
    let _exec_a = find_obs_id_for_gen(&turn, ITEM, gen_a);
    turn.finish();
    mark_codex_turn_idle(&turn, &runtime, "turn-1-a");

    // 1. Turn 2 (B) closes early without a turn ID, then queued Turn 3 (C)
    //    starts BEFORE B's late tagged item/completed and before either reply.
    let (gen_b, req_b, resp_b_tx, waiter_b_done) = start_turn("Run ordinary test B");
    send_codex_msg(
        &turn,
        &runtime,
        &pending,
        &json!({
            "method": "turn/started",
            "params": { "threadId": THREAD, "turn": {} }
        }),
    );
    send_codex_msg(
        &turn,
        &runtime,
        &pending,
        &json!({
            "method": "item/started",
            "params": {
                "threadId": THREAD,
                "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": SIZE_TEST },
            }
        }),
    );
    turn.wait_for_snapshots();
    let exec_b = find_obs_id_for_gen(&turn, ITEM, gen_b);
    send_codex_msg(
        &turn,
        &runtime,
        &pending,
        &json!({
            "method": "turn/completed",
            "params": {
                "threadId": THREAD,
                "turn": { "status": "completed" }
            }
        }),
    );

    // Queued successor C starts before B's late terminal or start reply.
    let (_gen_c, req_c, resp_c_tx, waiter_c_done) = start_turn("Run queued successor C");
    {
        let sessions = runtime.sessions.lock().unwrap();
        let shared = sessions.get(&turn.session_id).unwrap();
        assert_eq!(
            shared.pending_turn_start_request_id.as_deref(),
            Some(req_c.as_str())
        );
        assert_eq!(shared.launch_calls.retained_closed_queue_count(), (1, 0));
    }

    // B's late tagged completion arrives while C is awaiting turn/started.
    send_codex_msg(
        &turn,
        &runtime,
        &pending,
        &json!({
            "method": "item/completed",
            "params": {
                "threadId": THREAD,
                "turnId": "turn-2-b-after-c",
                "item": {
                    "type": "commandExecution",
                    "id": ITEM,
                    "cwd": worktree_cwd,
                    "command": SIZE_TEST,
                    "status": "completed",
                    "exitCode": 0,
                    "aggregatedOutput": PASSING,
                },
            }
        }),
    );
    assert!(
        runtime
            .sessions
            .lock()
            .unwrap()
            .get(&turn.session_id)
            .unwrap()
            .launch_calls
            .has_pending_request(&req_b),
        "B's late terminal must be queued in B's retained closed queue even after C started"
    );
    assert_eq!(
        turn.state.inner.lock().unwrap().test_run_observations[&exec_b]
            .summary
            .state,
        TestRunState::Running
    );

    // B's matching reply settles ONLY B while leaving C untouched.
    resp_b_tx
        .send(Ok(json!({ "turn": { "id": "turn-2-b-after-c" } })))
        .expect("send B reply");
    recv_within_guard(&waiter_b_done, "B closed-turn reply after C start")
        .expect("B reply waiter should complete");
    wait_for_carried_snapshots(&turn);
    {
        let sessions = runtime.sessions.lock().unwrap();
        let shared = sessions.get(&turn.session_id).unwrap();
        assert_eq!(
            shared.pending_turn_start_request_id.as_deref(),
            Some(req_c.as_str()),
            "replaying B must leave C's pending turn/start untouched"
        );
        assert!(!shared.turn_started, "replaying B must not mark C started");
        assert_eq!(shared.launch_calls.retained_closed_queue_count(), (0, 0));
    }
    assert_eq!(
        turn.state.inner.lock().unwrap().test_run_observations[&exec_b]
            .summary
            .state,
        TestRunState::Passed,
        "B must settle Passed when its reply arrives after C started"
    );
    assert!(
        !running_exec_ids(&turn, ITEM).contains(&Some(exec_b)),
        "B's overlap marker must clear after settlement"
    );
    turn.record(|record| {
        let carried = record
            .engram
            .carried_checks
            .iter()
            .rev()
            .find(|c| c.check.key == ITEM)
            .expect("carried check for B");
        assert_eq!(
            carried.check.end.as_ref().expect("ended").exit,
            EngramCommandExit::Code(0)
        );
    });

    // Complete C cleanly before the next control.
    resp_c_tx
        .send(Ok(json!({ "turn": { "id": "turn-3-c-clean" } })))
        .expect("send C reply");
    recv_within_guard(&waiter_c_done, "C reply").expect("C waiter should complete");
    send_codex_msg(
        &turn,
        &runtime,
        &pending,
        &json!({
            "method": "turn/completed",
            "params": { "threadId": THREAD, "turn": { "id": "turn-3-c-clean", "status": "completed" } }
        }),
    );

    // 2. Refusal control after successor start: D closes early, successor E
    //    starts, D's late terminal queues for D, then D gets JSON-RPC refusal ->
    //    clears D's queue & retained entry while leaving E intact and D Running.
    let (gen_d, req_d, resp_d_tx, waiter_d_done) = start_turn("Run ordinary test D");
    send_codex_msg(
        &turn,
        &runtime,
        &pending,
        &json!({ "method": "turn/started", "params": { "threadId": THREAD, "turn": {} } }),
    );
    send_codex_msg(
        &turn,
        &runtime,
        &pending,
        &json!({
            "method": "item/started",
            "params": {
                "threadId": THREAD,
                "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": SIZE_TEST },
            }
        }),
    );
    turn.wait_for_snapshots();
    let exec_d = find_obs_id_for_gen(&turn, ITEM, gen_d);
    send_codex_msg(
        &turn,
        &runtime,
        &pending,
        &json!({ "method": "turn/completed", "params": { "threadId": THREAD, "turn": { "status": "completed" } } }),
    );
    let (_gen_e, req_e, resp_e_tx, waiter_e_done) = start_turn("Run successor E");
    send_codex_msg(
        &turn,
        &runtime,
        &pending,
        &json!({
            "method": "item/completed",
            "params": {
                "threadId": THREAD,
                "turnId": "turn-4-d-refused",
                "item": {
                    "type": "commandExecution",
                    "id": ITEM,
                    "cwd": worktree_cwd,
                    "command": SIZE_TEST,
                    "status": "completed",
                    "exitCode": 0,
                    "aggregatedOutput": PASSING,
                },
            }
        }),
    );
    assert!(
        runtime
            .sessions
            .lock()
            .unwrap()
            .get(&turn.session_id)
            .unwrap()
            .launch_calls
            .has_pending_request(&req_d)
    );
    resp_d_tx
        .send(Err(CodexResponseError::JsonRpc(
            "rejected after successor".to_owned(),
        )))
        .expect("send D refusal");
    recv_within_guard(&waiter_d_done, "D refusal after E start")
        .expect("D refusal waiter should complete");
    {
        let sessions = runtime.sessions.lock().unwrap();
        let shared = sessions.get(&turn.session_id).unwrap();
        assert_eq!(
            shared.pending_turn_start_request_id.as_deref(),
            Some(req_e.as_str())
        );
        assert!(!shared.launch_calls.has_pending_request(&req_d));
        assert_eq!(shared.launch_calls.retained_closed_queue_count(), (0, 0));
    }
    assert_eq!(
        turn.state.inner.lock().unwrap().test_run_observations[&exec_d]
            .summary
            .state,
        TestRunState::Running
    );
    resp_e_tx
        .send(Ok(json!({ "turn": { "id": "turn-5-e-clean" } })))
        .expect("send E reply");
    recv_within_guard(&waiter_e_done, "E reply").expect("E waiter should complete");
    send_codex_msg(
        &turn,
        &runtime,
        &pending,
        &json!({
            "method": "turn/completed",
            "params": { "threadId": THREAD, "turn": { "id": "turn-5-e-clean", "status": "completed" } }
        }),
    );

    // 3. Limit control: 5 early-closed turns awaiting replies before Turn 6
    //    saturate the 4-slot retained index (`(4, 1)`). An unresolved terminal
    //    must not guess an owner or attribute to Turn 6, and settling all 5
    //    pending replies returns the index to `(0, 0)`.
    let mut overflow_waiters = Vec::new();
    for idx in 0..5 {
        let (_g, req, tx, done) = start_turn(&format!("Early-close overflow {idx}"));
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({ "method": "turn/started", "params": { "threadId": THREAD, "turn": {} } }),
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": SIZE_TEST },
                }
            }),
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({ "method": "turn/completed", "params": { "threadId": THREAD, "turn": { "status": "completed" } } }),
        );
        overflow_waiters.push((req, tx, done));
    }
    let (gen_f, req_f, resp_f_tx, waiter_f_done) = start_turn("Successor F under overflow");
    {
        let sessions = runtime.sessions.lock().unwrap();
        let shared = sessions.get(&turn.session_id).unwrap();
        assert_eq!(
            shared.launch_calls.retained_closed_queue_count(),
            (4, 1),
            "5 early-closed turns must keep 4 retained handles and 1 overflow count"
        );
    }
    // Start F provisionally: first test reused ITEM under overflow (parks one
    // copy in F's pending queue without adopting the unresolved tag and never
    // attributes to F), then verify a fresh item key settles normally via real
    // protocol events despite overflow on ITEM (no direct state mutation).
    send_codex_msg(
        &turn,
        &runtime,
        &pending,
        &json!({ "method": "turn/started", "params": { "threadId": THREAD, "turn": {} } }),
    );
    send_codex_msg(
        &turn,
        &runtime,
        &pending,
        &json!({
            "method": "item/started",
            "params": {
                "threadId": THREAD,
                "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": SIZE_TEST },
            }
        }),
    );
    turn.wait_for_snapshots();
    let exec_f = find_obs_id_for_gen(&turn, ITEM, gen_f);
    send_codex_msg(
        &turn,
        &runtime,
        &pending,
        &json!({
            "method": "item/completed",
            "params": {
                "threadId": THREAD,
                "turnId": "turn-overflow-ambiguous",
                "item": {
                    "type": "commandExecution",
                    "id": ITEM,
                    "cwd": worktree_cwd,
                    "command": SIZE_TEST,
                    "status": "completed",
                    "exitCode": 0,
                    "aggregatedOutput": PASSING,
                },
            }
        }),
    );
    {
        let sessions = runtime.sessions.lock().unwrap();
        let shared = sessions.get(&turn.session_id).unwrap();
        assert!(
            shared.turn_id.is_none(),
            "overflow ambiguity must not adopt unresolved tag for successor F"
        );
        assert!(
            shared.launch_calls.has_pending_request(&req_f),
            "reused-key ambiguity under overflow parks one copy in F's pending queue without adopting tag"
        );
    }
    assert_eq!(
        turn.state.inner.lock().unwrap().test_run_observations[&exec_f]
            .summary
            .state,
        TestRunState::Running,
        "overflow ambiguity must never attribute terminal to successor F"
    );
    const FRESH_ITEM: &str = "call-fresh-under-overflow";
    send_codex_msg(
        &turn,
        &runtime,
        &pending,
        &json!({
            "method": "item/started",
            "params": {
                "threadId": THREAD,
                "item": { "type": "commandExecution", "id": FRESH_ITEM, "cwd": worktree_cwd, "command": SIZE_TEST },
            }
        }),
    );
    turn.wait_for_snapshots();
    let exec_fresh = find_obs_id_for_gen(&turn, FRESH_ITEM, gen_f);
    send_codex_msg(
        &turn,
        &runtime,
        &pending,
        &json!({
            "method": "item/completed",
            "params": {
                "threadId": THREAD,
                "turnId": "turn-6-f-clean",
                "item": {
                    "type": "commandExecution",
                    "id": FRESH_ITEM,
                    "cwd": worktree_cwd,
                    "command": SIZE_TEST,
                    "status": "completed",
                    "exitCode": 0,
                    "aggregatedOutput": PASSING,
                },
            }
        }),
    );
    assert_eq!(
        turn.state.inner.lock().unwrap().test_run_observations[&exec_fresh]
            .summary
            .state,
        TestRunState::Passed,
        "fresh item key must settle normally even while other keys have closed-queue overflow"
    );
    // Settle all 5 early-closed waiters (including the overflowed 5th) and F.
    for (idx, (_req, tx, done)) in overflow_waiters.into_iter().enumerate() {
        tx.send(Ok(
            json!({ "turn": { "id": format!("turn-overflow-settled-{idx}") } }),
        ))
        .expect("send overflow reply");
        recv_within_guard(&done, "overflow waiter completion")
            .expect("overflow waiter should complete");
    }
    assert_eq!(
        runtime
            .sessions
            .lock()
            .unwrap()
            .get(&turn.session_id)
            .unwrap()
            .launch_calls
            .retained_closed_queue_count(),
        (0, 0),
        "settling all pending early-closed replies must clear both retained entries and overflow count"
    );
    resp_f_tx
        .send(Ok(json!({ "turn": { "id": "turn-6-f-clean" } })))
        .expect("send F reply");
    recv_within_guard(&waiter_f_done, "F reply").expect("F waiter should complete");
    assert_eq!(
        turn.state.inner.lock().unwrap().test_run_observations[&exec_f]
            .summary
            .state,
        TestRunState::Running,
        "unknown-tagged overflow frame must not settle F after F confirms a different turn ID"
    );
}

/// Covers:
/// 1. Base selected aggregate-admission limit (`<= 256 KiB`): a turnless
///    selected FULL terminal over 256 KiB on a reused item with two selected
///    generations stays `Ambiguous` (never expands chunked scanning to settle an
///    earlier selected execution), and a mixed selected+ordinary key likewise
///    preserves the base limit, while pure ordinary `> 256 KiB` still resolves.
/// 2. Interrupted `> 256 KiB` ordinary focused completion with `RUN <dir>` only
///    (no `results:` line) produces identical artifact association and verdict
///    after deferred compaction replay as direct delivery, while a contradictory
///    tail stays `Unknown` + `Error` with no artifact misattribution.
#[test]
fn ordinary_reused_item_selected_large_limit_and_run_only_artifact_replay() {
    const SELECTED_FULL_CMD: &str = "node scripts/test-launcher.mjs full --input commit --request-message-id mailbox-message-11111111-2222-4333-8444-555555555555";
    const FOCUSED_CMD: &str = "node scripts/test-launcher.mjs focused -- cargo test --lib";
    const CHUNK_LIMIT: usize = 256 * 1024;
    assert!(is_selected_codex_launcher_command(SELECTED_FULL_CMD));
    assert!(is_selected_codex_full_command(SELECTED_FULL_CMD));

    // 1. Selected FULL >256 KiB on a reused item with two open selected FULL
    //    generations must stay Ambiguous (base 2d277877 behavior).
    {
        let (turn, worktree) = two_turns("ordinary-reuse-selected-large-ambiguous");
        let worktree_cwd = cwd(&worktree);
        let runtime = shared_runtime(&turn);
        let pending = Arc::new(Mutex::new(HashMap::new()));
        let run_a = "test-91aa1111-2222-4333-8444-aaaaaaaaaaaa";

        let gen_a = activate_codex_turn(&turn, &runtime, "turn-sel-a");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-sel-a",
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": SELECTED_FULL_CMD },
                }
            }),
        );
        turn.wait_for_snapshots();
        let exec_a = find_obs_id_for_gen(&turn, ITEM, gen_a);
        let obs_a_started_at = obs_started_at(&turn, &exec_a);
        let dir_a =
            write_ordinary_focused_run_at(&worktree, &turn.session_id, run_a, &obs_a_started_at);
        // Bind A to dir_a via artifact output so RUN dir_a uniquely identifies A
        // if >256 KiB scanning were erroneously enabled for selected.
        turn.state.observe_test_command_artifact(
            &turn.session_id,
            &EngramObservationProvenance::Runtime {
                token: RuntimeToken::Codex(runtime.runtime_id.clone()),
                turn_generation: gen_a,
            },
            ITEM,
            SELECTED_FULL_CMD,
            &format!("RUN {}\n", dir_a.display()),
            false,
        );
        turn.finish();
        mark_codex_turn_idle(&turn, &runtime, "turn-sel-a");

        dispatch_next_turn(&turn);
        let gen_b = activate_codex_turn(&turn, &runtime, "turn-sel-b");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-sel-b",
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": SELECTED_FULL_CMD },
                }
            }),
        );
        turn.wait_for_snapshots();
        let exec_b = find_obs_id_for_gen(&turn, ITEM, gen_b);

        let large_selected_output = format!(
            "RUN {}\n{}\nPASS {run_a} exit=0\n",
            dir_a.display(),
            "s".repeat(CHUNK_LIMIT + 64)
        );
        let item_val = json!({
            "type": "commandExecution",
            "id": ITEM,
            "cwd": worktree_cwd,
            "command": SELECTED_FULL_CMD,
            "status": "completed",
            "exitCode": 0,
            "aggregatedOutput": large_selected_output,
        });
        let ownership = {
            let sessions = runtime.sessions.lock().unwrap();
            let shared = sessions.get(&turn.session_id).unwrap();
            turn.state.classify_codex_reused_terminal(
                &turn.session_id,
                &RuntimeToken::Codex(runtime.runtime_id.clone()),
                gen_b,
                ITEM,
                &item_val,
                None,
                false,
                true,
                true,
                true,
                false,
                &shared.launch_calls,
            )
        };
        assert!(
            matches!(ownership, CodexReusedTerminalOwnership::Ambiguous),
            "turnless >256 KiB selected FULL terminal must preserve base Ambiguous behavior, got {ownership:?}"
        );
        assert_eq!(
            turn.state.inner.lock().unwrap().test_run_observations[&exec_a]
                .summary
                .state,
            TestRunState::Running
        );
        assert_eq!(
            turn.state.inner.lock().unwrap().test_run_observations[&exec_b]
                .summary
                .state,
            TestRunState::Running
        );

        // Mixed key control: earlier ordinary FOCUSED_CMD bound to dir_a +
        // current selected FULL on ITEM -> key involves selected, so >256 KiB
        // FOCUSED_CMD with `RUN dir_a` must NOT expand chunked scanning to
        // settle earlier A via `EarlierGeneration` or `MatchedOpen`.
        let (mixed_turn, mixed_wt) = two_turns("ordinary-reuse-mixed-selected-large-limit");
        let mixed_cwd = cwd(&mixed_wt);
        let mixed_rt = shared_runtime(&mixed_turn);
        let mixed_pending = Arc::new(Mutex::new(HashMap::new()));
        let mixed_run_a = "test-91cc1111-2222-4333-8444-cccccccccccc";
        let mixed_gen_a = activate_codex_turn(&mixed_turn, &mixed_rt, "turn-mixed-a");
        send_codex_msg(
            &mixed_turn,
            &mixed_rt,
            &mixed_pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-mixed-a",
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": mixed_cwd, "command": FOCUSED_CMD },
                }
            }),
        );
        mixed_turn.wait_for_snapshots();
        let mixed_exec_a = find_obs_id_for_gen(&mixed_turn, ITEM, mixed_gen_a);
        let mixed_started_at = obs_started_at(&mixed_turn, &mixed_exec_a);
        let mixed_dir_a = write_ordinary_focused_run_at(
            &mixed_wt,
            &mixed_turn.session_id,
            mixed_run_a,
            &mixed_started_at,
        );
        mixed_turn.state.observe_test_command_artifact(
            &mixed_turn.session_id,
            &EngramObservationProvenance::Runtime {
                token: RuntimeToken::Codex(mixed_rt.runtime_id.clone()),
                turn_generation: mixed_gen_a,
            },
            ITEM,
            FOCUSED_CMD,
            &format!("RUN {}\n", mixed_dir_a.display()),
            false,
        );
        assert_obs_bound_run(&mixed_turn, &mixed_exec_a, mixed_run_a);
        mixed_turn.finish();
        mark_codex_turn_idle(&mixed_turn, &mixed_rt, "turn-mixed-a");
        dispatch_next_turn(&mixed_turn);
        let mixed_gen_b = activate_codex_turn(&mixed_turn, &mixed_rt, "turn-mixed-b");
        send_codex_msg(
            &mixed_turn,
            &mixed_rt,
            &mixed_pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-mixed-b",
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": mixed_cwd, "command": SELECTED_FULL_CMD },
                }
            }),
        );
        mixed_turn.wait_for_snapshots();
        let mixed_large_output = format!(
            "RUN {}\n{}\nPASS {mixed_run_a} exit=0\n",
            mixed_dir_a.display(),
            "m".repeat(CHUNK_LIMIT + 64)
        );
        let mixed_item = json!({
            "type": "commandExecution",
            "id": ITEM,
            "cwd": mixed_cwd,
            "command": FOCUSED_CMD,
            "status": "completed",
            "exitCode": 0,
            "aggregatedOutput": mixed_large_output,
        });
        assert!(
            mixed_turn.state.codex_item_key_involves_selected(
                &mixed_turn.session_id,
                &RuntimeToken::Codex(mixed_rt.runtime_id.clone()),
                ITEM,
            ),
            "mixed key with selected observations must report involves_selected"
        );
        let (mixed_ownership, mixed_earlier) = {
            let sessions = mixed_rt.sessions.lock().unwrap();
            let shared = sessions.get(&mixed_turn.session_id).unwrap();
            let tok = RuntimeToken::Codex(mixed_rt.runtime_id.clone());
            let ownership = mixed_turn.state.classify_codex_reused_terminal(
                &mixed_turn.session_id,
                &tok,
                mixed_gen_b,
                ITEM,
                &mixed_item,
                None,
                false,
                true,
                true,
                true,
                false,
                &shared.launch_calls,
            );
            let earlier = mixed_turn.state.resolve_codex_earlier_locator_target(
                &mixed_turn.session_id,
                &tok,
                Some(mixed_gen_b),
                None,
                true,
                ITEM,
                &mixed_item,
                &shared.launch_calls,
            );
            (ownership, earlier)
        };
        assert!(
            !matches!(
                mixed_ownership,
                CodexReusedTerminalOwnership::EarlierGeneration { .. }
            ),
            "mixed key >256 KiB terminal must not expand chunked scanning into EarlierGeneration, got {mixed_ownership:?}"
        );
        assert!(
            !matches!(
                mixed_earlier,
                CodexEarlierLocatorResolution::MatchedOpen { .. }
            ),
            "mixed key >256 KiB terminal must not expand chunked scanning into MatchedOpen, got {mixed_earlier:?}"
        );
    }

    // 2. Interrupted >256 KiB ordinary focused completion with RUN only (no
    //    `results:` line): deferred replay must associate the exact same run
    //    artifact and verdict as direct delivery, while a contradictory tail
    //    stays Unknown + Error with no artifact attached.
    {
        let (turn, worktree) = two_turns("ordinary-reuse-run-only-artifact-replay");
        let worktree_cwd = cwd(&worktree);
        let runtime = shared_runtime(&turn);
        let pending = Arc::new(Mutex::new(HashMap::new()));

        // Turn 1 (A): settled ordinary focused run on ITEM so ITEM is reused.
        let gen_a = activate_codex_turn(&turn, &runtime, "turn-1-a");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-1-a",
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": FOCUSED_CMD },
                }
            }),
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-1-a",
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": FOCUSED_CMD,
                        "status": "completed",
                        "exitCode": 0,
                        "aggregatedOutput": PASSING,
                    },
                }
            }),
        );
        turn.wait_for_snapshots();
        let _exec_a = find_obs_id_for_gen(&turn, ITEM, gen_a);
        turn.finish();
        mark_codex_turn_idle(&turn, &runtime, "turn-1-a");

        // Turn 2 (B, direct delivery): interrupted >256 KiB with RUN only (no results:).
        dispatch_next_turn(&turn);
        let gen_b = activate_codex_turn(&turn, &runtime, "turn-2-b");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-2-b",
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": FOCUSED_CMD },
                }
            }),
        );
        turn.wait_for_snapshots();
        let exec_b = find_obs_id_for_gen(&turn, ITEM, gen_b);
        let run_direct = "test-92bb1111-2222-4333-8444-bbbbbbbbbbbb";
        let dir_direct = write_ordinary_focused_run(&worktree, &turn.session_id, run_direct);
        let interrupted_direct = format!(
            "RUN {}\n{}\n",
            dir_direct.display(),
            "d".repeat(CHUNK_LIMIT + 64)
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-2-b",
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": FOCUSED_CMD,
                        "status": "failed",
                        "exitCode": 1,
                        "aggregatedOutput": interrupted_direct,
                    },
                }
            }),
        );
        let (direct_state, direct_exit, direct_artifact) = {
            let inner = turn.state.inner.lock().unwrap();
            let row = &inner.test_run_observations[&exec_b];
            (
                row.summary.state,
                row.summary.exit_code,
                row.artifact.as_ref().map(|a| a.run_id.clone()),
            )
        };
        assert_eq!(direct_artifact.as_deref(), Some(run_direct));
        assert_eq!(direct_state, TestRunState::Failed);
        assert_eq!(direct_exit, Some(1));

        // Turn 3 (C, deferred pre-confirmation replay): identical interrupted
        // >256 KiB RUN-only output must associate run_deferred with the exact
        // same verdict as direct delivery.
        turn.finish();
        mark_codex_turn_idle(&turn, &runtime, "turn-2-b");
        dispatch_next_turn(&turn);
        let gen_c = turn.record(|record| record.active_turn_generation);
        {
            let mut sessions = runtime.sessions.lock().unwrap();
            let shared = sessions.get_mut(&turn.session_id).unwrap();
            shared.turn_id = None;
            shared.turn_started = true;
            shared.turn_started_before_response = true;
            shared.turn_id_provisional = false;
            shared.completed_turn_id = None;
            shared.pending_turn_start_request_id = Some("req-c-run-only".to_owned());
            shared.active_turn_generation = Some(gen_c);
            shared.launch_calls = Default::default();
            shared.recorder = Default::default();
        }
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": FOCUSED_CMD },
                }
            }),
        );
        turn.wait_for_snapshots();
        let exec_c = find_obs_id_for_gen(&turn, ITEM, gen_c);
        let run_deferred = "test-92cc1111-2222-4333-8444-cccccccccccc";
        let dir_deferred = write_ordinary_focused_run(&worktree, &turn.session_id, run_deferred);
        let interrupted_deferred = format!(
            "RUN {}\n{}\n",
            dir_deferred.display(),
            "e".repeat(CHUNK_LIMIT + 64)
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-3-c",
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": FOCUSED_CMD,
                        "status": "failed",
                        "exitCode": 1,
                        "aggregatedOutput": interrupted_deferred,
                    },
                }
            }),
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "turn/started",
                "params": {
                    "threadId": THREAD,
                    "turn": { "id": "turn-3-c" },
                }
            }),
        );
        let (replayed_state, replayed_exit, replayed_artifact) = {
            let inner = turn.state.inner.lock().unwrap();
            let row = &inner.test_run_observations[&exec_c];
            (
                row.summary.state,
                row.summary.exit_code,
                row.artifact.as_ref().map(|a| a.run_id.clone()),
            )
        };
        assert_eq!(
            replayed_artifact.as_deref(),
            Some(run_deferred),
            "deferred RUN-only >256 KiB replay must associate the original run artifact"
        );
        assert_eq!(replayed_state, direct_state);
        assert_eq!(replayed_exit, direct_exit);

        // Turn 4 (D, contradictory tail control): RUN dir_1 + >256 KiB + RUN dir_2
        // must stay Unknown with no artifact attached.
        turn.finish();
        mark_codex_turn_idle(&turn, &runtime, "turn-3-c");
        dispatch_next_turn(&turn);
        let gen_d = turn.record(|record| record.active_turn_generation);
        {
            let mut sessions = runtime.sessions.lock().unwrap();
            let shared = sessions.get_mut(&turn.session_id).unwrap();
            shared.turn_id = None;
            shared.turn_started = true;
            shared.turn_started_before_response = true;
            shared.turn_id_provisional = false;
            shared.completed_turn_id = None;
            shared.pending_turn_start_request_id = Some("req-d-run-contradictory".to_owned());
            shared.active_turn_generation = Some(gen_d);
            shared.launch_calls = Default::default();
            shared.recorder = Default::default();
        }
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": FOCUSED_CMD },
                }
            }),
        );
        turn.wait_for_snapshots();
        let exec_d = find_obs_id_for_gen(&turn, ITEM, gen_d);
        let contradictory_run_only = format!(
            "RUN {}\n{}\nRUN {}\n",
            dir_direct.display(),
            "f".repeat(CHUNK_LIMIT + 64),
            dir_deferred.display()
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-4-d",
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": FOCUSED_CMD,
                        "status": "failed",
                        "exitCode": 1,
                        "aggregatedOutput": contradictory_run_only,
                    },
                }
            }),
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "turn/started",
                "params": {
                    "threadId": THREAD,
                    "turn": { "id": "turn-4-d" },
                }
            }),
        );
        {
            let inner = turn.state.inner.lock().unwrap();
            let row = &inner.test_run_observations[&exec_d];
            assert_eq!(row.summary.state, TestRunState::Unknown);
            assert!(
                row.artifact.is_none(),
                "contradictory >256 KiB tail must not attach an artifact on replay"
            );
        }
    }
}

/// Covers:
/// 1. Provisional tag precedence during closed ordinary replay: a delayed
///    B-tagged `item/agentMessage/delta` provisionally sets C's `turn_id` to
///    B's native ID while C is open on the same `ITEM`, then B's `turn/start`
///    reply confirms B -> B settles `Passed` once, C stays `Running` with its
///    overlap marker intact, and C's own terminal still settles C cleanly.
/// 2. Provisional successor C's own tagged terminal on a reused `ITEM` while
///    earlier closed B is open parks in C's pending queue without adopting the
///    tag and settles C on C's confirmation without disturbing B.
/// 3. Earlier B's tagged terminal arriving while provisional C is open on the
///    same `ITEM` settles ONLY B in both reply orders (`B -> C` and `C -> B`),
///    as well as when C's `turn/start` is refused (while a wrong-tagged terminal
///    under C refusal never settles B).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ordinary_reused_item_provisional_tag_and_ambiguous_handoff_orders() {
    const CMD_B: &str = "cargo test --lib alpha";
    const CMD_C: &str = "cargo test --lib beta";

    let make_start_turn = |turn: &EOCheckedTurn,
                           runtime: &SharedCodexRuntime,
                           pending: &CodexPendingRequestMap,
                           worktree_cwd: &str,
                           prompt: &str| {
        dispatch_next_turn(turn);
        let turn_gen = turn.record(|record| record.active_turn_generation);
        let mut writer = Vec::new();
        handle_shared_codex_start_turn(
            &mut writer,
            pending,
            &turn.state,
            &runtime.runtime_id,
            &runtime.sessions,
            &runtime.thread_sessions,
            None,
            &turn.session_id,
            THREAD,
            None,
            CodexPromptCommand {
                active_turn_generation: turn_gen,
                approval_policy: CodexApprovalPolicy::Never,
                attachments: Vec::new(),
                cwd: worktree_cwd.to_owned(),
                model: "gpt-5.4".to_owned(),
                prompt: prompt.to_owned(),
                reasoning_effort: CodexReasoningEffort::Medium,
                service_tier: None,
                resume_thread_id: None,
                sandbox_mode: CodexSandboxMode::WorkspaceWrite,
                delivery_receipt: None,
            },
        )
        .expect("start_turn should arm pending request");
        let (req, tx) = take_pending_codex_request(pending);
        let done = register_codex_reply_waiter_done(&req);
        (turn_gen, req, tx, done)
    };

    // 1. M1: delayed B-tagged agentMessage/delta provisionally sets C's turn_id
    //    to B's native ID while C is open on ITEM, then B confirms -> B settles
    //    Passed once, C stays Running with marker intact, and C's own terminal works.
    {
        let (turn, worktree) = two_turns("ordinary-reuse-m1-provisional-delta-vs-closed-b");
        let worktree_cwd = cwd(&worktree);
        let runtime = shared_runtime(&turn);
        let pending: CodexPendingRequestMap = Arc::new(Mutex::new(HashMap::new()));

        // Seed Turn 1 (A) settled on ITEM so ITEM is reused.
        let gen_a = activate_codex_turn(&turn, &runtime, "turn-m1-a");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-m1-a",
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": SIZE_TEST },
                }
            }),
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-m1-a",
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": SIZE_TEST,
                        "status": "completed",
                        "exitCode": 0,
                        "aggregatedOutput": PASSING,
                    },
                }
            }),
        );
        turn.wait_for_snapshots();
        let _ = find_obs_id_for_gen(&turn, ITEM, gen_a);
        turn.finish();
        mark_codex_turn_idle(&turn, &runtime, "turn-m1-a");

        // Turn 2 (B) closes early without turn ID while SIZE_TEST is open on ITEM.
        let (gen_b, req_b, resp_b_tx, waiter_b_done) =
            make_start_turn(&turn, &runtime, &pending, &worktree_cwd, "Turn B");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({ "method": "turn/started", "params": { "threadId": THREAD, "turn": {} } }),
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": SIZE_TEST },
                }
            }),
        );
        turn.wait_for_snapshots();
        let exec_b = find_obs_id_for_gen(&turn, ITEM, gen_b);
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({ "method": "turn/completed", "params": { "threadId": THREAD, "turn": { "status": "completed" } } }),
        );

        // Turn 3 (C) starts before B's reply; B's terminal queues in B's closed queue
        // while C has not yet started ITEM.
        let (gen_c, _req_c, resp_c_tx, waiter_c_done) =
            make_start_turn(&turn, &runtime, &pending, &worktree_cwd, "Turn C");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({ "method": "turn/started", "params": { "threadId": THREAD, "turn": {} } }),
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-m1-b",
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": SIZE_TEST,
                        "status": "completed",
                        "exitCode": 0,
                        "aggregatedOutput": PASSING,
                    },
                }
            }),
        );
        assert!(
            runtime
                .sessions
                .lock()
                .unwrap()
                .get(&turn.session_id)
                .unwrap()
                .launch_calls
                .has_pending_request(&req_b)
        );

        // Delayed B-tagged delta provisionally assigns turn_id = "turn-m1-b" on C,
        // and C opens its own SIZE_TEST on the same ITEM.
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/agentMessage/delta",
                "params": { "threadId": THREAD, "turnId": "turn-m1-b", "delta": "late delta from B" }
            }),
        );
        {
            let sessions = runtime.sessions.lock().unwrap();
            let shared = sessions.get(&turn.session_id).unwrap();
            assert_eq!(shared.turn_id.as_deref(), Some("turn-m1-b"));
            assert!(shared.turn_id_provisional);
        }
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": SIZE_TEST },
                }
            }),
        );
        turn.wait_for_snapshots();
        let exec_c = find_obs_id_for_gen(&turn, ITEM, gen_c);
        assert_eq!(running_exec_ids(&turn, ITEM), vec![Some(exec_b.clone())]);

        // B's turn/start reply confirms "turn-m1-b": MUST settle ONLY B Passed once,
        // keep C Running with its active check/call intact, and leave C's card Running.
        resp_b_tx
            .send(Ok(json!({ "turn": { "id": "turn-m1-b" } })))
            .expect("send B reply");
        recv_within_guard(&waiter_b_done, "M1 B reply").expect("B waiter should complete");
        wait_for_carried_snapshots(&turn);
        {
            let inner = turn.state.inner.lock().unwrap();
            assert_eq!(
                inner.test_run_observations[&exec_b].summary.state,
                TestRunState::Passed,
                "B must settle Passed once on its proven reply"
            );
            assert_eq!(
                inner.test_run_observations[&exec_c].summary.state,
                TestRunState::Running,
                "provisional C tag matching B must never let B's replay retire or settle C"
            );
        }
        assert!(
            running_exec_ids(&turn, ITEM).is_empty(),
            "B's carried overlap marker must clear when B settles"
        );
        assert!(
            !turn.state.has_consumed_codex_terminal_for_turn(
                &turn.session_id,
                &RuntimeToken::Codex(runtime.runtime_id.clone()),
                Some(gen_c),
                ITEM,
            ),
            "B's replay must not consume C's terminal marker on ITEM"
        );
        turn.record(|record| {
            assert!(
                record
                    .engram
                    .active_turn_checks
                    .iter()
                    .any(|check| check.key == ITEM && check.end.is_none()),
                "C's active turn check must stay open without consuming its marker"
            );
            let latest_card = record
                .session
                .messages
                .iter()
                .rev()
                .find_map(|m| match m {
                    Message::Command {
                        command, status, ..
                    } if command == SIZE_TEST => Some(*status),
                    _ => None,
                })
                .expect("C's command card");
            assert_eq!(
                latest_card,
                CommandStatus::Running,
                "B's replay must not finalize C's command card"
            );
        });

        // C confirms "turn-m1-c" and delivers its own terminal -> C settles Passed cleanly.
        resp_c_tx
            .send(Ok(json!({ "turn": { "id": "turn-m1-c" } })))
            .expect("send C reply");
        recv_within_guard(&waiter_c_done, "M1 C reply").expect("C waiter should complete");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-m1-c",
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": SIZE_TEST,
                        "status": "completed",
                        "exitCode": 0,
                        "aggregatedOutput": PASSING,
                    },
                }
            }),
        );
        assert_eq!(
            turn.state.inner.lock().unwrap().test_run_observations[&exec_c]
                .summary
                .state,
            TestRunState::Passed,
            "C's own terminal must still settle C Passed after B replayed"
        );
        assert!(running_exec_ids(&turn, ITEM).is_empty());
    }

    // 2. M2a: Provisional C's own tagged terminal on reused ITEM while earlier
    //    closed B is still open parks in C's pending queue without adopting tag
    //    and settles ONLY C on C's confirmation (leaving B Running until B confirms).
    {
        let (turn, worktree) = two_turns("ordinary-reuse-m2-own-c-while-b-open");
        turn.finish();
        let worktree_cwd = cwd(&worktree);
        let runtime = shared_runtime(&turn);
        let pending: CodexPendingRequestMap = Arc::new(Mutex::new(HashMap::new()));

        let (gen_b, _req_b, resp_b_tx, waiter_b_done) =
            make_start_turn(&turn, &runtime, &pending, &worktree_cwd, "Turn B");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({ "method": "turn/started", "params": { "threadId": THREAD, "turn": {} } }),
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": CMD_B },
                }
            }),
        );
        turn.wait_for_snapshots();
        let exec_b = find_obs_id_for_gen(&turn, ITEM, gen_b);
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({ "method": "turn/completed", "params": { "threadId": THREAD, "turn": { "status": "completed" } } }),
        );

        let (gen_c, req_c, resp_c_tx, waiter_c_done) =
            make_start_turn(&turn, &runtime, &pending, &worktree_cwd, "Turn C");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({ "method": "turn/started", "params": { "threadId": THREAD, "turn": {} } }),
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": CMD_C },
                }
            }),
        );
        turn.wait_for_snapshots();
        let exec_c = find_obs_id_for_gen(&turn, ITEM, gen_c);

        // C's own tagged terminal arrives while provisional and while B's closed queue is open.
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-m2-own-c",
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": CMD_C,
                        "status": "completed",
                        "exitCode": 0,
                        "aggregatedOutput": PASSING,
                    },
                }
            }),
        );
        {
            let sessions = runtime.sessions.lock().unwrap();
            let shared = sessions.get(&turn.session_id).unwrap();
            assert!(
                shared.turn_id.is_none(),
                "ambiguous reused terminal must not adopt tag on provisional C"
            );
            assert!(shared.launch_calls.has_pending_request(&req_c));
        }

        // C confirms "turn-m2-own-c" -> C settles Passed; B stays Running.
        resp_c_tx
            .send(Ok(json!({ "turn": { "id": "turn-m2-own-c" } })))
            .expect("send C reply");
        recv_within_guard(&waiter_c_done, "M2a C reply").expect("C waiter should complete");
        {
            let inner = turn.state.inner.lock().unwrap();
            assert_eq!(
                inner.test_run_observations[&exec_c].summary.state,
                TestRunState::Passed,
                "C's own parked terminal must settle C on C's confirmation"
            );
            assert_eq!(
                inner.test_run_observations[&exec_b].summary.state,
                TestRunState::Running,
                "settling C must leave earlier open B untouched"
            );
        }

        // Now B's terminal and reply settle B cleanly.
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-m2-own-b",
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": CMD_B,
                        "status": "completed",
                        "exitCode": 0,
                        "aggregatedOutput": PASSING,
                    },
                }
            }),
        );
        resp_b_tx
            .send(Ok(json!({ "turn": { "id": "turn-m2-own-b" } })))
            .expect("send B reply");
        recv_within_guard(&waiter_b_done, "M2a B reply").expect("B waiter should complete");
        wait_for_carried_snapshots(&turn);
        assert_eq!(
            turn.state.inner.lock().unwrap().test_run_observations[&exec_b]
                .summary
                .state,
            TestRunState::Passed
        );
    }

    // 3. M2b: B's tagged terminal arriving during provisional C with open C on
    //    the same ITEM settles ONLY B in BOTH reply orders (`B -> C` and `C -> B`),
    //    leaving C Running until C's own terminal arrives.
    for b_replies_first in [true, false] {
        let label = if b_replies_first {
            "ordinary-reuse-m2-b-terminal-order-b-then-c"
        } else {
            "ordinary-reuse-m2-b-terminal-order-c-then-b"
        };
        let (turn, worktree) = two_turns(label);
        turn.finish();
        let worktree_cwd = cwd(&worktree);
        let runtime = shared_runtime(&turn);
        let pending: CodexPendingRequestMap = Arc::new(Mutex::new(HashMap::new()));

        let (gen_b, _req_b, resp_b_tx, waiter_b_done) =
            make_start_turn(&turn, &runtime, &pending, &worktree_cwd, "Turn B");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({ "method": "turn/started", "params": { "threadId": THREAD, "turn": {} } }),
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": SIZE_TEST },
                }
            }),
        );
        turn.wait_for_snapshots();
        let exec_b = find_obs_id_for_gen(&turn, ITEM, gen_b);
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({ "method": "turn/completed", "params": { "threadId": THREAD, "turn": { "status": "completed" } } }),
        );

        let (gen_c, req_c, resp_c_tx, waiter_c_done) =
            make_start_turn(&turn, &runtime, &pending, &worktree_cwd, "Turn C");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({ "method": "turn/started", "params": { "threadId": THREAD, "turn": {} } }),
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": SIZE_TEST },
                }
            }),
        );
        turn.wait_for_snapshots();
        let exec_c = find_obs_id_for_gen(&turn, ITEM, gen_c);

        // B's terminal arrives while both B (closed) and C (provisional) are open on ITEM.
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-m2-b-order",
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": SIZE_TEST,
                        "status": "completed",
                        "exitCode": 0,
                        "aggregatedOutput": PASSING,
                    },
                }
            }),
        );
        {
            let sessions = runtime.sessions.lock().unwrap();
            let shared = sessions.get(&turn.session_id).unwrap();
            assert!(shared.turn_id.is_none());
            assert!(shared.launch_calls.has_pending_request(&req_c));
        }

        if b_replies_first {
            resp_b_tx
                .send(Ok(json!({ "turn": { "id": "turn-m2-b-order" } })))
                .expect("send B reply first");
            recv_within_guard(&waiter_b_done, "M2b B reply first")
                .expect("B waiter should complete");
            wait_for_carried_snapshots(&turn);
            {
                let inner = turn.state.inner.lock().unwrap();
                assert_eq!(
                    inner.test_run_observations[&exec_b].summary.state,
                    TestRunState::Passed,
                    "B -> C order must extract and settle B on B's reply"
                );
                assert_eq!(
                    inner.test_run_observations[&exec_c].summary.state,
                    TestRunState::Running
                );
            }
            assert!(
                !runtime
                    .sessions
                    .lock()
                    .unwrap()
                    .get(&turn.session_id)
                    .unwrap()
                    .launch_calls
                    .has_pending_request(&req_c),
                "extracted B terminal must leave no second copy in C's pending queue"
            );
            resp_c_tx
                .send(Ok(json!({ "turn": { "id": "turn-m2-c-order" } })))
                .expect("send C reply second");
            recv_within_guard(&waiter_c_done, "M2b C reply second")
                .expect("C waiter should complete");
        } else {
            resp_c_tx
                .send(Ok(json!({ "turn": { "id": "turn-m2-c-order" } })))
                .expect("send C reply first");
            recv_within_guard(&waiter_c_done, "M2b C reply first")
                .expect("C waiter should complete");
            {
                let inner = turn.state.inner.lock().unwrap();
                assert_eq!(
                    inner.test_run_observations[&exec_b].summary.state,
                    TestRunState::Running,
                    "C confirming another turn ID alone does not prove B before B replies"
                );
                assert_eq!(
                    inner.test_run_observations[&exec_c].summary.state,
                    TestRunState::Running
                );
            }
            resp_b_tx
                .send(Ok(json!({ "turn": { "id": "turn-m2-b-order" } })))
                .expect("send B reply second");
            recv_within_guard(&waiter_b_done, "M2b B reply second")
                .expect("B waiter should complete");
            wait_for_carried_snapshots(&turn);
        }

        {
            let inner = turn.state.inner.lock().unwrap();
            assert_eq!(
                inner.test_run_observations[&exec_b].summary.state,
                TestRunState::Passed,
                "B must settle Passed in both reply orders (b_replies_first={b_replies_first})"
            );
            assert_eq!(
                inner.test_run_observations[&exec_c].summary.state,
                TestRunState::Running,
                "C must stay Running until its own terminal arrives (b_replies_first={b_replies_first})"
            );
        }
        assert!(
            running_exec_ids(&turn, ITEM).is_empty(),
            "B's carried overlap marker must clear when B settles"
        );
        assert!(
            !turn.state.has_consumed_codex_terminal_for_turn(
                &turn.session_id,
                &RuntimeToken::Codex(runtime.runtime_id.clone()),
                Some(gen_c),
                ITEM,
            ),
            "C's terminal marker must stay unconsumed"
        );

        // C's own terminal now settles C cleanly.
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-m2-c-order",
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": SIZE_TEST,
                        "status": "completed",
                        "exitCode": 0,
                        "aggregatedOutput": PASSING,
                    },
                }
            }),
        );
        assert_eq!(
            turn.state.inner.lock().unwrap().test_run_observations[&exec_c]
                .summary
                .state,
            TestRunState::Passed
        );
        assert!(running_exec_ids(&turn, ITEM).is_empty());
    }

    // 4. M2c: C refusal (`JsonRpc` error) rescues a parked B terminal into B's
    //    unique closed queue (settling B when `tag == native_B`, and dropping
    //    without settling B when `tag != native_B`).
    for tag_matches_b in [true, false] {
        let label = if tag_matches_b {
            "ordinary-reuse-m2-c-refusal-rescues-b"
        } else {
            "ordinary-reuse-m2-c-refusal-drops-foreign-tag"
        };
        let (turn, worktree) = two_turns(label);
        turn.finish();
        let worktree_cwd = cwd(&worktree);
        let runtime = shared_runtime(&turn);
        let pending: CodexPendingRequestMap = Arc::new(Mutex::new(HashMap::new()));

        let (gen_b, _req_b, resp_b_tx, waiter_b_done) =
            make_start_turn(&turn, &runtime, &pending, &worktree_cwd, "Turn B");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({ "method": "turn/started", "params": { "threadId": THREAD, "turn": {} } }),
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": SIZE_TEST },
                }
            }),
        );
        turn.wait_for_snapshots();
        let exec_b = find_obs_id_for_gen(&turn, ITEM, gen_b);
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({ "method": "turn/completed", "params": { "threadId": THREAD, "turn": { "status": "completed" } } }),
        );

        let (_gen_c, _req_c, resp_c_tx, waiter_c_done) =
            make_start_turn(&turn, &runtime, &pending, &worktree_cwd, "Turn C");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({ "method": "turn/started", "params": { "threadId": THREAD, "turn": {} } }),
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": SIZE_TEST },
                }
            }),
        );
        turn.wait_for_snapshots();

        let frame_tag = if tag_matches_b {
            "turn-m2-refusal-b"
        } else {
            "turn-m2-refusal-other"
        };
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "turnId": frame_tag,
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": SIZE_TEST,
                        "status": "completed",
                        "exitCode": 0,
                        "aggregatedOutput": PASSING,
                    },
                }
            }),
        );

        // C is refused before B replies.
        resp_c_tx
            .send(Err(CodexResponseError::JsonRpc("refused C".to_owned())))
            .expect("send C refusal");
        recv_within_guard(&waiter_c_done, "M2c C refusal").expect("C waiter should complete");
        assert_eq!(
            turn.state.inner.lock().unwrap().test_run_observations[&exec_b]
                .summary
                .state,
            TestRunState::Running
        );

        // B replies with "turn-m2-refusal-b".
        resp_b_tx
            .send(Ok(json!({ "turn": { "id": "turn-m2-refusal-b" } })))
            .expect("send B reply");
        recv_within_guard(&waiter_b_done, "M2c B reply").expect("B waiter should complete");
        wait_for_carried_snapshots(&turn);
        let expected_b = if tag_matches_b {
            TestRunState::Passed
        } else {
            TestRunState::Running
        };
        assert_eq!(
            turn.state.inner.lock().unwrap().test_run_observations[&exec_b]
                .summary
                .state,
            expected_b,
            "refused-C handoff must settle B iff tag matches B's proven native turn ID"
        );
    }

    // 5. M2d: B already confirmed while C provisionally adopted B's tag (live
    //    late B terminal settles B without touching C), plus Transport/runtime
    //    exit teardown leaves no queued frames or panic.
    {
        let (turn, worktree) = two_turns("ordinary-reuse-m2-confirmed-b-and-transport-exit");
        turn.finish();
        let worktree_cwd = cwd(&worktree);
        let runtime = shared_runtime(&turn);
        let pending: CodexPendingRequestMap = Arc::new(Mutex::new(HashMap::new()));

        let (gen_b, _req_b, resp_b_tx, waiter_b_done) =
            make_start_turn(&turn, &runtime, &pending, &worktree_cwd, "Turn B");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({ "method": "turn/started", "params": { "threadId": THREAD, "turn": {} } }),
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": SIZE_TEST },
                }
            }),
        );
        turn.wait_for_snapshots();
        let exec_b = find_obs_id_for_gen(&turn, ITEM, gen_b);
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({ "method": "turn/completed", "params": { "threadId": THREAD, "turn": { "status": "completed" } } }),
        );

        let (gen_c, req_c, resp_c_tx, waiter_c_done) =
            make_start_turn(&turn, &runtime, &pending, &worktree_cwd, "Turn C");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({ "method": "turn/started", "params": { "threadId": THREAD, "turn": {} } }),
        );
        // Delayed B delta provisionally sets C's turn_id = "turn-m2-b-already".
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/agentMessage/delta",
                "params": { "threadId": THREAD, "turnId": "turn-m2-b-already", "delta": "late delta" }
            }),
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": SIZE_TEST },
                }
            }),
        );
        turn.wait_for_snapshots();
        let exec_c = find_obs_id_for_gen(&turn, ITEM, gen_c);

        // B confirms BEFORE B's terminal arrives.
        resp_b_tx
            .send(Ok(json!({ "turn": { "id": "turn-m2-b-already" } })))
            .expect("send B reply");
        recv_within_guard(&waiter_b_done, "M2d B reply").expect("B waiter should complete");

        // Now B's live terminal arrives while C still provisionally holds "turn-m2-b-already".
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-m2-b-already",
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": SIZE_TEST,
                        "status": "completed",
                        "exitCode": 0,
                        "aggregatedOutput": PASSING,
                    },
                }
            }),
        );
        wait_for_carried_snapshots(&turn);
        {
            let inner = turn.state.inner.lock().unwrap();
            assert_eq!(
                inner.test_run_observations[&exec_b].summary.state,
                TestRunState::Passed,
                "already-confirmed B terminal must settle B even if C provisionally adopted B's tag"
            );
            assert_eq!(
                inner.test_run_observations[&exec_c].summary.state,
                TestRunState::Running
            );
        }
        assert!(
            running_exec_ids(&turn, ITEM).is_empty(),
            "B's carried overlap marker must clear when B settles"
        );
        assert!(
            !turn.state.has_consumed_codex_terminal_for_turn(
                &turn.session_id,
                &RuntimeToken::Codex(runtime.runtime_id.clone()),
                Some(gen_c),
                ITEM,
            ),
            "C's terminal marker must stay unconsumed"
        );

        // Transport/runtime exit tears down provisional C (and any open carried
        // check on the exited runtime) cleanly without leaving open checks or
        // retained queues.
        resp_c_tx
            .send(Err(CodexResponseError::Transport(
                "runtime exited".to_owned(),
            )))
            .expect("send C transport error");
        recv_within_guard(&waiter_c_done, "M2d C transport exit")
            .expect("C transport waiter should complete");
        {
            let sessions = runtime.sessions.lock().unwrap();
            let shared = sessions.get(&turn.session_id).unwrap();
            assert!(!shared.launch_calls.has_pending_request(&req_c));
            assert_eq!(shared.launch_calls.retained_closed_queue_count(), (0, 0));
        }
        turn.record(|record| {
            assert!(
                !record
                    .runtime
                    .matches_runtime_token(&RuntimeToken::Codex(runtime.runtime_id.clone())),
                "runtime exit must detach the exited Codex runtime token"
            );
            assert!(
                record.engram.active_turn_checks.is_empty(),
                "runtime exit must leave no open active_turn_checks"
            );
            assert!(
                record.engram.running_codex_tests.is_empty(),
                "runtime exit must clear running_codex_tests markers for the exited runtime"
            );
            assert!(
                record
                    .engram
                    .carried_checks
                    .iter()
                    .all(|carried| carried.check.end.is_some()),
                "runtime exit must leave no open carried checks on the exited runtime"
            );
        });
    }

    // 6. M2e: Runtime exit while B is still unconfirmed in closed_queues and
    //    B's terminal is parked in provisional C's pending queue drains both
    //    queues and closes all open Engram checks cleanly.
    {
        let (turn, worktree) = two_turns("ordinary-reuse-m2-runtime-exit-while-parked");
        turn.finish();
        let worktree_cwd = cwd(&worktree);
        let runtime = shared_runtime(&turn);
        let pending: CodexPendingRequestMap = Arc::new(Mutex::new(HashMap::new()));

        let (_gen_b, req_b, resp_b_tx, waiter_b_done) =
            make_start_turn(&turn, &runtime, &pending, &worktree_cwd, "Turn B");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({ "method": "turn/started", "params": { "threadId": THREAD, "turn": {} } }),
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": SIZE_TEST },
                }
            }),
        );
        turn.wait_for_snapshots();
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({ "method": "turn/completed", "params": { "threadId": THREAD, "turn": { "status": "completed" } } }),
        );

        let (_gen_c, req_c, resp_c_tx, waiter_c_done) =
            make_start_turn(&turn, &runtime, &pending, &worktree_cwd, "Turn C");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({ "method": "turn/started", "params": { "threadId": THREAD, "turn": {} } }),
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": SIZE_TEST },
                }
            }),
        );
        turn.wait_for_snapshots();
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-m2e-b",
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": SIZE_TEST,
                        "status": "completed",
                        "exitCode": 0,
                        "aggregatedOutput": PASSING,
                    },
                }
            }),
        );

        // Runtime transport dies on both C and B.
        resp_c_tx
            .send(Err(CodexResponseError::Transport(
                "runtime exited".to_owned(),
            )))
            .expect("send C transport error");
        recv_within_guard(&waiter_c_done, "M2e C transport exit")
            .expect("C transport waiter should complete");
        resp_b_tx
            .send(Err(CodexResponseError::Transport(
                "runtime exited".to_owned(),
            )))
            .expect("send B transport error");
        recv_within_guard(&waiter_b_done, "M2e B transport exit")
            .expect("B transport waiter should complete");
        {
            let sessions = runtime.sessions.lock().unwrap();
            let shared = sessions.get(&turn.session_id).unwrap();
            assert!(!shared.launch_calls.has_pending_request(&req_c));
            assert!(!shared.launch_calls.has_pending_request(&req_b));
            assert_eq!(shared.launch_calls.retained_closed_queue_count(), (0, 0));
        }
        turn.record(|record| {
            assert!(record.engram.active_turn_checks.is_empty());
            assert!(record.engram.running_codex_tests.is_empty());
            assert!(
                record
                    .engram
                    .carried_checks
                    .iter()
                    .all(|carried| carried.check.end.is_some()),
                "runtime exit must leave no open carried checks for unconfirmed B"
            );
        });
    }

    // 9. Mixed-key >256 KiB boundary parity across closed and open replay:
    //    queueing a >256 KiB ordinary launcher terminal while pure ordinary and
    //    then introducing selected ownership on the same key before replay must
    //    enforce the exact same truncation + Suppress boundary as queueing after
    //    selected already existed (no RUN, no verdict credit, no artifact, and
    //    successor untouched), while exact ==256 KiB and pure-ordinary >256 KiB
    //    preserve their existing evidence.
    {
        const SELECTED_FULL_CMD: &str = "node scripts/test-launcher.mjs full --input commit --request-message-id mailbox-message-11111111-2222-4333-8444-555555555555";
        const FOCUSED_CMD: &str = "node scripts/test-launcher.mjs focused -- cargo test --lib";
        const CHUNK_LIMIT: usize = 256 * 1024;
        #[derive(Clone, Copy)]
        enum MixedReplayMode {
            ClosedSelectedAfterQueueOverLimit,
            ClosedSelectedBeforeQueueOverLimit,
            ClosedSelectedAfterQueueAtExactLimit,
            ClosedPureOrdinaryOverLimit,
            OpenSelectedBeforeReplyOverLimit,
        }

        let mut closed_over_limit_verdicts = Vec::new();
        for (label, mode) in [
            (
                "closed_selected_after_queue_over_limit",
                MixedReplayMode::ClosedSelectedAfterQueueOverLimit,
            ),
            (
                "closed_selected_before_queue_over_limit",
                MixedReplayMode::ClosedSelectedBeforeQueueOverLimit,
            ),
            (
                "closed_selected_after_queue_at_exact_limit",
                MixedReplayMode::ClosedSelectedAfterQueueAtExactLimit,
            ),
            (
                "closed_pure_ordinary_over_limit",
                MixedReplayMode::ClosedPureOrdinaryOverLimit,
            ),
            (
                "open_selected_before_reply_over_limit",
                MixedReplayMode::OpenSelectedBeforeReplyOverLimit,
            ),
        ] {
            let (turn, worktree) = two_turns(&format!("ordinary-reuse-{label}"));
            turn.finish();
            let worktree_cwd = cwd(&worktree);
            let runtime = shared_runtime(&turn);
            let pending: CodexPendingRequestMap = Arc::new(Mutex::new(HashMap::new()));

            // Turn 0 settles an earlier command on `ITEM` so Turn 1's `ITEM` is
            // a reused key (`reused_ordinary_unresolved_tag == true`). For the
            // baseline mode, Turn 0 is already selected; for all other modes,
            // Turn 0 is pure ordinary.
            let turn_0_cmd = if matches!(mode, MixedReplayMode::ClosedSelectedBeforeQueueOverLimit)
            {
                SELECTED_FULL_CMD
            } else {
                FOCUSED_CMD
            };
            let (_gen_0, _req_0, resp_0_tx, waiter_0_done) = make_start_turn(
                &turn,
                &runtime,
                &pending,
                &worktree_cwd,
                "Turn 0 settled earlier check",
            );
            resp_0_tx
                .send(Ok(json!({ "turn": { "id": "turn-mixed-lim-0" } })))
                .expect("send turn 0 reply");
            recv_within_guard(&waiter_0_done, "turn 0 reply").expect("turn 0 waiter");
            send_codex_msg(
                &turn,
                &runtime,
                &pending,
                &json!({
                    "method": "turn/started",
                    "params": { "threadId": THREAD, "turn": { "id": "turn-mixed-lim-0" } },
                }),
            );
            send_codex_msg(
                &turn,
                &runtime,
                &pending,
                &json!({
                    "method": "item/started",
                    "params": {
                        "threadId": THREAD,
                        "turnId": "turn-mixed-lim-0",
                        "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": turn_0_cmd },
                    },
                }),
            );
            turn.wait_for_snapshots();
            send_codex_msg(
                &turn,
                &runtime,
                &pending,
                &json!({
                    "method": "item/completed",
                    "params": {
                        "threadId": THREAD,
                        "turnId": "turn-mixed-lim-0",
                        "item": {
                            "type": "commandExecution",
                            "id": ITEM,
                            "cwd": worktree_cwd,
                            "command": turn_0_cmd,
                            "status": "completed",
                            "exitCode": 0,
                            "aggregatedOutput": "ok\n",
                        },
                    },
                }),
            );
            send_codex_msg(
                &turn,
                &runtime,
                &pending,
                &json!({
                    "method": "turn/completed",
                    "params": { "threadId": THREAD, "turn": { "id": "turn-mixed-lim-0", "status": "completed" } },
                }),
            );

            // Turn 1 starts without a confirmed `turnId` and queues a large
            // ordinary launcher terminal with valid RUN + PASS + results.json.
            let (gen_1, _req_1, resp_1_tx, waiter_1_done) = make_start_turn(
                &turn,
                &runtime,
                &pending,
                &worktree_cwd,
                "Turn 1 large ordinary launcher",
            );
            send_codex_msg(
                &turn,
                &runtime,
                &pending,
                &json!({ "method": "turn/started", "params": { "threadId": THREAD, "turn": {} } }),
            );
            send_codex_msg(
                &turn,
                &runtime,
                &pending,
                &json!({
                    "method": "item/started",
                    "params": {
                        "threadId": THREAD,
                        "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": FOCUSED_CMD },
                    },
                }),
            );
            turn.wait_for_snapshots();
            let exec_1 = find_obs_id_for_gen(&turn, ITEM, gen_1);
            let run_1 = "test-92aa1111-2222-4333-8444-aaaaaaaaaaaa";
            let dir_1 = write_passed_ordinary_focused_run(
                &worktree,
                &turn.session_id,
                run_1,
                "cargo",
                &["test", "--lib"],
                "cargo-libtest",
            );
            let prefix = format!("RUN {}\n", dir_1.display());
            let suffix = format!(
                "\nPASS {run_1} exit=0\nresults: {}\nfocused: passed exit=0 log={}\n",
                dir_1.join("results.json").display(),
                dir_1.join("focused.log").display(),
            );
            let target_len =
                if matches!(mode, MixedReplayMode::ClosedSelectedAfterQueueAtExactLimit) {
                    CHUNK_LIMIT
                } else {
                    CHUNK_LIMIT + 64
                };
            let pad_len = target_len
                .checked_sub(prefix.len() + suffix.len())
                .expect("256 KiB body must fit prefix and suffix");
            let large_output = format!("{prefix}{}{suffix}", "q".repeat(pad_len));
            assert_eq!(large_output.len(), target_len);

            send_codex_msg(
                &turn,
                &runtime,
                &pending,
                &json!({
                    "method": "item/completed",
                    "params": {
                        "threadId": THREAD,
                        "turnId": "turn-mixed-lim-1",
                        "item": {
                            "type": "commandExecution",
                            "id": ITEM,
                            "cwd": worktree_cwd,
                            "command": FOCUSED_CMD,
                            "status": "completed",
                            "exitCode": 0,
                            "aggregatedOutput": large_output,
                        },
                    },
                }),
            );

            let mut successor_exec_id = None;
            if matches!(mode, MixedReplayMode::OpenSelectedBeforeReplyOverLimit) {
                // While Turn 1 is still open awaiting its `turn/start` reply,
                // selected ownership appears on the same `ITEM` key.
                send_codex_msg(
                    &turn,
                    &runtime,
                    &pending,
                    &json!({
                        "method": "item/started",
                        "params": {
                            "threadId": THREAD,
                            "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": SELECTED_FULL_CMD },
                        },
                    }),
                );
                turn.wait_for_snapshots();
            } else {
                // Close Turn 1 BEFORE its `turn/start` reply arrives, then open
                // Turn 2 on the same `ITEM` key.
                send_codex_msg(
                    &turn,
                    &runtime,
                    &pending,
                    &json!({
                        "method": "turn/completed",
                        "params": { "threadId": THREAD, "turn": { "status": "completed" } },
                    }),
                );
                let turn_2_cmd = if matches!(mode, MixedReplayMode::ClosedPureOrdinaryOverLimit) {
                    SIZE_TEST
                } else {
                    SELECTED_FULL_CMD
                };
                let (gen_2, _req_2, resp_2_tx, waiter_2_done) = make_start_turn(
                    &turn,
                    &runtime,
                    &pending,
                    &worktree_cwd,
                    "Turn 2 successor on reused item",
                );
                resp_2_tx
                    .send(Ok(json!({ "turn": { "id": "turn-mixed-lim-2" } })))
                    .expect("send turn 2 reply");
                recv_within_guard(&waiter_2_done, "turn 2 reply").expect("turn 2 waiter");
                send_codex_msg(
                    &turn,
                    &runtime,
                    &pending,
                    &json!({
                        "method": "turn/started",
                        "params": { "threadId": THREAD, "turn": { "id": "turn-mixed-lim-2" } },
                    }),
                );
                send_codex_msg(
                    &turn,
                    &runtime,
                    &pending,
                    &json!({
                        "method": "item/started",
                        "params": {
                            "threadId": THREAD,
                            "turnId": "turn-mixed-lim-2",
                            "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": turn_2_cmd },
                        },
                    }),
                );
                turn.wait_for_snapshots();
                successor_exec_id = Some(find_obs_id_for_gen(&turn, ITEM, gen_2));
            }

            // Delayed `turn/start` reply for Turn 1 triggers replay.
            resp_1_tx
                .send(Ok(json!({ "turn": { "id": "turn-mixed-lim-1" } })))
                .expect("send turn 1 reply");
            recv_within_guard(&waiter_1_done, "turn 1 reply").expect("turn 1 waiter");
            if successor_exec_id.is_some() {
                wait_for_carried_snapshots(&turn);
            }
            turn.wait_for_snapshots();

            let (obs_1_state, obs_1_artifact, obs_1_refusal) = {
                let inner = turn.state.inner.lock().unwrap();
                let obs_1 = &inner.test_run_observations[&exec_1];
                if let Some(exec_2) = successor_exec_id.as_deref() {
                    let obs_2 = &inner.test_run_observations[exec_2];
                    assert_eq!(
                        obs_2.summary.state,
                        TestRunState::Running,
                        "{label}: successor Turn 2 must stay Running untouched"
                    );
                    assert!(
                        obs_2.artifact.is_none() && obs_2.native_completion_refusal.is_none(),
                        "{label}: successor Turn 2 must receive neither artifact nor refusal"
                    );
                }
                (
                    obs_1.summary.state,
                    obs_1.artifact.as_ref().map(|a| a.run_id.clone()),
                    obs_1.native_completion_refusal.clone(),
                )
            };
            let check_end = turn.record(|record| {
                let from_carried = record
                    .engram
                    .carried_checks
                    .iter()
                    .rev()
                    .find(|c| c.check.key == ITEM && c.check.command.normalized == FOCUSED_CMD)
                    .and_then(|c| c.check.end.as_ref())
                    .map(|end| (end.exit, end.showed_passing_tests));
                let from_active = record
                    .engram
                    .active_turn_checks
                    .iter()
                    .rev()
                    .find(|c| c.key == ITEM && c.command.normalized == FOCUSED_CMD)
                    .and_then(|c| c.end.as_ref())
                    .map(|end| (end.exit, end.showed_passing_tests));
                from_carried.or(from_active)
            });

            match mode {
                MixedReplayMode::ClosedSelectedAfterQueueOverLimit
                | MixedReplayMode::ClosedSelectedBeforeQueueOverLimit => {
                    assert!(
                        obs_1_artifact.is_none(),
                        "{label}: >256 KiB mixed-key replay must NOT attach artifact"
                    );
                    assert!(
                        obs_1_refusal.is_none(),
                        "{label}: >256 KiB mixed-key replay must suppress rather than refuse: {obs_1_refusal:?}"
                    );
                    assert!(
                        check_end.is_none_or(|(_, passed)| !passed),
                        "{label}: >256 KiB mixed-key replay must NOT credit passing tests from compacted output: {check_end:?}"
                    );
                    closed_over_limit_verdicts.push((
                        obs_1_state,
                        obs_1_artifact,
                        obs_1_refusal,
                        check_end,
                    ));
                }
                MixedReplayMode::OpenSelectedBeforeReplyOverLimit => {
                    assert!(
                        obs_1_artifact.is_none(),
                        "{label}: open replay on >256 KiB mixed key must NOT attach artifact"
                    );
                    assert!(
                        obs_1_refusal.is_none(),
                        "{label}: open replay on >256 KiB mixed key must suppress rather than refuse: {obs_1_refusal:?}"
                    );
                    assert!(
                        check_end.is_none_or(|(_, passed)| !passed),
                        "{label}: open replay on >256 KiB mixed key must NOT credit passing tests: {check_end:?}"
                    );
                }
                MixedReplayMode::ClosedSelectedAfterQueueAtExactLimit
                | MixedReplayMode::ClosedPureOrdinaryOverLimit => {
                    assert_eq!(
                        obs_1_state,
                        TestRunState::Passed,
                        "{label}: must preserve valid Passing settlement"
                    );
                    assert_eq!(
                        obs_1_artifact.as_deref(),
                        Some(run_1),
                        "{label}: must attach valid artifact"
                    );
                    assert!(obs_1_refusal.is_none());
                    assert_eq!(
                        check_end,
                        Some((EngramCommandExit::Code(0), true)),
                        "{label}: must preserve passing test credit"
                    );
                }
            }
        }
        assert_eq!(
            closed_over_limit_verdicts[0], closed_over_limit_verdicts[1],
            "selected-after-queue and selected-before-queue >256 KiB replays must match identically"
        );

        // 10. Closed mixed-key completion-only B isolation (A/B/C), queued
        //     tagged selected start behind >256 KiB ordinary terminal (matching
        //     vs foreign tag), and per-key selected retirement overflow (X/Y).
        let mut replay_isolation_failures: Vec<String> = Vec::new();

        // 10a. Carried ordinary A + completion-only closed B (>256 KiB on A's
        //      item ID and command) + active selected C on the same item ID in
        //      BOTH arrival orders (terminal-first closed replay AND
        //      reply-first live delivery): B must NOT fall back to ByCommand or
        //      settle/remove A's running marker, must leave C untouched, and
        //      A's own later completion must settle ONLY A.
        for delivery_order in ["terminal_first_replay", "reply_first_live"] {
            let (turn, worktree) = two_turns(&format!(
                "ordinary-reuse-completion-only-b-mixed-{delivery_order}"
            ));
            turn.finish();
            let worktree_cwd = cwd(&worktree);
            let runtime = shared_runtime(&turn);
            let pending: CodexPendingRequestMap = Arc::new(Mutex::new(HashMap::new()));

            // Turn A: start ordinary FOCUSED_CMD on ITEM and close turn while
            // A is still running (carried open).
            let (gen_a, _req_a, resp_a_tx, waiter_a_done) = make_start_turn(
                &turn,
                &runtime,
                &pending,
                &worktree_cwd,
                "Turn A carried ordinary",
            );
            resp_a_tx
                .send(Ok(json!({ "turn": { "id": "turn-abc-a" } })))
                .expect("send turn A reply");
            recv_within_guard(&waiter_a_done, "turn A reply").expect("turn A waiter");
            send_codex_msg(
                &turn,
                &runtime,
                &pending,
                &json!({
                    "method": "turn/started",
                    "params": { "threadId": THREAD, "turn": { "id": "turn-abc-a" } },
                }),
            );
            send_codex_msg(
                &turn,
                &runtime,
                &pending,
                &json!({
                    "method": "item/started",
                    "params": {
                        "threadId": THREAD,
                        "turnId": "turn-abc-a",
                        "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": FOCUSED_CMD },
                    },
                }),
            );
            turn.wait_for_snapshots();
            let exec_a = find_obs_id_for_gen(&turn, ITEM, gen_a);
            send_codex_msg(
                &turn,
                &runtime,
                &pending,
                &json!({
                    "method": "turn/completed",
                    "params": { "threadId": THREAD, "turn": { "id": "turn-abc-a", "status": "completed" } },
                }),
            );

            // Turn B: ID-less start, NO item/started (completion-only), with a
            // >256 KiB terminal naming Turn B on A's item ID and command.
            let (_gen_b, _req_b, resp_b_tx, waiter_b_done) = make_start_turn(
                &turn,
                &runtime,
                &pending,
                &worktree_cwd,
                "Turn B completion-only closed",
            );
            send_codex_msg(
                &turn,
                &runtime,
                &pending,
                &json!({ "method": "turn/started", "params": { "threadId": THREAD, "turn": {} } }),
            );
            let run_b = "test-93bb1111-2222-4333-8444-bbbbbbbbbbbb";
            let dir_b = write_passed_ordinary_focused_run(
                &worktree,
                &turn.session_id,
                run_b,
                "cargo",
                &["test", "--lib"],
                "cargo-libtest",
            );
            let large_b = format!(
                "RUN {}\n{}\nPASS {run_b} exit=0\nresults: {}\nfocused: passed exit=0 log={}\n",
                dir_b.display(),
                "b".repeat(CHUNK_LIMIT + 64),
                dir_b.join("results.json").display(),
                dir_b.join("focused.log").display(),
            );
            let b_completed_msg = json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-abc-b",
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": FOCUSED_CMD,
                        "status": "completed",
                        "exitCode": 0,
                        "aggregatedOutput": large_b,
                    },
                },
            });
            if delivery_order == "terminal_first_replay" {
                send_codex_msg(&turn, &runtime, &pending, &b_completed_msg);
            }
            send_codex_msg(
                &turn,
                &runtime,
                &pending,
                &json!({
                    "method": "turn/completed",
                    "params": { "threadId": THREAD, "turn": { "status": "completed" } },
                }),
            );
            if delivery_order == "reply_first_live" {
                // Confirm Turn B's reply before Turn C starts and before B's
                // late completion-only terminal arrives live.
                resp_b_tx
                    .send(Ok(json!({ "turn": { "id": "turn-abc-b" } })))
                    .expect("send turn B reply");
                recv_within_guard(&waiter_b_done, "turn B reply").expect("turn B waiter");
            } else {
                // Keep resp_b_tx for delayed replay after Turn C starts.
                let _ = &resp_b_tx;
            }

            // Turn C: confirmed selected FULL on the same ITEM.
            let (gen_c, _req_c, resp_c_tx, waiter_c_done) = make_start_turn(
                &turn,
                &runtime,
                &pending,
                &worktree_cwd,
                "Turn C active selected",
            );
            resp_c_tx
                .send(Ok(json!({ "turn": { "id": "turn-abc-c" } })))
                .expect("send turn C reply");
            recv_within_guard(&waiter_c_done, "turn C reply").expect("turn C waiter");
            send_codex_msg(
                &turn,
                &runtime,
                &pending,
                &json!({
                    "method": "turn/started",
                    "params": { "threadId": THREAD, "turn": { "id": "turn-abc-c" } },
                }),
            );
            send_codex_msg(
                &turn,
                &runtime,
                &pending,
                &json!({
                    "method": "item/started",
                    "params": {
                        "threadId": THREAD,
                        "turnId": "turn-abc-c",
                        "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": SELECTED_FULL_CMD },
                    },
                }),
            );
            turn.wait_for_snapshots();
            let exec_c = find_obs_id_for_gen(&turn, ITEM, gen_c);

            if delivery_order == "terminal_first_replay" {
                // Confirm Turn B's delayed reply -> must DropNoOp without touching A or C.
                resp_b_tx
                    .send(Ok(json!({ "turn": { "id": "turn-abc-b" } })))
                    .expect("send turn B reply");
                recv_within_guard(&waiter_b_done, "turn B reply").expect("turn B waiter");
            } else {
                // Deliver Turn B's completion-only terminal live while C is active.
                send_codex_msg(&turn, &runtime, &pending, &b_completed_msg);
            }
            wait_for_carried_snapshots(&turn);
            turn.wait_for_snapshots();

            let (a_state, a_artifact, c_state, c_artifact) = {
                let inner = turn.state.inner.lock().unwrap();
                let obs_a = &inner.test_run_observations[&exec_a];
                let obs_c = &inner.test_run_observations[&exec_c];
                (
                    obs_a.summary.state,
                    obs_a.artifact.as_ref().map(|a| a.run_id.clone()),
                    obs_c.summary.state,
                    obs_c.artifact.as_ref().map(|a| a.run_id.clone()),
                )
            };
            let markers = running_exec_ids(&turn, ITEM);
            let carried_a_open = turn.record(|record| {
                record.engram.carried_checks.iter().any(|c| {
                    c.execution_id.as_deref() == Some(exec_a.as_str()) && c.check.end.is_none()
                })
            });
            if a_state != TestRunState::Running
                || a_artifact.is_some()
                || !markers.contains(&Some(exec_a.clone()))
                || !carried_a_open
                || c_state != TestRunState::Running
                || c_artifact.is_some()
            {
                replay_isolation_failures.push(format!(
                    "10a-completion-only-b-{delivery_order}: a_state={a_state:?} a_artifact={a_artifact:?} markers={markers:?} carried_a_open={carried_a_open} c_state={c_state:?} c_artifact={c_artifact:?}"
                ));
            }

            // Turn A's own late completion must settle ONLY A and leave selected C running.
            send_codex_msg(
                &turn,
                &runtime,
                &pending,
                &json!({
                    "method": "item/completed",
                    "params": {
                        "threadId": THREAD,
                        "turnId": "turn-abc-a",
                        "item": {
                            "type": "commandExecution",
                            "id": ITEM,
                            "cwd": worktree_cwd,
                            "command": FOCUSED_CMD,
                            "status": "completed",
                            "exitCode": 0,
                            "aggregatedOutput": "ok\n",
                        },
                    },
                }),
            );
            wait_for_carried_snapshots(&turn);
            turn.wait_for_snapshots();

            let (a_after_state, c_after_state, c_after_artifact) = {
                let inner = turn.state.inner.lock().unwrap();
                let obs_a = &inner.test_run_observations[&exec_a];
                let obs_c = &inner.test_run_observations[&exec_c];
                (
                    obs_a.summary.state,
                    obs_c.summary.state,
                    obs_c.artifact.as_ref().map(|a| a.run_id.clone()),
                )
            };
            let markers_after_a = running_exec_ids(&turn, ITEM);
            let carried_a_closed = turn.record(|record| {
                record.engram.carried_checks.iter().any(|c| {
                    c.execution_id.as_deref() == Some(exec_a.as_str()) && c.check.end.is_some()
                })
            });
            if a_after_state != TestRunState::Passed
                || markers_after_a.contains(&Some(exec_a.clone()))
                || !carried_a_closed
                || c_after_state != TestRunState::Running
                || c_after_artifact.is_some()
            {
                replay_isolation_failures.push(format!(
                    "10a-own-a-end-{delivery_order}: a_after_state={a_after_state:?} markers_after_a={markers_after_a:?} carried_a_closed={carried_a_closed} c_after_state={c_after_state:?} c_after_artifact={c_after_artifact:?}"
                ));
            }
        }

        // 10a-positive. Real ordinary B (with `item/started`) on the same A/B/C
        //               mixed key in BOTH arrival orders: B's completion settles
        //               ONLY B, a duplicate B terminal does NOT affect A or C,
        //               and A's own completion later settles ONLY A.
        for delivery_order in ["terminal_first_replay", "reply_first_live"] {
            let (turn, worktree) = two_turns(&format!(
                "ordinary-reuse-real-b-positive-mixed-{delivery_order}"
            ));
            turn.finish();
            let worktree_cwd = cwd(&worktree);
            let runtime = shared_runtime(&turn);
            let pending: CodexPendingRequestMap = Arc::new(Mutex::new(HashMap::new()));

            // Turn A: carried open ordinary FOCUSED_CMD on ITEM.
            let (gen_a, _req_a, resp_a_tx, waiter_a_done) = make_start_turn(
                &turn,
                &runtime,
                &pending,
                &worktree_cwd,
                "Turn A carried ordinary (positive B)",
            );
            resp_a_tx
                .send(Ok(json!({ "turn": { "id": "turn-pos-a" } })))
                .expect("send turn A reply");
            recv_within_guard(&waiter_a_done, "turn A reply").expect("turn A waiter");
            send_codex_msg(
                &turn,
                &runtime,
                &pending,
                &json!({
                    "method": "turn/started",
                    "params": { "threadId": THREAD, "turn": { "id": "turn-pos-a" } },
                }),
            );
            send_codex_msg(
                &turn,
                &runtime,
                &pending,
                &json!({
                    "method": "item/started",
                    "params": {
                        "threadId": THREAD,
                        "turnId": "turn-pos-a",
                        "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": FOCUSED_CMD },
                    },
                }),
            );
            turn.wait_for_snapshots();
            let exec_a = find_obs_id_for_gen(&turn, ITEM, gen_a);
            send_codex_msg(
                &turn,
                &runtime,
                &pending,
                &json!({
                    "method": "turn/completed",
                    "params": { "threadId": THREAD, "turn": { "id": "turn-pos-a", "status": "completed" } },
                }),
            );

            // Turn B: REAL ordinary execution on ITEM.
            let (gen_b, _req_b, resp_b_tx, waiter_b_done) = make_start_turn(
                &turn,
                &runtime,
                &pending,
                &worktree_cwd,
                "Turn B real ordinary",
            );
            let b_completed_msg = json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-pos-b",
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": FOCUSED_CMD,
                        "status": "completed",
                        "exitCode": 0,
                        "aggregatedOutput": "ok-b\n",
                    },
                },
            });
            let exec_b = if delivery_order == "reply_first_live" {
                resp_b_tx
                    .send(Ok(json!({ "turn": { "id": "turn-pos-b" } })))
                    .expect("send turn B reply");
                recv_within_guard(&waiter_b_done, "turn B reply").expect("turn B waiter");
                send_codex_msg(
                    &turn,
                    &runtime,
                    &pending,
                    &json!({
                        "method": "turn/started",
                        "params": { "threadId": THREAD, "turn": { "id": "turn-pos-b" } },
                    }),
                );
                send_codex_msg(
                    &turn,
                    &runtime,
                    &pending,
                    &json!({
                        "method": "item/started",
                        "params": {
                            "threadId": THREAD,
                            "turnId": "turn-pos-b",
                            "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": FOCUSED_CMD },
                        },
                    }),
                );
                turn.wait_for_snapshots();
                let exec_b = find_obs_id_for_gen(&turn, ITEM, gen_b);
                send_codex_msg(
                    &turn,
                    &runtime,
                    &pending,
                    &json!({
                        "method": "turn/completed",
                        "params": { "threadId": THREAD, "turn": { "id": "turn-pos-b", "status": "completed" } },
                    }),
                );
                exec_b
            } else {
                send_codex_msg(
                    &turn,
                    &runtime,
                    &pending,
                    &json!({ "method": "turn/started", "params": { "threadId": THREAD, "turn": {} } }),
                );
                send_codex_msg(
                    &turn,
                    &runtime,
                    &pending,
                    &json!({
                        "method": "item/started",
                        "params": {
                            "threadId": THREAD,
                            "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": FOCUSED_CMD },
                        },
                    }),
                );
                turn.wait_for_snapshots();
                let exec_b = find_obs_id_for_gen(&turn, ITEM, gen_b);
                send_codex_msg(&turn, &runtime, &pending, &b_completed_msg);
                send_codex_msg(
                    &turn,
                    &runtime,
                    &pending,
                    &json!({
                        "method": "turn/completed",
                        "params": { "threadId": THREAD, "turn": { "status": "completed" } },
                    }),
                );
                exec_b
            };

            // Turn C: active selected FULL on ITEM.
            let (gen_c, _req_c, resp_c_tx, waiter_c_done) = make_start_turn(
                &turn,
                &runtime,
                &pending,
                &worktree_cwd,
                "Turn C active selected (positive B)",
            );
            resp_c_tx
                .send(Ok(json!({ "turn": { "id": "turn-pos-c" } })))
                .expect("send turn C reply");
            recv_within_guard(&waiter_c_done, "turn C reply").expect("turn C waiter");
            send_codex_msg(
                &turn,
                &runtime,
                &pending,
                &json!({
                    "method": "turn/started",
                    "params": { "threadId": THREAD, "turn": { "id": "turn-pos-c" } },
                }),
            );
            send_codex_msg(
                &turn,
                &runtime,
                &pending,
                &json!({
                    "method": "item/started",
                    "params": {
                        "threadId": THREAD,
                        "turnId": "turn-pos-c",
                        "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": SELECTED_FULL_CMD },
                    },
                }),
            );
            turn.wait_for_snapshots();
            let exec_c = find_obs_id_for_gen(&turn, ITEM, gen_c);

            if delivery_order == "terminal_first_replay" {
                resp_b_tx
                    .send(Ok(json!({ "turn": { "id": "turn-pos-b" } })))
                    .expect("send turn B reply");
                recv_within_guard(&waiter_b_done, "turn B reply").expect("turn B waiter");
            } else {
                send_codex_msg(&turn, &runtime, &pending, &b_completed_msg);
            }
            wait_for_carried_snapshots(&turn);
            turn.wait_for_snapshots();

            // B must settle Passed; A and C must remain Running with A's marker intact.
            let (a_state, b_state, c_state) = {
                let inner = turn.state.inner.lock().unwrap();
                (
                    inner.test_run_observations[&exec_a].summary.state,
                    inner.test_run_observations[&exec_b].summary.state,
                    inner.test_run_observations[&exec_c].summary.state,
                )
            };
            let markers = running_exec_ids(&turn, ITEM);
            let carried_a_open = turn.record(|record| {
                record.engram.carried_checks.iter().any(|c| {
                    c.execution_id.as_deref() == Some(exec_a.as_str()) && c.check.end.is_none()
                })
            });
            if a_state != TestRunState::Running
                || b_state != TestRunState::Passed
                || c_state != TestRunState::Running
                || !markers.contains(&Some(exec_a.clone()))
                || markers.contains(&Some(exec_b.clone()))
                || !carried_a_open
            {
                replay_isolation_failures.push(format!(
                    "10a-positive-b-{delivery_order}: a={a_state:?} b={b_state:?} c={c_state:?} markers={markers:?} carried_a_open={carried_a_open}"
                ));
            }

            // Duplicate B terminal must NOT affect A, B, or C.
            send_codex_msg(
                &turn,
                &runtime,
                &pending,
                &json!({
                    "method": "item/completed",
                    "params": {
                        "threadId": THREAD,
                        "turnId": "turn-pos-b",
                        "item": {
                            "type": "commandExecution",
                            "id": ITEM,
                            "cwd": worktree_cwd,
                            "command": FOCUSED_CMD,
                            "status": "completed",
                            "exitCode": 1,
                            "aggregatedOutput": "dup-b\n",
                        },
                    },
                }),
            );
            wait_for_carried_snapshots(&turn);
            turn.wait_for_snapshots();

            let (a_dup, b_dup, c_dup) = {
                let inner = turn.state.inner.lock().unwrap();
                (
                    inner.test_run_observations[&exec_a].summary.state,
                    inner.test_run_observations[&exec_b].summary.state,
                    inner.test_run_observations[&exec_c].summary.state,
                )
            };
            let markers_dup = running_exec_ids(&turn, ITEM);
            let carried_a_open_dup = turn.record(|record| {
                record.engram.carried_checks.iter().any(|c| {
                    c.execution_id.as_deref() == Some(exec_a.as_str()) && c.check.end.is_none()
                })
            });
            if a_dup != TestRunState::Running
                || b_dup != TestRunState::Passed
                || c_dup != TestRunState::Running
                || !markers_dup.contains(&Some(exec_a.clone()))
                || !carried_a_open_dup
            {
                replay_isolation_failures.push(format!(
                    "10a-positive-b-dup-{delivery_order}: a={a_dup:?} b={b_dup:?} c={c_dup:?} markers={markers_dup:?} carried_a_open={carried_a_open_dup}"
                ));
            }

            // A's own completion must settle ONLY A, leaving B Passed and C Running.
            send_codex_msg(
                &turn,
                &runtime,
                &pending,
                &json!({
                    "method": "item/completed",
                    "params": {
                        "threadId": THREAD,
                        "turnId": "turn-pos-a",
                        "item": {
                            "type": "commandExecution",
                            "id": ITEM,
                            "cwd": worktree_cwd,
                            "command": FOCUSED_CMD,
                            "status": "completed",
                            "exitCode": 0,
                            "aggregatedOutput": "ok-a\n",
                        },
                    },
                }),
            );
            wait_for_carried_snapshots(&turn);
            turn.wait_for_snapshots();

            let (a_end, b_end, c_end) = {
                let inner = turn.state.inner.lock().unwrap();
                (
                    inner.test_run_observations[&exec_a].summary.state,
                    inner.test_run_observations[&exec_b].summary.state,
                    inner.test_run_observations[&exec_c].summary.state,
                )
            };
            let markers_end = running_exec_ids(&turn, ITEM);
            let carried_a_closed = turn.record(|record| {
                record.engram.carried_checks.iter().any(|c| {
                    c.execution_id.as_deref() == Some(exec_a.as_str()) && c.check.end.is_some()
                })
            });
            if a_end != TestRunState::Passed
                || b_end != TestRunState::Passed
                || c_end != TestRunState::Running
                || markers_end.contains(&Some(exec_a.clone()))
                || !carried_a_closed
            {
                replay_isolation_failures.push(format!(
                    "10a-positive-a-end-{delivery_order}: a={a_end:?} b={b_end:?} c={c_end:?} markers={markers_end:?} carried_a_closed={carried_a_closed}"
                ));
            }
        }

        // 10b. Open replay with a tagged selected `item/started` queued BEHIND
        //      an earlier >256 KiB ordinary terminal in the same pending queue:
        //      matching native tag must enforce the >256 KiB mixed-key limit
        //      before dispatching the first terminal; a foreign tag must NOT
        //      suppress valid >256 KiB pure-ordinary evidence.
        for (tag_label, selected_tag, expect_suppressed) in [
            ("matching_tag", "turn-fifo-sel-1", true),
            ("foreign_tag", "turn-fifo-foreign", false),
        ] {
            let (turn, worktree) =
                two_turns(&format!("ordinary-reuse-open-queued-sel-{tag_label}"));
            turn.finish();
            let worktree_cwd = cwd(&worktree);
            let runtime = shared_runtime(&turn);
            let pending: CodexPendingRequestMap = Arc::new(Mutex::new(HashMap::new()));

            // Turn 0 settles an ordinary check on ITEM so Turn 1 is a reused key.
            let (_gen_0, _req_0, resp_0_tx, waiter_0_done) =
                make_start_turn(&turn, &runtime, &pending, &worktree_cwd, "Turn 0 ordinary");
            resp_0_tx
                .send(Ok(json!({ "turn": { "id": "turn-fifo-0" } })))
                .expect("send turn 0 reply");
            recv_within_guard(&waiter_0_done, "turn 0 reply").expect("turn 0 waiter");
            send_codex_msg(
                &turn,
                &runtime,
                &pending,
                &json!({
                    "method": "turn/started",
                    "params": { "threadId": THREAD, "turn": { "id": "turn-fifo-0" } },
                }),
            );
            send_codex_msg(
                &turn,
                &runtime,
                &pending,
                &json!({
                    "method": "item/started",
                    "params": {
                        "threadId": THREAD,
                        "turnId": "turn-fifo-0",
                        "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": FOCUSED_CMD },
                    },
                }),
            );
            turn.wait_for_snapshots();
            send_codex_msg(
                &turn,
                &runtime,
                &pending,
                &json!({
                    "method": "item/completed",
                    "params": {
                        "threadId": THREAD,
                        "turnId": "turn-fifo-0",
                        "item": {
                            "type": "commandExecution",
                            "id": ITEM,
                            "cwd": worktree_cwd,
                            "command": FOCUSED_CMD,
                            "status": "completed",
                            "exitCode": 0,
                            "aggregatedOutput": "ok\n",
                        },
                    },
                }),
            );
            send_codex_msg(
                &turn,
                &runtime,
                &pending,
                &json!({
                    "method": "turn/completed",
                    "params": { "threadId": THREAD, "turn": { "id": "turn-fifo-0", "status": "completed" } },
                }),
            );

            // Turn 1 starts without confirmed turnId, runs ordinary FOCUSED_CMD,
            // queues >256 KiB terminal FIRST, then queues tagged selected
            // item/started SECOND in the same pending queue.
            let (gen_1, _req_1, resp_1_tx, waiter_1_done) = make_start_turn(
                &turn,
                &runtime,
                &pending,
                &worktree_cwd,
                "Turn 1 open queued selected",
            );
            send_codex_msg(
                &turn,
                &runtime,
                &pending,
                &json!({ "method": "turn/started", "params": { "threadId": THREAD, "turn": {} } }),
            );
            send_codex_msg(
                &turn,
                &runtime,
                &pending,
                &json!({
                    "method": "item/started",
                    "params": {
                        "threadId": THREAD,
                        "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": FOCUSED_CMD },
                    },
                }),
            );
            turn.wait_for_snapshots();
            let exec_1 = find_obs_id_for_gen(&turn, ITEM, gen_1);
            let run_1 = "test-94aa1111-2222-4333-8444-aaaaaaaaaaaa";
            let dir_1 = write_passed_ordinary_focused_run(
                &worktree,
                &turn.session_id,
                run_1,
                "cargo",
                &["test", "--lib"],
                "cargo-libtest",
            );
            let large_1 = format!(
                "RUN {}\n{}\nPASS {run_1} exit=0\nresults: {}\nfocused: passed exit=0 log={}\n",
                dir_1.display(),
                "f".repeat(CHUNK_LIMIT + 64),
                dir_1.join("results.json").display(),
                dir_1.join("focused.log").display(),
            );
            send_codex_msg(
                &turn,
                &runtime,
                &pending,
                &json!({
                    "method": "item/completed",
                    "params": {
                        "threadId": THREAD,
                        "turnId": "turn-fifo-sel-1",
                        "item": {
                            "type": "commandExecution",
                            "id": ITEM,
                            "cwd": worktree_cwd,
                            "command": FOCUSED_CMD,
                            "status": "completed",
                            "exitCode": 0,
                            "aggregatedOutput": large_1,
                        },
                    },
                }),
            );
            send_codex_msg(
                &turn,
                &runtime,
                &pending,
                &json!({
                    "method": "item/started",
                    "params": {
                        "threadId": THREAD,
                        "turnId": selected_tag,
                        "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": SELECTED_FULL_CMD },
                    },
                }),
            );

            resp_1_tx
                .send(Ok(json!({ "turn": { "id": "turn-fifo-sel-1" } })))
                .expect("send turn 1 reply");
            recv_within_guard(&waiter_1_done, "turn 1 reply").expect("turn 1 waiter");
            turn.wait_for_snapshots();

            let (obs_1_state, obs_1_artifact) = {
                let inner = turn.state.inner.lock().unwrap();
                let obs_1 = &inner.test_run_observations[&exec_1];
                (
                    obs_1.summary.state,
                    obs_1.artifact.as_ref().map(|a| a.run_id.clone()),
                )
            };
            let check_end = turn.record(|record| {
                record
                    .engram
                    .active_turn_checks
                    .iter()
                    .rev()
                    .find(|c| c.key == ITEM && c.command.normalized == FOCUSED_CMD)
                    .and_then(|c| c.end.as_ref())
                    .map(|end| (end.exit, end.showed_passing_tests))
            });
            if expect_suppressed {
                if obs_1_artifact.is_some() || check_end.is_some_and(|(_, passed)| passed) {
                    replay_isolation_failures.push(format!(
                        "10b-{tag_label}: expected suppressed, got state={obs_1_state:?} artifact={obs_1_artifact:?} check_end={check_end:?}"
                    ));
                }
            } else if obs_1_state != TestRunState::Passed
                || obs_1_artifact.as_deref() != Some(run_1)
                || check_end != Some((EngramCommandExit::Code(0), true))
            {
                replay_isolation_failures.push(format!(
                    "10b-{tag_label}: expected valid pass+artifact, got state={obs_1_state:?} artifact={obs_1_artifact:?} check_end={check_end:?}"
                ));
            }
        }

        // 10c. Retired-table overflow on selected item X must NOT apply the
        //      >256 KiB mixed-key limit to an unrelated pure-ordinary item Y
        //      in the same generation while the overflow key set is complete;
        //      duplicate X consumes no slot, X itself still suppresses, a
        //      second distinct selected Z saturates the set (preserving X and
        //      conservatively suppressing uncertain Y2 in that generation), and
        //      saturation never leaks onto an independent generation.
        {
            const ITEM_FILL: &str = "call-overflow-fill";
            const ITEM_X: &str = "call-overflow-selected-x";
            const ITEM_Z: &str = "call-overflow-selected-z";
            const ITEM_Y: &str = "call-overflow-ordinary-y";
            const ITEM_Y2: &str = "call-overflow-ordinary-y2";

            let (turn, worktree) = two_turns("ordinary-reuse-retired-selected-overflow-xy");
            turn.finish();
            let worktree_cwd = cwd(&worktree);
            let runtime = shared_runtime(&turn);
            let pending: CodexPendingRequestMap = Arc::new(Mutex::new(HashMap::new()));

            // Turn 0: settle pure-ordinary FOCUSED_CMD on ITEM_Y and ITEM_Y2
            // so both are reused across turns purely by ordinary checks.
            let (_gen_0, _req_0, resp_0_tx, waiter_0_done) = make_start_turn(
                &turn,
                &runtime,
                &pending,
                &worktree_cwd,
                "Turn 0 pure ordinary on Y and Y2",
            );
            resp_0_tx
                .send(Ok(json!({ "turn": { "id": "turn-xy-0" } })))
                .expect("send turn 0 reply");
            recv_within_guard(&waiter_0_done, "turn 0 reply").expect("turn 0 waiter");
            send_codex_msg(
                &turn,
                &runtime,
                &pending,
                &json!({
                    "method": "turn/started",
                    "params": { "threadId": THREAD, "turn": { "id": "turn-xy-0" } },
                }),
            );
            for item_id in [ITEM_Y, ITEM_Y2] {
                send_codex_msg(
                    &turn,
                    &runtime,
                    &pending,
                    &json!({
                        "method": "item/started",
                        "params": {
                            "threadId": THREAD,
                            "turnId": "turn-xy-0",
                            "item": { "type": "commandExecution", "id": item_id, "cwd": worktree_cwd, "command": FOCUSED_CMD },
                        },
                    }),
                );
                turn.wait_for_snapshots();
                send_codex_msg(
                    &turn,
                    &runtime,
                    &pending,
                    &json!({
                        "method": "item/completed",
                        "params": {
                            "threadId": THREAD,
                            "turnId": "turn-xy-0",
                            "item": {
                                "type": "commandExecution",
                                "id": item_id,
                                "cwd": worktree_cwd,
                                "command": FOCUSED_CMD,
                                "status": "completed",
                                "exitCode": 0,
                                "aggregatedOutput": "ok\n",
                            },
                        },
                    }),
                );
            }
            send_codex_msg(
                &turn,
                &runtime,
                &pending,
                &json!({
                    "method": "turn/completed",
                    "params": { "threadId": THREAD, "turn": { "id": "turn-xy-0", "status": "completed" } },
                }),
            );

            // Turn 1: cap retired table at 1 entry and overflow key set at 1,
            // fill retired with ITEM_FILL, overflow it with selected ITEM_X
            // (and a duplicate ITEM_X), and queue a >256 KiB ordinary terminal
            // on unrelated pure-ordinary ITEM_Y before Turn 1 reply.
            let (gen_1, _req_1, resp_1_tx, waiter_1_done) = make_start_turn(
                &turn,
                &runtime,
                &pending,
                &worktree_cwd,
                "Turn 1 overflow X then replay Y",
            );
            {
                let mut sessions = runtime.sessions.lock().unwrap();
                let shared = sessions.get_mut(&turn.session_id).unwrap();
                shared.launch_calls.set_retired_limit_for_test(1);
                shared
                    .launch_calls
                    .set_retired_selected_overflow_key_limit_for_test(1);
            }
            send_codex_msg(
                &turn,
                &runtime,
                &pending,
                &json!({ "method": "turn/started", "params": { "threadId": THREAD, "turn": {} } }),
            );
            // Fill the 1-slot retired table with ordinary ITEM_FILL.
            send_codex_msg(
                &turn,
                &runtime,
                &pending,
                &json!({
                    "method": "item/started",
                    "params": {
                        "threadId": THREAD,
                        "item": { "type": "commandExecution", "id": ITEM_FILL, "cwd": worktree_cwd, "command": SIZE_TEST },
                    },
                }),
            );
            send_codex_msg(
                &turn,
                &runtime,
                &pending,
                &json!({
                    "method": "item/completed",
                    "params": {
                        "threadId": THREAD,
                        "item": {
                            "type": "commandExecution",
                            "id": ITEM_FILL,
                            "cwd": worktree_cwd,
                            "command": SIZE_TEST,
                            "status": "completed",
                            "exitCode": 0,
                            "aggregatedOutput": "ok\n",
                        },
                    },
                }),
            );
            // Start & retire selected ITEM_X -> overflows retired table, does
            // NOT saturate the overflow key set; duplicate ITEM_X consumes no slot.
            for _ in 0..2 {
                send_codex_msg(
                    &turn,
                    &runtime,
                    &pending,
                    &json!({
                        "method": "item/started",
                        "params": {
                            "threadId": THREAD,
                            "item": { "type": "commandExecution", "id": ITEM_X, "cwd": worktree_cwd, "command": SELECTED_FULL_CMD },
                        },
                    }),
                );
                send_codex_msg(
                    &turn,
                    &runtime,
                    &pending,
                    &json!({
                        "method": "item/completed",
                        "params": {
                            "threadId": THREAD,
                            "item": {
                                "type": "commandExecution",
                                "id": ITEM_X,
                                "cwd": worktree_cwd,
                                "command": SELECTED_FULL_CMD,
                                "status": "completed",
                                "exitCode": 0,
                                "aggregatedOutput": "ok\n",
                            },
                        },
                    }),
                );
            }
            {
                let sessions = runtime.sessions.lock().unwrap();
                let shared = sessions.get(&turn.session_id).unwrap();
                assert_eq!(
                    shared
                        .launch_calls
                        .retired_selected_overflow_state_for_test(gen_1),
                    (true, 1, false),
                    "first selected overflow X (and duplicate X) must keep stale veto active without saturating key set"
                );
                assert!(
                    shared
                        .launch_calls
                        .key_saw_selected_call(ITEM_X, Some(gen_1)),
                    "overflowed selected key X must still suppress >256 KiB"
                );
                assert!(
                    !shared
                        .launch_calls
                        .key_saw_selected_call(ITEM_Y, Some(gen_1)),
                    "complete overflow key set for X must not mark unrelated pure-ordinary Y as mixed"
                );
            }
            // Start pure-ordinary ITEM_Y and queue its >256 KiB terminal.
            send_codex_msg(
                &turn,
                &runtime,
                &pending,
                &json!({
                    "method": "item/started",
                    "params": {
                        "threadId": THREAD,
                        "item": { "type": "commandExecution", "id": ITEM_Y, "cwd": worktree_cwd, "command": FOCUSED_CMD },
                    },
                }),
            );
            turn.wait_for_snapshots();
            let exec_y = find_obs_id_for_gen(&turn, ITEM_Y, gen_1);
            let run_y = "test-95aa1111-2222-4333-8444-aaaaaaaaaaaa";
            let dir_y = write_passed_ordinary_focused_run(
                &worktree,
                &turn.session_id,
                run_y,
                "cargo",
                &["test", "--lib"],
                "cargo-libtest",
            );
            let large_y = format!(
                "RUN {}\n{}\nPASS {run_y} exit=0\nresults: {}\nfocused: passed exit=0 log={}\n",
                dir_y.display(),
                "y".repeat(CHUNK_LIMIT + 64),
                dir_y.join("results.json").display(),
                dir_y.join("focused.log").display(),
            );
            send_codex_msg(
                &turn,
                &runtime,
                &pending,
                &json!({
                    "method": "item/completed",
                    "params": {
                        "threadId": THREAD,
                        "turnId": "turn-xy-1",
                        "item": {
                            "type": "commandExecution",
                            "id": ITEM_Y,
                            "cwd": worktree_cwd,
                            "command": FOCUSED_CMD,
                            "status": "completed",
                            "exitCode": 0,
                            "aggregatedOutput": large_y,
                        },
                    },
                }),
            );
            resp_1_tx
                .send(Ok(json!({ "turn": { "id": "turn-xy-1" } })))
                .expect("send turn 1 reply");
            recv_within_guard(&waiter_1_done, "turn 1 reply").expect("turn 1 waiter");
            turn.wait_for_snapshots();

            let (y_state, y_artifact) = {
                let inner = turn.state.inner.lock().unwrap();
                let obs_y = &inner.test_run_observations[&exec_y];
                (
                    obs_y.summary.state,
                    obs_y.artifact.as_ref().map(|a| a.run_id.clone()),
                )
            };
            let y_check_end = turn.record(|record| {
                record
                    .engram
                    .active_turn_checks
                    .iter()
                    .rev()
                    .find(|c| c.key == ITEM_Y && c.command.normalized == FOCUSED_CMD)
                    .and_then(|c| c.end.as_ref())
                    .map(|end| (end.exit, end.showed_passing_tests))
            });
            if y_state != TestRunState::Passed
                || y_artifact.as_deref() != Some(run_y)
                || y_check_end != Some((EngramCommandExit::Code(0), true))
            {
                replay_isolation_failures.push(format!(
                    "10c-retired-overflow-xy: unrelated Y lost valid >256 KiB evidence: y_state={y_state:?} y_artifact={y_artifact:?} y_check_end={y_check_end:?}"
                ));
            }
            send_codex_msg(
                &turn,
                &runtime,
                &pending,
                &json!({
                    "method": "turn/completed",
                    "params": { "threadId": THREAD, "turn": { "id": "turn-xy-1", "status": "completed" } },
                }),
            );

            // Turn 2: saturate the 1-slot overflow key set with distinct
            // selected ITEM_X and ITEM_Z in gen_2 -> X stays retained (not
            // evicted), saturation conservatively enforces >256 KiB limit on
            // uncertain ITEM_Y2 in gen_2, and does NOT spill onto gen_2 + 1.
            let (gen_2, _req_2, resp_2_tx, waiter_2_done) = make_start_turn(
                &turn,
                &runtime,
                &pending,
                &worktree_cwd,
                "Turn 2 saturated overflow suppresses uncertain Y2",
            );
            {
                let mut sessions = runtime.sessions.lock().unwrap();
                let shared = sessions.get_mut(&turn.session_id).unwrap();
                shared.launch_calls.set_retired_limit_for_test(1);
                shared
                    .launch_calls
                    .set_retired_selected_overflow_key_limit_for_test(1);
            }
            send_codex_msg(
                &turn,
                &runtime,
                &pending,
                &json!({ "method": "turn/started", "params": { "threadId": THREAD, "turn": {} } }),
            );
            // Queue ITEM_Y2 >256 KiB terminal while still pure ordinary on Y2,
            // then fill retired + overflow selected X and distinct selected Z
            // before Turn 2 reply so saturation occurs before replay.
            send_codex_msg(
                &turn,
                &runtime,
                &pending,
                &json!({
                    "method": "item/started",
                    "params": {
                        "threadId": THREAD,
                        "item": { "type": "commandExecution", "id": ITEM_Y2, "cwd": worktree_cwd, "command": FOCUSED_CMD },
                    },
                }),
            );
            turn.wait_for_snapshots();
            let exec_y2 = find_obs_id_for_gen(&turn, ITEM_Y2, gen_2);
            let run_y2 = "test-95bb1111-2222-4333-8444-bbbbbbbbbbbb";
            let dir_y2 = write_passed_ordinary_focused_run(
                &worktree,
                &turn.session_id,
                run_y2,
                "cargo",
                &["test", "--lib"],
                "cargo-libtest",
            );
            let large_y2 = format!(
                "RUN {}\n{}\nPASS {run_y2} exit=0\nresults: {}\nfocused: passed exit=0 log={}\n",
                dir_y2.display(),
                "z".repeat(CHUNK_LIMIT + 64),
                dir_y2.join("results.json").display(),
                dir_y2.join("focused.log").display(),
            );
            send_codex_msg(
                &turn,
                &runtime,
                &pending,
                &json!({
                    "method": "item/completed",
                    "params": {
                        "threadId": THREAD,
                        "turnId": "turn-xy-2",
                        "item": {
                            "type": "commandExecution",
                            "id": ITEM_Y2,
                            "cwd": worktree_cwd,
                            "command": FOCUSED_CMD,
                            "status": "completed",
                            "exitCode": 0,
                            "aggregatedOutput": large_y2,
                        },
                    },
                }),
            );
            const ITEM_FILL_2: &str = "call-overflow-fill-2";
            const ITEM_X_2: &str = "call-overflow-selected-x-2";
            for (item_id, cmd) in [
                (ITEM_FILL_2, SIZE_TEST),
                (ITEM_X_2, SELECTED_FULL_CMD),
                (ITEM_Z, SELECTED_FULL_CMD),
            ] {
                send_codex_msg(
                    &turn,
                    &runtime,
                    &pending,
                    &json!({
                        "method": "item/started",
                        "params": {
                            "threadId": THREAD,
                            "item": { "type": "commandExecution", "id": item_id, "cwd": worktree_cwd, "command": cmd },
                        },
                    }),
                );
                send_codex_msg(
                    &turn,
                    &runtime,
                    &pending,
                    &json!({
                        "method": "item/completed",
                        "params": {
                            "threadId": THREAD,
                            "item": {
                                "type": "commandExecution",
                                "id": item_id,
                                "cwd": worktree_cwd,
                                "command": cmd,
                                "status": "completed",
                                "exitCode": 0,
                                "aggregatedOutput": "ok\n",
                            },
                        },
                    }),
                );
            }
            {
                let sessions = runtime.sessions.lock().unwrap();
                let shared = sessions.get(&turn.session_id).unwrap();
                assert_eq!(
                    shared
                        .launch_calls
                        .retired_selected_overflow_state_for_test(gen_2),
                    (true, 1, true),
                    "second distinct selected overflow Z must saturate at bounded key limit 1"
                );
                assert!(
                    shared
                        .launch_calls
                        .key_saw_selected_call(ITEM_Y2, Some(gen_2)),
                    "saturated generation must conservatively enforce >256 KiB limit on uncertain Y2"
                );
            }
            resp_2_tx
                .send(Ok(json!({ "turn": { "id": "turn-xy-2" } })))
                .expect("send turn 2 reply");
            recv_within_guard(&waiter_2_done, "turn 2 reply").expect("turn 2 waiter");
            turn.wait_for_snapshots();

            let y2_artifact = {
                let inner = turn.state.inner.lock().unwrap();
                inner.test_run_observations[&exec_y2]
                    .artifact
                    .as_ref()
                    .map(|a| a.run_id.clone())
            };
            let y2_check_end = turn.record(|record| {
                record
                    .engram
                    .active_turn_checks
                    .iter()
                    .rev()
                    .find(|c| c.key == ITEM_Y2 && c.command.normalized == FOCUSED_CMD)
                    .and_then(|c| c.end.as_ref())
                    .map(|end| (end.exit, end.showed_passing_tests))
            });
            if y2_artifact.is_some() || y2_check_end.is_some_and(|(_, passed)| passed) {
                replay_isolation_failures.push(format!(
                    "10c-saturated-y2: expected conservative suppression on saturated gen_2, got artifact={y2_artifact:?} check_end={y2_check_end:?}"
                ));
            }

            // Close Turn 2 and drive a real Turn 3 (no selected overflow) to
            // prove gen_2 saturation does not leak into an independent turn.
            send_codex_msg(
                &turn,
                &runtime,
                &pending,
                &json!({
                    "method": "turn/completed",
                    "params": { "threadId": THREAD, "turn": { "id": "turn-xy-2", "status": "completed" } },
                }),
            );
            const ITEM_Y3: &str = "call-overflow-ordinary-y-3";
            let (gen_3, _req_3, resp_3_tx, waiter_3_done) = make_start_turn(
                &turn,
                &runtime,
                &pending,
                &worktree_cwd,
                "Turn 3 independent generation after saturated gen_2",
            );
            send_codex_msg(
                &turn,
                &runtime,
                &pending,
                &json!({ "method": "turn/started", "params": { "threadId": THREAD, "turn": {} } }),
            );
            send_codex_msg(
                &turn,
                &runtime,
                &pending,
                &json!({
                    "method": "item/started",
                    "params": {
                        "threadId": THREAD,
                        "item": { "type": "commandExecution", "id": ITEM_Y3, "cwd": worktree_cwd, "command": FOCUSED_CMD },
                    },
                }),
            );
            turn.wait_for_snapshots();
            let exec_y3 = find_obs_id_for_gen(&turn, ITEM_Y3, gen_3);
            let run_y3 = "test-93dd3333-4444-4555-8666-dddddddddddd";
            let dir_y3 = write_passed_ordinary_focused_run(
                &worktree,
                &turn.session_id,
                run_y3,
                "cargo",
                &["test", "--lib"],
                "cargo-libtest",
            );
            let large_y3 = format!(
                "RUN {}\n{}\nPASS {run_y3} exit=0\nresults: {}\nfocused: passed exit=0 log={}\n",
                dir_y3.display(),
                "z".repeat(CHUNK_LIMIT + 64),
                dir_y3.join("results.json").display(),
                dir_y3.join("focused.log").display(),
            );
            send_codex_msg(
                &turn,
                &runtime,
                &pending,
                &json!({
                    "method": "item/completed",
                    "params": {
                        "threadId": THREAD,
                        "item": {
                            "type": "commandExecution",
                            "id": ITEM_Y3,
                            "cwd": worktree_cwd,
                            "command": FOCUSED_CMD,
                            "status": "completed",
                            "exitCode": 0,
                            "aggregatedOutput": large_y3,
                        },
                    },
                }),
            );
            {
                let sessions = runtime.sessions.lock().unwrap();
                let shared = sessions.get(&turn.session_id).unwrap();
                assert_eq!(
                    shared
                        .launch_calls
                        .retired_selected_overflow_state_for_test(gen_3),
                    (false, 0, false),
                    "independent Turn 3 must not inherit gen_2 saturation"
                );
            }
            resp_3_tx
                .send(Ok(json!({ "turn": { "id": "turn-xy-3" } })))
                .expect("send turn 3 reply");
            recv_within_guard(&waiter_3_done, "turn 3 reply").expect("turn 3 waiter");
            turn.wait_for_snapshots();

            let y3_artifact = {
                let inner = turn.state.inner.lock().unwrap();
                inner.test_run_observations[&exec_y3]
                    .artifact
                    .as_ref()
                    .map(|a| a.run_id.clone())
            };
            let y3_check_end = turn.record(|record| {
                record
                    .engram
                    .active_turn_checks
                    .iter()
                    .rev()
                    .find(|c| c.key == ITEM_Y3 && c.command.normalized == FOCUSED_CMD)
                    .and_then(|c| c.end.as_ref())
                    .map(|end| (end.exit, end.showed_passing_tests))
            });
            if y3_artifact.as_deref() != Some(run_y3)
                || y3_check_end != Some((EngramCommandExit::Code(0), true))
            {
                replay_isolation_failures.push(format!(
                    "10c-turn3-non-leak: expected artifact={run_y3} and passed check, got artifact={y3_artifact:?} check_end={y3_check_end:?}"
                ));
            }
        }

        // 10d. Mixed key with carried ordinary A (known native turn ID) and
        //      active selected C: an explicit foreign older turnId absent from
        //      the turn-ID cache (evicted/unknown) must NOT downgrade to
        //      Untagged / NoLocator -> ByCommand and settle A; A's own later
        //      completion must settle A once while leaving C running.
        {
            let (turn, worktree) = two_turns("ordinary-reuse-mixed-unknown-tag-cache-miss");
            turn.finish();
            let worktree_cwd = cwd(&worktree);
            let runtime = shared_runtime(&turn);
            let pending: CodexPendingRequestMap = Arc::new(Mutex::new(HashMap::new()));

            // Turn A: confirmed ordinary FOCUSED_CMD on ITEM, carried open.
            let (gen_a, _req_a, resp_a_tx, waiter_a_done) = make_start_turn(
                &turn,
                &runtime,
                &pending,
                &worktree_cwd,
                "Turn A carried ordinary (H1)",
            );
            resp_a_tx
                .send(Ok(json!({ "turn": { "id": "turn-h1-a" } })))
                .expect("send turn A reply");
            recv_within_guard(&waiter_a_done, "turn A reply").expect("turn A waiter");
            send_codex_msg(
                &turn,
                &runtime,
                &pending,
                &json!({
                    "method": "turn/started",
                    "params": { "threadId": THREAD, "turn": { "id": "turn-h1-a" } },
                }),
            );
            send_codex_msg(
                &turn,
                &runtime,
                &pending,
                &json!({
                    "method": "item/started",
                    "params": {
                        "threadId": THREAD,
                        "turnId": "turn-h1-a",
                        "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": FOCUSED_CMD },
                    },
                }),
            );
            turn.wait_for_snapshots();
            let exec_a = find_obs_id_for_gen(&turn, ITEM, gen_a);
            send_codex_msg(
                &turn,
                &runtime,
                &pending,
                &json!({
                    "method": "turn/completed",
                    "params": { "threadId": THREAD, "turn": { "id": "turn-h1-a", "status": "completed" } },
                }),
            );

            // Turn C: active selected FULL on the same ITEM.
            let (gen_c, _req_c, resp_c_tx, waiter_c_done) = make_start_turn(
                &turn,
                &runtime,
                &pending,
                &worktree_cwd,
                "Turn C active selected (H1)",
            );
            resp_c_tx
                .send(Ok(json!({ "turn": { "id": "turn-h1-c" } })))
                .expect("send turn C reply");
            recv_within_guard(&waiter_c_done, "turn C reply").expect("turn C waiter");
            send_codex_msg(
                &turn,
                &runtime,
                &pending,
                &json!({
                    "method": "turn/started",
                    "params": { "threadId": THREAD, "turn": { "id": "turn-h1-c" } },
                }),
            );
            send_codex_msg(
                &turn,
                &runtime,
                &pending,
                &json!({
                    "method": "item/started",
                    "params": {
                        "threadId": THREAD,
                        "turnId": "turn-h1-c",
                        "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": SELECTED_FULL_CMD },
                    },
                }),
            );
            turn.wait_for_snapshots();
            let exec_c = find_obs_id_for_gen(&turn, ITEM, gen_c);

            // Deliver locatorless ordinary terminal naming an older foreign turn
            // ID absent from `codex_turn_generations` (cache miss / evicted).
            send_codex_msg(
                &turn,
                &runtime,
                &pending,
                &json!({
                    "method": "item/completed",
                    "params": {
                        "threadId": THREAD,
                        "turnId": "turn-h1-evicted-b",
                        "item": {
                            "type": "commandExecution",
                            "id": ITEM,
                            "cwd": worktree_cwd,
                            "command": FOCUSED_CMD,
                            "status": "completed",
                            "exitCode": 1,
                            "aggregatedOutput": "foreign-b-failed\n",
                        },
                    },
                }),
            );
            wait_for_carried_snapshots(&turn);
            turn.wait_for_snapshots();

            let (a_state, a_artifact, c_state) = {
                let inner = turn.state.inner.lock().unwrap();
                let obs_a = &inner.test_run_observations[&exec_a];
                (
                    obs_a.summary.state,
                    obs_a.artifact.as_ref().map(|a| a.run_id.clone()),
                    inner.test_run_observations[&exec_c].summary.state,
                )
            };
            let markers = running_exec_ids(&turn, ITEM);
            let carried_a_open = turn.record(|record| {
                record.engram.carried_checks.iter().any(|c| {
                    c.execution_id.as_deref() == Some(exec_a.as_str()) && c.check.end.is_none()
                })
            });
            if a_state != TestRunState::Running
                || a_artifact.is_some()
                || !markers.contains(&Some(exec_a.clone()))
                || !carried_a_open
                || c_state != TestRunState::Running
            {
                replay_isolation_failures.push(format!(
                    "10d-mixed-unknown-tag-cache-miss: a={a_state:?} a_artifact={a_artifact:?} markers={markers:?} carried_a_open={carried_a_open} c={c_state:?}"
                ));
            }

            // A's own later completion settles ONLY A once while C stays Running.
            send_codex_msg(
                &turn,
                &runtime,
                &pending,
                &json!({
                    "method": "item/completed",
                    "params": {
                        "threadId": THREAD,
                        "turnId": "turn-h1-a",
                        "item": {
                            "type": "commandExecution",
                            "id": ITEM,
                            "cwd": worktree_cwd,
                            "command": FOCUSED_CMD,
                            "status": "completed",
                            "exitCode": 0,
                            "aggregatedOutput": "ok-a\n",
                        },
                    },
                }),
            );
            wait_for_carried_snapshots(&turn);
            turn.wait_for_snapshots();

            let (a_end, c_end) = {
                let inner = turn.state.inner.lock().unwrap();
                (
                    inner.test_run_observations[&exec_a].summary.state,
                    inner.test_run_observations[&exec_c].summary.state,
                )
            };
            let markers_end = running_exec_ids(&turn, ITEM);
            let carried_a_closed = turn.record(|record| {
                record.engram.carried_checks.iter().any(|c| {
                    c.execution_id.as_deref() == Some(exec_a.as_str()) && c.check.end.is_some()
                })
            });
            if a_end != TestRunState::Passed
                || c_end != TestRunState::Running
                || markers_end.contains(&Some(exec_a.clone()))
                || !carried_a_closed
            {
                replay_isolation_failures.push(format!(
                    "10d-mixed-unknown-tag-own-a-end: a_end={a_end:?} c_end={c_end:?} markers_end={markers_end:?} carried_a_closed={carried_a_closed}"
                ));
            }
        }

        // 10e. Confirmed active ordinary B with NO item/started and NO RUN
        //      locator delivering a same-item/same-command/same-cwd
        //      completion-only terminal must NOT settle sole open earlier A;
        //      a distinct completion-only command card (`echo ok`) on B still
        //      renders without touching A or awarding test credit, and A's own
        //      later completion settles A once.
        {
            let (turn, worktree) = two_turns("ordinary-reuse-confirmed-active-completion-only-b");
            turn.finish();
            let worktree_cwd = cwd(&worktree);
            let runtime = shared_runtime(&turn);
            let pending: CodexPendingRequestMap = Arc::new(Mutex::new(HashMap::new()));

            // Turn A: confirmed ordinary FOCUSED_CMD on ITEM, carried open.
            let (gen_a, _req_a, resp_a_tx, waiter_a_done) = make_start_turn(
                &turn,
                &runtime,
                &pending,
                &worktree_cwd,
                "Turn A carried ordinary (H2)",
            );
            resp_a_tx
                .send(Ok(json!({ "turn": { "id": "turn-h2-a" } })))
                .expect("send turn A reply");
            recv_within_guard(&waiter_a_done, "turn A reply").expect("turn A waiter");
            send_codex_msg(
                &turn,
                &runtime,
                &pending,
                &json!({
                    "method": "turn/started",
                    "params": { "threadId": THREAD, "turn": { "id": "turn-h2-a" } },
                }),
            );
            send_codex_msg(
                &turn,
                &runtime,
                &pending,
                &json!({
                    "method": "item/started",
                    "params": {
                        "threadId": THREAD,
                        "turnId": "turn-h2-a",
                        "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": FOCUSED_CMD },
                    },
                }),
            );
            turn.wait_for_snapshots();
            let exec_a = find_obs_id_for_gen(&turn, ITEM, gen_a);
            send_codex_msg(
                &turn,
                &runtime,
                &pending,
                &json!({
                    "method": "turn/completed",
                    "params": { "threadId": THREAD, "turn": { "id": "turn-h2-a", "status": "completed" } },
                }),
            );

            // Turn B: confirmed active ordinary turn with NO item/started on ITEM.
            let (_gen_b, _req_b, resp_b_tx, waiter_b_done) = make_start_turn(
                &turn,
                &runtime,
                &pending,
                &worktree_cwd,
                "Turn B confirmed completion-only (H2)",
            );
            resp_b_tx
                .send(Ok(json!({ "turn": { "id": "turn-h2-b" } })))
                .expect("send turn B reply");
            recv_within_guard(&waiter_b_done, "turn B reply").expect("turn B waiter");
            send_codex_msg(
                &turn,
                &runtime,
                &pending,
                &json!({
                    "method": "turn/started",
                    "params": { "threadId": THREAD, "turn": { "id": "turn-h2-b" } },
                }),
            );

            // Deliver B's completion-only same-command terminal without RUN.
            send_codex_msg(
                &turn,
                &runtime,
                &pending,
                &json!({
                    "method": "item/completed",
                    "params": {
                        "threadId": THREAD,
                        "turnId": "turn-h2-b",
                        "item": {
                            "type": "commandExecution",
                            "id": ITEM,
                            "cwd": worktree_cwd,
                            "command": FOCUSED_CMD,
                            "status": "completed",
                            "exitCode": 1,
                            "aggregatedOutput": "completion-only-b-failed\n",
                        },
                    },
                }),
            );
            wait_for_carried_snapshots(&turn);
            turn.wait_for_snapshots();

            let (a_state, a_artifact, total_obs) = {
                let inner = turn.state.inner.lock().unwrap();
                let obs_a = &inner.test_run_observations[&exec_a];
                (
                    obs_a.summary.state,
                    obs_a.artifact.as_ref().map(|a| a.run_id.clone()),
                    inner.test_run_observations.len(),
                )
            };
            let markers = running_exec_ids(&turn, ITEM);
            let carried_a_open = turn.record(|record| {
                record.engram.carried_checks.iter().any(|c| {
                    c.execution_id.as_deref() == Some(exec_a.as_str()) && c.check.end.is_none()
                })
            });
            if a_state != TestRunState::Running
                || a_artifact.is_some()
                || !markers.contains(&Some(exec_a.clone()))
                || !carried_a_open
                || total_obs != 1
            {
                replay_isolation_failures.push(format!(
                    "10e-confirmed-active-completion-only-b: a={a_state:?} a_artifact={a_artifact:?} markers={markers:?} carried_a_open={carried_a_open} total_obs={total_obs}"
                ));
            }

            // Distinct completion-only non-test card (`echo ok`) on B still renders
            // cleanly without disturbing A or awarding test credit.
            send_codex_msg(
                &turn,
                &runtime,
                &pending,
                &json!({
                    "method": "item/completed",
                    "params": {
                        "threadId": THREAD,
                        "turnId": "turn-h2-b",
                        "item": {
                            "type": "commandExecution",
                            "id": ITEM,
                            "cwd": worktree_cwd,
                            "command": "echo ok",
                            "status": "completed",
                            "exitCode": 0,
                            "aggregatedOutput": "ok\n",
                        },
                    },
                }),
            );
            turn.wait_for_snapshots();
            let echo_cards: Vec<CommandStatus> = turn.record(|record| {
                record
                    .session
                    .messages
                    .iter()
                    .filter_map(|m| match m {
                        Message::Command {
                            command, status, ..
                        } if command == "echo ok" => Some(*status),
                        _ => None,
                    })
                    .collect()
            });
            let active_checks_on_b = turn.record(|record| record.engram.active_turn_checks.len());
            if echo_cards != vec![CommandStatus::Success] || active_checks_on_b != 0 {
                replay_isolation_failures.push(format!(
                    "10e-distinct-echo-card: echo_cards={echo_cards:?} active_checks_on_b={active_checks_on_b}"
                ));
            }

            // A's own later completion settles ONLY A once.
            send_codex_msg(
                &turn,
                &runtime,
                &pending,
                &json!({
                    "method": "item/completed",
                    "params": {
                        "threadId": THREAD,
                        "turnId": "turn-h2-a",
                        "item": {
                            "type": "commandExecution",
                            "id": ITEM,
                            "cwd": worktree_cwd,
                            "command": FOCUSED_CMD,
                            "status": "completed",
                            "exitCode": 0,
                            "aggregatedOutput": "ok-a\n",
                        },
                    },
                }),
            );
            wait_for_carried_snapshots(&turn);
            turn.wait_for_snapshots();

            let a_end = turn.state.inner.lock().unwrap().test_run_observations[&exec_a]
                .summary
                .state;
            let markers_end = running_exec_ids(&turn, ITEM);
            let carried_a_closed = turn.record(|record| {
                record.engram.carried_checks.iter().any(|c| {
                    c.execution_id.as_deref() == Some(exec_a.as_str()) && c.check.end.is_some()
                })
            });
            if a_end != TestRunState::Passed
                || markers_end.contains(&Some(exec_a.clone()))
                || !carried_a_closed
            {
                replay_isolation_failures.push(format!(
                    "10e-own-a-end: a_end={a_end:?} markers_end={markers_end:?} carried_a_closed={carried_a_closed}"
                ));
            }
        }

        assert!(
            replay_isolation_failures.is_empty(),
            "replay isolation regressions failed:\n{}",
            replay_isolation_failures.join("\n")
        );
    }
}

/// Covers deferred compaction triggered by the 64 KiB encoded JSON frame limit
/// even when the decoded `aggregatedOutput` fits within the 256 KiB parser
/// chunk limit:
/// 1. Interrupted `65 KiB` focused `RUN`-only completion associates the exact
///    run artifact and verdict on deferred replay just like direct delivery.
/// 2. JSON-escaping overhead (`< 64 KiB` raw body expanding `> 64 KiB` encoded)
///    likewise compacts cleanly and preserves artifact association and verdict.
/// 3. Contradictory `65 KiB` `RUN` locators stay `Unknown` with no artifact.
#[test]
fn ordinary_reused_item_65k_and_json_escaped_run_only_replay() {
    const FOCUSED_CMD: &str = "node scripts/test-launcher.mjs focused -- cargo test --lib";
    const DEFERRED_FRAME_LIMIT: usize = 64 * 1024;
    const PARSER_CHUNK_LIMIT: usize = 256 * 1024;

    let (turn, worktree) = two_turns("ordinary-reuse-65k-and-escaped-run-only");
    let worktree_cwd = cwd(&worktree);
    let runtime = shared_runtime(&turn);
    let pending = Arc::new(Mutex::new(HashMap::new()));

    // Seed Turn 1 (A) settled on ITEM so ITEM is reused.
    let gen_a = activate_codex_turn(&turn, &runtime, "turn-65k-a");
    send_codex_msg(
        &turn,
        &runtime,
        &pending,
        &json!({
            "method": "item/started",
            "params": {
                "threadId": THREAD,
                "turnId": "turn-65k-a",
                "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": FOCUSED_CMD },
            }
        }),
    );
    send_codex_msg(
        &turn,
        &runtime,
        &pending,
        &json!({
            "method": "item/completed",
            "params": {
                "threadId": THREAD,
                "turnId": "turn-65k-a",
                "item": {
                    "type": "commandExecution",
                    "id": ITEM,
                    "cwd": worktree_cwd,
                    "command": FOCUSED_CMD,
                    "status": "completed",
                    "exitCode": 0,
                    "aggregatedOutput": PASSING,
                },
            }
        }),
    );
    turn.wait_for_snapshots();
    let _ = find_obs_id_for_gen(&turn, ITEM, gen_a);
    turn.finish();
    mark_codex_turn_idle(&turn, &runtime, "turn-65k-a");

    // Turn 2 (B, direct delivery): interrupted 65 KiB RUN-only focused completion.
    dispatch_next_turn(&turn);
    let gen_b = activate_codex_turn(&turn, &runtime, "turn-65k-b");
    send_codex_msg(
        &turn,
        &runtime,
        &pending,
        &json!({
            "method": "item/started",
            "params": {
                "threadId": THREAD,
                "turnId": "turn-65k-b",
                "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": FOCUSED_CMD },
            }
        }),
    );
    turn.wait_for_snapshots();
    let exec_b = find_obs_id_for_gen(&turn, ITEM, gen_b);
    let run_direct = "test-93aa1111-2222-4333-8444-aaaaaaaaaaaa";
    let dir_direct = write_ordinary_focused_run(&worktree, &turn.session_id, run_direct);
    let body_65k_direct = format!("RUN {}\n{}\n", dir_direct.display(), "a".repeat(65 * 1024));
    assert!(body_65k_direct.len() > DEFERRED_FRAME_LIMIT);
    assert!(body_65k_direct.len() <= PARSER_CHUNK_LIMIT);
    send_codex_msg(
        &turn,
        &runtime,
        &pending,
        &json!({
            "method": "item/completed",
            "params": {
                "threadId": THREAD,
                "turnId": "turn-65k-b",
                "item": {
                    "type": "commandExecution",
                    "id": ITEM,
                    "cwd": worktree_cwd,
                    "command": FOCUSED_CMD,
                    "status": "failed",
                    "exitCode": 1,
                    "aggregatedOutput": body_65k_direct,
                },
            }
        }),
    );
    let (direct_state, direct_exit, direct_artifact) = {
        let inner = turn.state.inner.lock().unwrap();
        let row = &inner.test_run_observations[&exec_b];
        (
            row.summary.state,
            row.summary.exit_code,
            row.artifact.as_ref().map(|a| a.run_id.clone()),
        )
    };
    assert_eq!(direct_artifact.as_deref(), Some(run_direct));
    assert_eq!(direct_state, TestRunState::Failed);
    assert_eq!(direct_exit, Some(1));

    let arm_provisional = |req_id: &str| {
        turn.finish();
        dispatch_next_turn(&turn);
        let turn_gen = turn.record(|record| record.active_turn_generation);
        let mut sessions = runtime.sessions.lock().unwrap();
        let shared = sessions.get_mut(&turn.session_id).unwrap();
        shared.turn_id = None;
        shared.turn_started = true;
        shared.turn_started_before_response = true;
        shared.turn_id_provisional = false;
        shared.completed_turn_id = None;
        shared.pending_turn_start_request_id = Some(req_id.to_owned());
        shared.active_turn_generation = Some(turn_gen);
        shared.launch_calls = Default::default();
        shared.recorder = Default::default();
        turn_gen
    };

    // Turn 3 (C, deferred 65 KiB RUN-only): body > 64 KiB and <= 256 KiB.
    let gen_c = arm_provisional("req-65k-c");
    send_codex_msg(
        &turn,
        &runtime,
        &pending,
        &json!({
            "method": "item/started",
            "params": {
                "threadId": THREAD,
                "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": FOCUSED_CMD },
            }
        }),
    );
    turn.wait_for_snapshots();
    let exec_c = find_obs_id_for_gen(&turn, ITEM, gen_c);
    let run_65k = "test-93bb1111-2222-4333-8444-bbbbbbbbbbbb";
    let dir_65k = write_ordinary_focused_run(&worktree, &turn.session_id, run_65k);
    let body_65k = format!("RUN {}\n{}\n", dir_65k.display(), "b".repeat(65 * 1024));
    assert!(body_65k.len() > DEFERRED_FRAME_LIMIT && body_65k.len() <= PARSER_CHUNK_LIMIT);
    send_codex_msg(
        &turn,
        &runtime,
        &pending,
        &json!({
            "method": "item/completed",
            "params": {
                "threadId": THREAD,
                "turnId": "turn-65k-c",
                "item": {
                    "type": "commandExecution",
                    "id": ITEM,
                    "cwd": worktree_cwd,
                    "command": FOCUSED_CMD,
                    "status": "failed",
                    "exitCode": 1,
                    "aggregatedOutput": body_65k,
                },
            }
        }),
    );
    send_codex_msg(
        &turn,
        &runtime,
        &pending,
        &json!({
            "method": "turn/started",
            "params": { "threadId": THREAD, "turn": { "id": "turn-65k-c" } }
        }),
    );
    {
        let inner = turn.state.inner.lock().unwrap();
        let row = &inner.test_run_observations[&exec_c];
        assert_eq!(
            row.artifact.as_ref().map(|a| a.run_id.as_str()),
            Some(run_65k),
            "deferred 65 KiB RUN-only replay must associate its run artifact"
        );
        assert_eq!(row.summary.state, direct_state);
        assert_eq!(row.summary.exit_code, direct_exit);
    }

    // Turn 4 (D, deferred JSON-escaping overhead): raw body < 64 KiB, but encoded
    // JSON frame exceeds 64 KiB due to escaped quotes/backslashes/newlines.
    let gen_d = arm_provisional("req-escaped-d");
    send_codex_msg(
        &turn,
        &runtime,
        &pending,
        &json!({
            "method": "item/started",
            "params": {
                "threadId": THREAD,
                "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": FOCUSED_CMD },
            }
        }),
    );
    turn.wait_for_snapshots();
    let exec_d = find_obs_id_for_gen(&turn, ITEM, gen_d);
    let run_escaped = "test-93cc1111-2222-4333-8444-cccccccccccc";
    let dir_escaped = write_ordinary_focused_run(&worktree, &turn.session_id, run_escaped);
    let body_escaped = format!(
        "RUN {}\n{}\n",
        dir_escaped.display(),
        "\"\\".repeat(20 * 1024)
    );
    assert!(
        body_escaped.len() < DEFERRED_FRAME_LIMIT,
        "raw body must be under 64 KiB to exercise JSON escaping expansion"
    );
    let escaped_frame = json!({
        "method": "item/completed",
        "params": {
            "threadId": THREAD,
            "turnId": "turn-65k-d",
            "item": {
                "type": "commandExecution",
                "id": ITEM,
                "cwd": worktree_cwd,
                "command": FOCUSED_CMD,
                "status": "failed",
                "exitCode": 1,
                "aggregatedOutput": body_escaped,
            },
        }
    });
    assert!(
        serde_json::to_vec(&escaped_frame).unwrap().len() > DEFERRED_FRAME_LIMIT,
        "JSON-escaped frame must exceed the 64 KiB deferred frame limit"
    );
    send_codex_msg(&turn, &runtime, &pending, &escaped_frame);
    send_codex_msg(
        &turn,
        &runtime,
        &pending,
        &json!({
            "method": "turn/started",
            "params": { "threadId": THREAD, "turn": { "id": "turn-65k-d" } }
        }),
    );
    {
        let inner = turn.state.inner.lock().unwrap();
        let row = &inner.test_run_observations[&exec_d];
        assert_eq!(
            row.artifact.as_ref().map(|a| a.run_id.as_str()),
            Some(run_escaped),
            "deferred JSON-escaped >64 KiB RUN-only replay must associate its run artifact"
        );
        assert_eq!(row.summary.state, direct_state);
        assert_eq!(row.summary.exit_code, direct_exit);
    }

    // Turn 5 (E, contradictory 65 KiB RUN control): stays Unknown with no artifact.
    let gen_e = arm_provisional("req-65k-contradictory-e");
    send_codex_msg(
        &turn,
        &runtime,
        &pending,
        &json!({
            "method": "item/started",
            "params": {
                "threadId": THREAD,
                "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": FOCUSED_CMD },
            }
        }),
    );
    turn.wait_for_snapshots();
    let exec_e = find_obs_id_for_gen(&turn, ITEM, gen_e);
    let contradictory_65k = format!(
        "RUN {}\n{}\nRUN {}\n",
        dir_direct.display(),
        "c".repeat(65 * 1024),
        dir_65k.display()
    );
    send_codex_msg(
        &turn,
        &runtime,
        &pending,
        &json!({
            "method": "item/completed",
            "params": {
                "threadId": THREAD,
                "turnId": "turn-65k-e",
                "item": {
                    "type": "commandExecution",
                    "id": ITEM,
                    "cwd": worktree_cwd,
                    "command": FOCUSED_CMD,
                    "status": "failed",
                    "exitCode": 1,
                    "aggregatedOutput": contradictory_65k,
                },
            }
        }),
    );
    send_codex_msg(
        &turn,
        &runtime,
        &pending,
        &json!({
            "method": "turn/started",
            "params": { "threadId": THREAD, "turn": { "id": "turn-65k-e" } }
        }),
    );
    {
        let inner = turn.state.inner.lock().unwrap();
        let row = &inner.test_run_observations[&exec_e];
        assert_eq!(row.summary.state, TestRunState::Unknown);
        assert!(
            row.artifact.is_none(),
            "contradictory 65 KiB RUN lines must not attach an artifact"
        );
    }

    // Turn 6 & 7: wrapped direct check (`pushd "<dir>" && cargo test --lib`)
    // failing with >64 KiB (<=256 KiB) output on a reused key must preserve
    // its runner result line across provisional replay so live and replay both
    // record `EngramObservedCheckResult::Failed` (never `Indeterminate`).
    let mut wrapped_outcomes = Vec::new();
    for (mode, provisional_replay) in [("provisional_replay", true), ("live_delivery", false)] {
        let (turn, worktree) = two_turns(&format!("ordinary-reuse-65k-wrapped-{mode}"));
        let worktree_cwd = cwd(&worktree);
        let runtime = shared_runtime(&turn);
        let pending = Arc::new(Mutex::new(HashMap::new()));
        let wrapped_cmd = format!("pushd \"{worktree_cwd}\" && cargo test --lib");
        let wrapped_failed_body = format!(
            "{}\ntest result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s\n",
            "f".repeat(DEFERRED_FRAME_LIMIT + 1024)
        );
        assert!(wrapped_failed_body.len() > DEFERRED_FRAME_LIMIT);
        assert!(wrapped_failed_body.len() <= PARSER_CHUNK_LIMIT);

        // Seed prior settled ordinary execution on ITEM so ITEM is reused.
        let gen_seed = activate_codex_turn(&turn, &runtime, "turn-65k-wrap-seed");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-65k-wrap-seed",
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": wrapped_cmd },
                }
            }),
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-65k-wrap-seed",
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": wrapped_cmd,
                        "status": "completed",
                        "exitCode": 0,
                        "aggregatedOutput": PASSING,
                    },
                }
            }),
        );
        turn.wait_for_snapshots();
        let _ = find_obs_id_for_gen(&turn, ITEM, gen_seed);
        turn.finish();
        mark_codex_turn_idle(&turn, &runtime, "turn-65k-wrap-seed");

        let turn_id_wrap = format!("turn-65k-wrap-{mode}");
        let gen_wrap = if provisional_replay {
            dispatch_next_turn(&turn);
            let turn_gen = turn.record(|record| record.active_turn_generation);
            let mut sessions = runtime.sessions.lock().unwrap();
            let shared = sessions.get_mut(&turn.session_id).unwrap();
            shared.turn_id = None;
            shared.turn_started = true;
            shared.turn_started_before_response = true;
            shared.turn_id_provisional = false;
            shared.completed_turn_id = None;
            shared.pending_turn_start_request_id = Some(format!("req-65k-wrap-{mode}"));
            shared.active_turn_generation = Some(turn_gen);
            shared.launch_calls = Default::default();
            shared.recorder = Default::default();
            turn_gen
        } else {
            dispatch_next_turn(&turn);
            activate_codex_turn(&turn, &runtime, &turn_id_wrap)
        };
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "turnId": if provisional_replay { Value::Null } else { json!(turn_id_wrap) },
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": wrapped_cmd },
                }
            }),
        );
        turn.wait_for_snapshots();
        let exec_wrap = find_obs_id_for_gen(&turn, ITEM, gen_wrap);
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "turnId": turn_id_wrap,
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": wrapped_cmd,
                        "status": "failed",
                        "exitCode": 1,
                        "aggregatedOutput": wrapped_failed_body,
                    },
                }
            }),
        );
        if provisional_replay {
            // Confirm actual deferral happened while provisional before replay.
            {
                let inner = turn.state.inner.lock().unwrap();
                assert_eq!(
                    inner.test_run_observations[&exec_wrap].summary.state,
                    TestRunState::Running,
                    "{mode}: wrapped 65 KiB completion must defer while provisional"
                );
            }
            send_codex_msg(
                &turn,
                &runtime,
                &pending,
                &json!({
                    "method": "turn/started",
                    "params": { "threadId": THREAD, "turn": { "id": turn_id_wrap } }
                }),
            );
        }
        let observed_result = turn.record(|record| {
            record
                .engram
                .unadmitted_active_turn
                .as_ref()
                .expect("unadmitted active turn present")
                .commands
                .iter()
                .rev()
                .find(|entry| entry.tool_key == ITEM)
                .expect("wrapped command recorded")
                .check
                .observed_result
        });
        assert_eq!(
            observed_result,
            EngramObservedCheckResult::Failed,
            "{mode}: wrapped 65 KiB failing cargo test must record Failed, not Indeterminate"
        );
        let obs_state = {
            let inner = turn.state.inner.lock().unwrap();
            let row = &inner.test_run_observations[&exec_wrap];
            (row.summary.state, row.summary.exit_code)
        };
        assert_eq!(obs_state, (TestRunState::Failed, Some(1)));
        wrapped_outcomes.push((observed_result, obs_state));
    }
    assert_eq!(
        wrapped_outcomes[0], wrapped_outcomes[1],
        "provisional replay and live delivery must record identical Failed outcomes for 65 KiB wrapped direct test"
    );
}

/// Covers:
/// 1. Key-scoped rescue on failed `turn/start` (`JsonRpc`, `Timeout`, and
///    stale-refusal after an ID-less early close of C) even when an unrelated
///    intervening closed turn holds a different item key.
/// 2. Provisional successor non-test command (`echo ok`) on a reused key:
///    does not short-circuit into B's closed queue, finishes C's card once on
///    C's confirmation, and leaves B untouched until B's own end.
/// 3. Native `Path` equality for collision-retained `RUN <dir>` marker cleanup
///    on Unix (literal backslash and case distinctness with exact positive
///    control; preserves Windows semantics).
/// 4. Bound-only earlier-owner resolution in `replay_codex_launch_frames`
///    (checked before speculative handoff, on rejected/overflowed handoff, on
///    closed replay after an ID-less early close, and on handed-off tag
///    mismatch): settles ONLY a unique pre-bound exact `RUN <dir>` owner and
///    refuses locatorless or unbound-`RUN` frames without credit.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ordinary_reused_item_refusal_non_test_native_path_and_handoff_fallthrough() {
    const OTHER_KEY: &str = "call-other-unrelated-key";
    const FOCUSED_CMD: &str = "node scripts/test-launcher.mjs focused -- cargo test --lib";

    let make_start_turn = |turn: &EOCheckedTurn,
                           runtime: &SharedCodexRuntime,
                           pending: &CodexPendingRequestMap,
                           worktree_cwd: &str,
                           prompt: &str| {
        dispatch_next_turn(turn);
        let turn_gen = turn.record(|record| record.active_turn_generation);
        let mut writer = Vec::new();
        handle_shared_codex_start_turn(
            &mut writer,
            pending,
            &turn.state,
            &runtime.runtime_id,
            &runtime.sessions,
            &runtime.thread_sessions,
            None,
            &turn.session_id,
            THREAD,
            None,
            CodexPromptCommand {
                active_turn_generation: turn_gen,
                approval_policy: CodexApprovalPolicy::Never,
                attachments: Vec::new(),
                cwd: worktree_cwd.to_owned(),
                model: "gpt-5.4".to_owned(),
                prompt: prompt.to_owned(),
                reasoning_effort: CodexReasoningEffort::Medium,
                service_tier: None,
                resume_thread_id: None,
                sandbox_mode: CodexSandboxMode::WorkspaceWrite,
                delivery_receipt: None,
            },
        )
        .expect("start_turn should arm pending request");
        let (req, tx) = take_pending_codex_request(pending);
        let done = register_codex_reply_waiter_done(&req);
        (turn_gen, req, tx, done)
    };

    // 1a. M1a: Unrelated intervening closed turn U on OTHER_KEY must not block
    //     C-refusal rescue of B's parked terminal on ITEM.
    {
        let (turn, worktree) = two_turns("ordinary-reuse-m1a-refusal-ignores-unrelated-queue");
        turn.finish();
        let worktree_cwd = cwd(&worktree);
        let runtime = shared_runtime(&turn);
        let pending: CodexPendingRequestMap = Arc::new(Mutex::new(HashMap::new()));

        let (gen_b, _req_b, resp_b_tx, waiter_b_done) =
            make_start_turn(&turn, &runtime, &pending, &worktree_cwd, "Turn B");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({ "method": "turn/started", "params": { "threadId": THREAD, "turn": {} } }),
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": SIZE_TEST },
                }
            }),
        );
        turn.wait_for_snapshots();
        let exec_b = find_obs_id_for_gen(&turn, ITEM, gen_b);
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({ "method": "turn/completed", "params": { "threadId": THREAD, "turn": { "status": "completed" } } }),
        );

        // Intervening turn U closes early with a DIFFERENT item key open.
        let (_gen_u, _req_u, resp_u_tx, waiter_u_done) =
            make_start_turn(&turn, &runtime, &pending, &worktree_cwd, "Turn U unrelated");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({ "method": "turn/started", "params": { "threadId": THREAD, "turn": {} } }),
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "item": { "type": "commandExecution", "id": OTHER_KEY, "cwd": worktree_cwd, "command": SIZE_TEST },
                }
            }),
        );
        turn.wait_for_snapshots();
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({ "method": "turn/completed", "params": { "threadId": THREAD, "turn": { "status": "completed" } } }),
        );

        // Provisional C starts with ITEM open; B's terminal parks in C's pending.
        let (_gen_c, _req_c, resp_c_tx, waiter_c_done) =
            make_start_turn(&turn, &runtime, &pending, &worktree_cwd, "Turn C");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({ "method": "turn/started", "params": { "threadId": THREAD, "turn": {} } }),
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": SIZE_TEST },
                }
            }),
        );
        turn.wait_for_snapshots();
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-m1a-b",
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": SIZE_TEST,
                        "status": "completed",
                        "exitCode": 0,
                        "aggregatedOutput": PASSING,
                    },
                }
            }),
        );

        // C is refused while both B and unrelated U are retained in closed_queues.
        resp_c_tx
            .send(Err(CodexResponseError::JsonRpc("refused C".to_owned())))
            .expect("send C refusal");
        recv_within_guard(&waiter_c_done, "M1a C refusal").expect("C waiter should complete");
        assert_eq!(
            turn.state.inner.lock().unwrap().test_run_observations[&exec_b]
                .summary
                .state,
            TestRunState::Running,
            "refusing C alone must not settle B before B replies"
        );

        // B's reply settles B Passed because key-scoped rescue ignored unrelated U.
        resp_b_tx
            .send(Ok(json!({ "turn": { "id": "turn-m1a-b" } })))
            .expect("send B reply");
        recv_within_guard(&waiter_b_done, "M1a B reply").expect("B waiter should complete");
        wait_for_carried_snapshots(&turn);
        assert_eq!(
            turn.state.inner.lock().unwrap().test_run_observations[&exec_b]
                .summary
                .state,
            TestRunState::Passed,
            "key-scoped refusal rescue must hand B's parked frame to B despite unrelated closed U"
        );

        // Drain U cleanly.
        resp_u_tx
            .send(Ok(json!({ "turn": { "id": "turn-m1a-u" } })))
            .expect("send U reply");
        recv_within_guard(&waiter_u_done, "M1a U reply").expect("U waiter should complete");
    }

    // 1b. M1b: Refusal AND Timeout after C ALREADY closed early (stale-close
    //     branch of the shared failed-request path) must rescue B's parked
    //     terminal from C's detached queue BEFORE clearing it.
    for use_timeout in [false, true] {
        let label = if use_timeout {
            "ordinary-reuse-m1b-stale-close-timeout-rescues-b"
        } else {
            "ordinary-reuse-m1b-stale-close-refusal-rescues-b"
        };
        let (turn, worktree) = two_turns(label);
        turn.finish();
        let worktree_cwd = cwd(&worktree);
        let runtime = shared_runtime(&turn);
        let pending: CodexPendingRequestMap = Arc::new(Mutex::new(HashMap::new()));

        let (gen_b, _req_b, resp_b_tx, waiter_b_done) =
            make_start_turn(&turn, &runtime, &pending, &worktree_cwd, "Turn B");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({ "method": "turn/started", "params": { "threadId": THREAD, "turn": {} } }),
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": SIZE_TEST },
                }
            }),
        );
        turn.wait_for_snapshots();
        let exec_b = find_obs_id_for_gen(&turn, ITEM, gen_b);
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({ "method": "turn/completed", "params": { "threadId": THREAD, "turn": { "status": "completed" } } }),
        );

        let (_gen_c, _req_c, resp_c_tx, waiter_c_done) =
            make_start_turn(&turn, &runtime, &pending, &worktree_cwd, "Turn C");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({ "method": "turn/started", "params": { "threadId": THREAD, "turn": {} } }),
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": SIZE_TEST },
                }
            }),
        );
        turn.wait_for_snapshots();
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-m1b-b",
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": SIZE_TEST,
                        "status": "completed",
                        "exitCode": 0,
                        "aggregatedOutput": PASSING,
                    },
                }
            }),
        );
        // C closes early WITHOUT a turn ID, and successor D starts so C's queue
        // is detached into `closed_queues` before C's failure arrives.
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({ "method": "turn/completed", "params": { "threadId": THREAD, "turn": { "status": "completed" } } }),
        );
        let (_gen_d, _req_d, resp_d_tx, waiter_d_done) =
            make_start_turn(&turn, &runtime, &pending, &worktree_cwd, "Turn D");

        let err = if use_timeout {
            CodexResponseError::Timeout("timed out after early close".to_owned())
        } else {
            CodexResponseError::JsonRpc("refused after early close".to_owned())
        };
        resp_c_tx.send(Err(err)).expect("send stale C error");
        recv_within_guard(&waiter_c_done, "M1b stale C failure").expect("C waiter should complete");

        // B's reply settles B Passed from the frame rescued out of C's detached queue.
        resp_b_tx
            .send(Ok(json!({ "turn": { "id": "turn-m1b-b" } })))
            .expect("send B reply");
        recv_within_guard(&waiter_b_done, "M1b B reply").expect("B waiter should complete");
        wait_for_carried_snapshots(&turn);
        assert_eq!(
            turn.state.inner.lock().unwrap().test_run_observations[&exec_b]
                .summary
                .state,
            TestRunState::Passed,
            "stale-close failure (use_timeout={use_timeout}) must rescue B's parked frame before clearing C's queue"
        );

        resp_d_tx
            .send(Ok(json!({ "turn": { "id": "turn-m1b-d" } })))
            .expect("send D reply");
        recv_within_guard(&waiter_d_done, "M1b D reply").expect("D waiter should complete");
    }

    // 2. M2: Provisional successor C runs non-test `echo ok` on reused ITEM
    //    while earlier closed B has SIZE_TEST open -> C's completion parks in
    //    C's pending (NOT B's closed queue), finishes C's `echo ok` card once
    //    on C's confirmation, and leaves B untouched until B's own end.
    {
        let (turn, worktree) = two_turns("ordinary-reuse-m2-provisional-non-test-echo-ok");
        let worktree_cwd = cwd(&worktree);
        let runtime = shared_runtime(&turn);
        let pending: CodexPendingRequestMap = Arc::new(Mutex::new(HashMap::new()));

        // Seed Turn 1 (A) settled on ITEM.
        let gen_a = activate_codex_turn(&turn, &runtime, "turn-echo-a");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-echo-a",
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": SIZE_TEST },
                }
            }),
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-echo-a",
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": SIZE_TEST,
                        "status": "completed",
                        "exitCode": 0,
                        "aggregatedOutput": PASSING,
                    },
                }
            }),
        );
        turn.wait_for_snapshots();
        let _ = find_obs_id_for_gen(&turn, ITEM, gen_a);
        turn.finish();
        mark_codex_turn_idle(&turn, &runtime, "turn-echo-a");

        // Turn 2 (B): SIZE_TEST open across ID-less close.
        let (gen_b, req_b, resp_b_tx, waiter_b_done) =
            make_start_turn(&turn, &runtime, &pending, &worktree_cwd, "Turn B");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({ "method": "turn/started", "params": { "threadId": THREAD, "turn": {} } }),
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": SIZE_TEST },
                }
            }),
        );
        turn.wait_for_snapshots();
        let exec_b = find_obs_id_for_gen(&turn, ITEM, gen_b);
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({ "method": "turn/completed", "params": { "threadId": THREAD, "turn": { "status": "completed" } } }),
        );

        // Turn 3 (C): provisional, starts non-test `echo ok` without turn tag on ITEM.
        let (_gen_c, req_c, resp_c_tx, waiter_c_done) =
            make_start_turn(&turn, &runtime, &pending, &worktree_cwd, "Turn C echo");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({ "method": "turn/started", "params": { "threadId": THREAD, "turn": {} } }),
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": "echo ok" },
                }
            }),
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-echo-c",
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": "echo ok",
                        "status": "completed",
                        "exitCode": 0,
                        "aggregatedOutput": "ok\n",
                    },
                }
            }),
        );
        {
            let sessions = runtime.sessions.lock().unwrap();
            let shared = sessions.get(&turn.session_id).unwrap();
            assert!(
                shared.turn_id.is_none(),
                "provisional non-test completion on reused key must not adopt tag early"
            );
            assert!(
                shared.launch_calls.has_pending_request(&req_c),
                "provisional C's `echo ok` completion must park in C's pending queue"
            );
            assert!(
                !shared.launch_calls.has_pending_request(&req_b),
                "provisional C's `echo ok` completion must NOT short-circuit into B's closed queue"
            );
        }

        // C confirms "turn-echo-c" -> `echo ok` card finishes Success once; B stays Running.
        resp_c_tx
            .send(Ok(json!({ "turn": { "id": "turn-echo-c" } })))
            .expect("send C reply");
        recv_within_guard(&waiter_c_done, "M2 C reply").expect("C waiter should complete");
        turn.record(|record| {
            let echo_cards: Vec<CommandStatus> = record
                .session
                .messages
                .iter()
                .filter_map(|m| match m {
                    Message::Command {
                        command, status, ..
                    } if command == "echo ok" => Some(*status),
                    _ => None,
                })
                .collect();
            assert_eq!(
                echo_cards,
                vec![CommandStatus::Success],
                "C's `echo ok` command card must settle Success once on C's confirmation"
            );
        });
        assert_eq!(
            turn.state.inner.lock().unwrap().test_run_observations[&exec_b]
                .summary
                .state,
            TestRunState::Running,
            "settling C's `echo ok` must leave B untouched"
        );

        // Now B's own terminal + reply settle B Passed.
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-echo-b",
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": SIZE_TEST,
                        "status": "completed",
                        "exitCode": 0,
                        "aggregatedOutput": PASSING,
                    },
                }
            }),
        );
        resp_b_tx
            .send(Ok(json!({ "turn": { "id": "turn-echo-b" } })))
            .expect("send B reply");
        recv_within_guard(&waiter_b_done, "M2 B reply").expect("B waiter should complete");
        wait_for_carried_snapshots(&turn);
        assert_eq!(
            turn.state.inner.lock().unwrap().test_run_observations[&exec_b]
                .summary
                .state,
            TestRunState::Passed
        );
    }

    // 2b. M1: Completion-only provisional successor C (NO `item/started` for C)
    //     emitting non-test `echo ok` on reused ITEM while earlier closed B has
    //     SIZE_TEST open in its retained closed queue:
    //     - In BOTH reply orders (`c_replies_first` and `b_replies_first`), C's
    //       `echo ok` card renders exactly once (`CommandStatus::Success`,
    //       matching reply-first delivery), B stays Running until B's own end,
    //       and B's own end settles B Passed.
    //     - Reverse control: when the deferred frame actually belongs to real B
    //       (`turn-echo-co-b`, `SIZE_TEST`), BOTH reply orders settle B Passed
    //       once with zero spurious cards on C.
    for (frame_owner, reply_order) in [
        ("c_completion_only_echo", "c_replies_first"),
        ("c_completion_only_echo", "b_replies_first"),
        ("b_real_terminal", "c_replies_first"),
        ("b_real_terminal", "b_replies_first"),
    ] {
        let (turn, worktree) = two_turns(&format!(
            "ordinary-reuse-m1-provisional-co-{frame_owner}-{reply_order}"
        ));
        let worktree_cwd = cwd(&worktree);
        let runtime = shared_runtime(&turn);
        let pending: CodexPendingRequestMap = Arc::new(Mutex::new(HashMap::new()));

        // Seed Turn 1 (A) settled on ITEM so ITEM is reused across generations.
        let gen_a = activate_codex_turn(&turn, &runtime, "turn-co-a");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-co-a",
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": SIZE_TEST },
                }
            }),
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-co-a",
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": SIZE_TEST,
                        "status": "completed",
                        "exitCode": 0,
                        "aggregatedOutput": PASSING,
                    },
                }
            }),
        );
        turn.wait_for_snapshots();
        let _ = find_obs_id_for_gen(&turn, ITEM, gen_a);
        turn.finish();
        mark_codex_turn_idle(&turn, &runtime, "turn-co-a");

        // Turn 2 (B): SIZE_TEST open across ID-less close (retained closed queue).
        let (gen_b, _req_b, resp_b_tx, waiter_b_done) =
            make_start_turn(&turn, &runtime, &pending, &worktree_cwd, "Turn B (M1)");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({ "method": "turn/started", "params": { "threadId": THREAD, "turn": {} } }),
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": SIZE_TEST },
                }
            }),
        );
        turn.wait_for_snapshots();
        let exec_b = find_obs_id_for_gen(&turn, ITEM, gen_b);
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({ "method": "turn/completed", "params": { "threadId": THREAD, "turn": { "status": "completed" } } }),
        );

        // Turn 3 (C): provisional, NO `item/started` on ITEM.
        let (_gen_c, _req_c, resp_c_tx, waiter_c_done) = make_start_turn(
            &turn,
            &runtime,
            &pending,
            &worktree_cwd,
            "Turn C completion-only (M1)",
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({ "method": "turn/started", "params": { "threadId": THREAD, "turn": {} } }),
        );

        if frame_owner == "c_completion_only_echo" {
            send_codex_msg(
                &turn,
                &runtime,
                &pending,
                &json!({
                    "method": "item/completed",
                    "params": {
                        "threadId": THREAD,
                        "turnId": "turn-co-c",
                        "item": {
                            "type": "commandExecution",
                            "id": ITEM,
                            "cwd": worktree_cwd,
                            "command": "echo ok",
                            "status": "completed",
                            "exitCode": 0,
                            "aggregatedOutput": "ok\n",
                        },
                    }
                }),
            );
        } else {
            send_codex_msg(
                &turn,
                &runtime,
                &pending,
                &json!({
                    "method": "item/completed",
                    "params": {
                        "threadId": THREAD,
                        "turnId": "turn-co-b",
                        "item": {
                            "type": "commandExecution",
                            "id": ITEM,
                            "cwd": worktree_cwd,
                            "command": SIZE_TEST,
                            "status": "completed",
                            "exitCode": 0,
                            "aggregatedOutput": PASSING,
                        },
                    }
                }),
            );
        }

        if reply_order == "c_replies_first" {
            resp_c_tx
                .send(Ok(json!({ "turn": { "id": "turn-co-c" } })))
                .expect("send C reply");
            recv_within_guard(&waiter_c_done, "M1 C reply").expect("C waiter should complete");
            resp_b_tx
                .send(Ok(json!({ "turn": { "id": "turn-co-b" } })))
                .expect("send B reply");
            recv_within_guard(&waiter_b_done, "M1 B reply").expect("B waiter should complete");
        } else {
            resp_b_tx
                .send(Ok(json!({ "turn": { "id": "turn-co-b" } })))
                .expect("send B reply");
            recv_within_guard(&waiter_b_done, "M1 B reply").expect("B waiter should complete");
            resp_c_tx
                .send(Ok(json!({ "turn": { "id": "turn-co-c" } })))
                .expect("send C reply");
            recv_within_guard(&waiter_c_done, "M1 C reply").expect("C waiter should complete");
        }
        wait_for_carried_snapshots(&turn);
        turn.wait_for_snapshots();

        let echo_cards: Vec<CommandStatus> = turn.record(|record| {
            record
                .session
                .messages
                .iter()
                .filter_map(|m| match m {
                    Message::Command {
                        command, status, ..
                    } if command == "echo ok" => Some(*status),
                    _ => None,
                })
                .collect()
        });
        let b_state = turn.state.inner.lock().unwrap().test_run_observations[&exec_b]
            .summary
            .state;
        if frame_owner == "c_completion_only_echo" {
            assert_eq!(
                echo_cards,
                vec![CommandStatus::Success],
                "M1 ({frame_owner}/{reply_order}): C's completion-only `echo ok` card must render exactly once"
            );
            assert_eq!(
                b_state,
                TestRunState::Running,
                "M1 ({frame_owner}/{reply_order}): B must remain Running until B's own end"
            );
            // B's own end settles B Passed cleanly without adding a second `echo ok` card.
            send_codex_msg(
                &turn,
                &runtime,
                &pending,
                &json!({
                    "method": "item/completed",
                    "params": {
                        "threadId": THREAD,
                        "turnId": "turn-co-b",
                        "item": {
                            "type": "commandExecution",
                            "id": ITEM,
                            "cwd": worktree_cwd,
                            "command": SIZE_TEST,
                            "status": "completed",
                            "exitCode": 0,
                            "aggregatedOutput": PASSING,
                        },
                    }
                }),
            );
            wait_for_carried_snapshots(&turn);
            turn.wait_for_snapshots();
            assert_eq!(
                turn.state.inner.lock().unwrap().test_run_observations[&exec_b]
                    .summary
                    .state,
                TestRunState::Passed,
                "M1 ({frame_owner}/{reply_order}): B's own end must settle B Passed"
            );
        } else {
            assert!(
                echo_cards.is_empty(),
                "M1 ({frame_owner}/{reply_order}): real B terminal must not create any echo card on C"
            );
            assert_eq!(
                b_state,
                TestRunState::Passed,
                "M1 ({frame_owner}/{reply_order}): real B terminal must settle B Passed once"
            );
        }
    }

    // 3. M3: Collision-retained RUN marker cleanup uses native Path equality
    //    on Unix (literal backslash and case preserved; zero I/O) so a spoofed
    //    directory with the same test_run_path_key and run ID cannot clear an
    //    overlap guard, while the exact bound directory does.
    {
        let (turn, worktree) = two_turns("ordinary-reuse-m3-native-run-dir-cleanup");
        let worktree_cwd = cwd(&worktree);
        let runtime = shared_runtime(&turn);
        let pending = Arc::new(Mutex::new(HashMap::new()));

        let run_id_a = "test-94aa1111-2222-4333-8444-aaaaaaaaaaaa";
        let run_id_b = "test-94bb1111-2222-4333-8444-bbbbbbbbbbbb";
        let bound_dir_a = worktree.join("sub").join("a").join("b").join(run_id_a);
        let bound_dir_b = write_ordinary_focused_run(&worktree, &turn.session_id, run_id_b);

        let gen_a = activate_codex_turn(&turn, &runtime, "turn-m3-a");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-m3-a",
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": FOCUSED_CMD },
                }
            }),
        );
        turn.wait_for_snapshots();
        let exec_a = find_obs_id_for_gen(&turn, ITEM, gen_a);
        {
            let mut inner = turn.state.inner.lock().unwrap();
            inner.test_run_observations.update(&exec_a, |row| {
                row.artifact = Some(TestRunObservedArtifact {
                    run_id: run_id_a.to_owned(),
                    run_directory: test_run_display_path(&bound_dir_a),
                    request_identity: None,
                    terminal_digest: None,
                });
                row.clone()
            });
        }
        turn.finish();
        mark_codex_turn_idle(&turn, &runtime, "turn-m3-a");

        dispatch_next_turn(&turn);
        let gen_b = activate_codex_turn(&turn, &runtime, "turn-m3-b");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-m3-b",
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": FOCUSED_CMD },
                }
            }),
        );
        turn.wait_for_snapshots();
        let exec_b = find_obs_id_for_gen(&turn, ITEM, gen_b);
        {
            let mut inner = turn.state.inner.lock().unwrap();
            let req = TestRunDisk::read(&bound_dir_b, None)
                .unwrap()
                .request_identity;
            inner.test_run_observations.update(&exec_b, |row| {
                row.artifact = Some(TestRunObservedArtifact {
                    run_id: run_id_b.to_owned(),
                    run_directory: test_run_display_path(&bound_dir_b),
                    request_identity: req,
                    terminal_digest: None,
                });
                row.clone()
            });
        }
        turn.finish();
        mark_codex_turn_idle(&turn, &runtime, "turn-m3-b");

        // Trigger no-locator collision so both markers become collision-retained.
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": FOCUSED_CMD,
                        "status": "completed",
                        "exitCode": 0,
                        "aggregatedOutput": PASSING,
                    },
                }
            }),
        );
        assert_eq!(running_exec_ids(&turn, ITEM).len(), 2);

        #[cfg(not(windows))]
        {
            // Different Unix directory containing literal backslash `a\b` shares
            // the same `test_run_path_key` and `run_id` as `a/b`, and uppercase
            // `A/b` differs in case: NEITHER may clear `exec_a`'s marker.
            let backslash_dir = worktree.join("sub").join(r"a\b").join(run_id_a);
            assert_eq!(
                test_run_path_key(&bound_dir_a.to_string_lossy()),
                test_run_path_key(&backslash_dir.to_string_lossy())
            );
            assert_ne!(bound_dir_a, backslash_dir);
            let upper_dir = worktree.join("sub").join("A").join("b").join(run_id_a);
            for spoofed in [&backslash_dir, &upper_dir] {
                send_codex_msg(
                    &turn,
                    &runtime,
                    &pending,
                    &json!({
                        "method": "item/completed",
                        "params": {
                            "threadId": THREAD,
                            "item": {
                                "type": "commandExecution",
                                "id": ITEM,
                                "cwd": worktree_cwd,
                                "command": FOCUSED_CMD,
                                "status": "completed",
                                "exitCode": 0,
                                "aggregatedOutput": format!("RUN {}\n{PASSING}\n", spoofed.display()),
                            },
                        }
                    }),
                );
            }
            assert_eq!(
                running_exec_ids(&turn, ITEM).len(),
                2,
                "different Unix RUN directories with literal backslash or case difference must not clear collision marker"
            );
        }

        // Exact matching bound directory clears ONLY `exec_a`.
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": FOCUSED_CMD,
                        "status": "completed",
                        "exitCode": 0,
                        "aggregatedOutput": format!("RUN {}\n{PASSING}\n", bound_dir_a.display()),
                    },
                }
            }),
        );
        assert_eq!(running_exec_ids(&turn, ITEM), vec![Some(exec_b)]);
    }

    // 4. L1 / R10: When `C -> B` handoff cannot proceed (full retained queue OR
    //    mutated `closed_request` pruned before matching so `matching.len() == 0`),
    //    the unified bound-only earlier fallback settles B ONLY via its
    //    pre-bound exact `RUN <dir>` owner (keeping C Running), and drops
    //    locatorless or unbound-`RUN` frames without credit.
    for reject_by_owner_change in [false, true] {
        let label = if reject_by_owner_change {
            "ordinary-reuse-l1-handoff-rejected-owner-change"
        } else {
            "ordinary-reuse-l1-handoff-rejected-full-queue"
        };
        let (turn, worktree) = two_turns(label);
        turn.finish();
        let worktree_cwd = cwd(&worktree);
        let runtime = shared_runtime(&turn);
        let pending: CodexPendingRequestMap = Arc::new(Mutex::new(HashMap::new()));

        let run_b = if reject_by_owner_change {
            "test-95aa1111-2222-4333-8444-aaaaaaaaaaaa"
        } else {
            "test-95bb1111-2222-4333-8444-bbbbbbbbbbbb"
        };

        let (gen_b, req_b, resp_b_tx, waiter_b_done) =
            make_start_turn(&turn, &runtime, &pending, &worktree_cwd, "Turn B L1");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({ "method": "turn/started", "params": { "threadId": THREAD, "turn": {} } }),
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": FOCUSED_CMD },
                }
            }),
        );
        turn.wait_for_snapshots();
        let exec_b = find_obs_id_for_gen(&turn, ITEM, gen_b);
        let obs_b_started_at = obs_started_at(&turn, &exec_b);
        let dir_b =
            write_ordinary_focused_run_at(&worktree, &turn.session_id, run_b, &obs_b_started_at);
        turn.state.observe_test_command_artifact(
            &turn.session_id,
            &EngramObservationProvenance::Runtime {
                token: RuntimeToken::Codex(runtime.runtime_id.clone()),
                turn_generation: gen_b,
            },
            ITEM,
            FOCUSED_CMD,
            &format!("RUN {}\n", dir_b.display()),
            false,
        );
        assert_obs_bound_run(&turn, &exec_b, run_b);
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({ "method": "turn/completed", "params": { "threadId": THREAD, "turn": { "status": "completed" } } }),
        );

        let (gen_c, _req_c, resp_c_tx, waiter_c_done) =
            make_start_turn(&turn, &runtime, &pending, &worktree_cwd, "Turn C L1");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({ "method": "turn/started", "params": { "threadId": THREAD, "turn": {} } }),
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": FOCUSED_CMD },
                }
            }),
        );
        turn.wait_for_snapshots();
        let exec_c = find_obs_id_for_gen(&turn, ITEM, gen_c);

        // Park B's RUN-located terminal in C's pending queue.
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-l1-b",
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": FOCUSED_CMD,
                        "status": "completed",
                        "exitCode": 0,
                        "aggregatedOutput": format!("RUN {}\nPASS {run_b} exit=0\nresults: {}/results.json\n", dir_b.display(), dir_b.display()),
                    },
                }
            }),
        );

        // Force `C -> B` handoff to miss/reject: mutating `closed_request`
        // causes `prune_closed_queues()` to prune B's handle before matching
        // (`matching.len() == 0`), while the full-queue arm hits the
        // `CODEX_CLOSED_QUEUE_HANDOFF_FRAME_LIMIT` check inside the lock.
        {
            let sessions = runtime.sessions.lock().unwrap();
            let shared = sessions.get(&turn.session_id).unwrap();
            if reject_by_owner_change {
                let queue_b = shared
                    .launch_calls
                    .closed_queue_for_request_for_test(&req_b)
                    .expect("B retained closed queue");
                queue_b.lock().unwrap().closed_request = Some("other-owner-req".to_owned());
            } else {
                assert!(
                    shared
                        .launch_calls
                        .push_dummy_closed_frames_to_handoff_limit_for_test(&req_b)
                );
            }
        }

        // C confirms "turn-l1-c": the unified bound-only fallback MUST settle
        // pre-bound B via its exact RUN locator while keeping C Running.
        resp_c_tx
            .send(Ok(json!({ "turn": { "id": "turn-l1-c" } })))
            .expect("send C reply");
        recv_within_guard(&waiter_c_done, "L1 C reply").expect("C waiter should complete");
        wait_for_carried_snapshots(&turn);
        {
            let inner = turn.state.inner.lock().unwrap();
            assert_eq!(
                inner.test_run_observations[&exec_b].summary.state,
                TestRunState::Passed,
                "rejected handoff (owner_change={reject_by_owner_change}) must fall through to earlier resolution and settle B via RUN locator"
            );
            assert_eq!(
                inner.test_run_observations[&exec_c].summary.state,
                TestRunState::Running
            );
        }

        resp_b_tx
            .send(Ok(json!({ "turn": { "id": "turn-l1-b" } })))
            .expect("send B reply");
        recv_within_guard(&waiter_b_done, "L1 B reply").expect("B waiter should complete");
    }

    // 4b. L1 uncertainty control: full B queue + locatorless B terminal is
    //     dropped without credit at the rejected-handoff fallback (never
    //     falling through to `deferred_earlier_completed`), leaving both B and
    //     C open/Running without corrupting either observation.
    {
        let (turn, worktree) = two_turns("ordinary-reuse-l1-full-queue-uncertain-no-credit");
        turn.finish();
        let worktree_cwd = cwd(&worktree);
        let runtime = shared_runtime(&turn);
        let pending: CodexPendingRequestMap = Arc::new(Mutex::new(HashMap::new()));

        let (gen_b, req_b, resp_b_tx, waiter_b_done) = make_start_turn(
            &turn,
            &runtime,
            &pending,
            &worktree_cwd,
            "Turn B L1 uncertain",
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({ "method": "turn/started", "params": { "threadId": THREAD, "turn": {} } }),
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": SIZE_TEST },
                }
            }),
        );
        turn.wait_for_snapshots();
        let exec_b = find_obs_id_for_gen(&turn, ITEM, gen_b);
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({ "method": "turn/completed", "params": { "threadId": THREAD, "turn": { "status": "completed" } } }),
        );

        let (gen_c, _req_c, resp_c_tx, waiter_c_done) = make_start_turn(
            &turn,
            &runtime,
            &pending,
            &worktree_cwd,
            "Turn C L1 uncertain",
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({ "method": "turn/started", "params": { "threadId": THREAD, "turn": {} } }),
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": SIZE_TEST },
                }
            }),
        );
        turn.wait_for_snapshots();
        let exec_c = find_obs_id_for_gen(&turn, ITEM, gen_c);
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-l1-uncertain-b",
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": SIZE_TEST,
                        "status": "completed",
                        "exitCode": 0,
                        "aggregatedOutput": PASSING,
                    },
                }
            }),
        );
        {
            let sessions = runtime.sessions.lock().unwrap();
            let shared = sessions.get(&turn.session_id).unwrap();
            assert!(
                shared
                    .launch_calls
                    .push_dummy_closed_frames_to_handoff_limit_for_test(&req_b)
            );
        }
        resp_c_tx
            .send(Ok(json!({ "turn": { "id": "turn-l1-uncertain-c" } })))
            .expect("send C reply");
        recv_within_guard(&waiter_c_done, "L1 uncertain C reply")
            .expect("C waiter should complete");
        {
            let inner = turn.state.inner.lock().unwrap();
            assert_eq!(
                inner.test_run_observations[&exec_b].summary.state,
                TestRunState::Running,
                "locatorless uncertain fall-through must grant no credit and leave B open"
            );
            assert_eq!(
                inner.test_run_observations[&exec_c].summary.state,
                TestRunState::Running
            );
        }
        resp_b_tx
            .send(Ok(json!({ "turn": { "id": "turn-l1-uncertain-b" } })))
            .expect("send B reply");
        recv_within_guard(&waiter_b_done, "L1 uncertain B reply")
            .expect("B waiter should complete");
    }

    // 4c. R10 M1: Under closed-queue overflow before B's reply, a syntactically
    //     parsed but UNBOUND `RUN <dir>` terminal parked in provisional C MUST
    //     NOT bind or settle B on C's confirmation; B stays untouched/Running,
    //     and B's own valid terminal after B's reply settles B Passed once.
    {
        let (turn, worktree) = two_turns("ordinary-reuse-r10-m1-overflow-unbound-run");
        turn.finish();
        let worktree_cwd = cwd(&worktree);
        let runtime = shared_runtime(&turn);
        let pending: CodexPendingRequestMap = Arc::new(Mutex::new(HashMap::new()));
        let rt_token = RuntimeToken::Codex(runtime.runtime_id.clone());

        let run_unbound = "test-96aa1111-2222-4333-8444-aaaaaaaaaaaa";
        let dir_unbound = write_ordinary_focused_run(&worktree, &turn.session_id, run_unbound);
        let run_b_real = "test-96bb1111-2222-4333-8444-bbbbbbbbbbbb";
        let dir_b_real = write_ordinary_focused_run(&worktree, &turn.session_id, run_b_real);

        // B starts an ordinary focused launcher on ITEM without pre-binding any
        // RUN directory, then closes early before its `turn/start` reply.
        let (gen_b, _req_b, resp_b_tx, waiter_b_done) =
            make_start_turn(&turn, &runtime, &pending, &worktree_cwd, "Turn B R10 M1");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({ "method": "turn/started", "params": { "threadId": THREAD, "turn": {} } }),
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": FOCUSED_CMD },
                }
            }),
        );
        turn.wait_for_snapshots();
        let exec_b = find_obs_id_for_gen(&turn, ITEM, gen_b);
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({ "method": "turn/completed", "params": { "threadId": THREAD, "turn": { "status": "completed" } } }),
        );

        // 4 unrelated early-closed turns fill the 4-slot closed-queue index and
        // push `closed_queues_overflow` to 1 while B remains the sole open
        // earlier execution on ITEM.
        let mut overflow_waiters = Vec::new();
        for idx in 0..4 {
            let (_gen, _req, tx, done) = make_start_turn(
                &turn,
                &runtime,
                &pending,
                &worktree_cwd,
                &format!("Unrelated early close {idx}"),
            );
            send_codex_msg(
                &turn,
                &runtime,
                &pending,
                &json!({ "method": "turn/started", "params": { "threadId": THREAD, "turn": {} } }),
            );
            send_codex_msg(
                &turn,
                &runtime,
                &pending,
                &json!({ "method": "turn/completed", "params": { "threadId": THREAD, "turn": { "status": "completed" } } }),
            );
            overflow_waiters.push((tx, done));
        }

        // Provisional C reuses ITEM and parks an unknown-tagged terminal with
        // an UNBOUND `RUN <dir_unbound>` directory.
        let (gen_c, _req_c, resp_c_tx, waiter_c_done) =
            make_start_turn(&turn, &runtime, &pending, &worktree_cwd, "Turn C R10 M1");
        {
            let sessions = runtime.sessions.lock().unwrap();
            let shared = sessions.get(&turn.session_id).unwrap();
            assert_eq!(shared.launch_calls.retained_closed_queue_count(), (4, 1));
        }
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({ "method": "turn/started", "params": { "threadId": THREAD, "turn": {} } }),
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": FOCUSED_CMD },
                }
            }),
        );
        turn.wait_for_snapshots();
        let exec_c = find_obs_id_for_gen(&turn, ITEM, gen_c);
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-m1-unproven",
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": FOCUSED_CMD,
                        "status": "completed",
                        "exitCode": 0,
                        "aggregatedOutput": format!("RUN {}\nPASS {run_unbound} exit=0\nresults: {}/results.json\n", dir_unbound.display(), dir_unbound.display()),
                    },
                }
            }),
        );

        // C confirms "turn-m1-c": overflow forces the bound-only fallback,
        // which MUST reject the unbound RUN and leave B completely unchanged.
        resp_c_tx
            .send(Ok(json!({ "turn": { "id": "turn-m1-c" } })))
            .expect("send C reply");
        recv_within_guard(&waiter_c_done, "R10 M1 C reply").expect("C waiter should complete");
        wait_for_carried_snapshots(&turn);
        {
            let inner = turn.state.inner.lock().unwrap();
            let obs_b = &inner.test_run_observations[&exec_b];
            assert_eq!(
                obs_b.summary.state,
                TestRunState::Running,
                "overflow fallback must refuse an unbound RUN locator and keep B Running"
            );
            assert!(obs_b.summary.ended_at.is_none());
            assert!(obs_b.artifact.is_none());
            assert_eq!(
                inner.test_run_observations[&exec_c].summary.state,
                TestRunState::Running
            );
        }
        assert!(!turn.state.has_consumed_codex_terminal_for_turn(
            &turn.session_id,
            &rt_token,
            Some(gen_b),
            ITEM
        ));
        assert!(turn.record(|record| {
            record.engram.carried_checks.iter().any(|carried| {
                carried.execution_id.as_deref() == Some(exec_b.as_str())
                    && carried.check.end.is_none()
            })
        }));

        // B now confirms "turn-m1-b" and delivers its own valid terminal -> B
        // settles Passed once, while C remains Running.
        resp_b_tx
            .send(Ok(json!({ "turn": { "id": "turn-m1-b" } })))
            .expect("send B reply");
        recv_within_guard(&waiter_b_done, "R10 M1 B reply").expect("B waiter should complete");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-m1-b",
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": FOCUSED_CMD,
                        "status": "completed",
                        "exitCode": 0,
                        "aggregatedOutput": format!("RUN {}\nPASS {run_b_real} exit=0\nresults: {}/results.json\n", dir_b_real.display(), dir_b_real.display()),
                    },
                }
            }),
        );
        wait_for_carried_snapshots(&turn);
        {
            let inner = turn.state.inner.lock().unwrap();
            let obs_b = &inner.test_run_observations[&exec_b];
            assert_eq!(obs_b.summary.state, TestRunState::Passed);
            assert!(obs_b.summary.ended_at.is_some());
            assert_eq!(
                inner.test_run_observations[&exec_c].summary.state,
                TestRunState::Running
            );
        }
        assert!(turn.state.has_consumed_codex_terminal_for_turn(
            &turn.session_id,
            &rt_token,
            Some(gen_b),
            ITEM
        ));
        assert!(turn.record(|record| {
            record.engram.carried_checks.iter().any(|carried| {
                carried.execution_id.as_deref() == Some(exec_b.as_str())
                    && carried.check.end.is_some()
            })
        }));

        for (idx, (tx, done)) in overflow_waiters.into_iter().enumerate() {
            tx.send(Ok(
                json!({ "turn": { "id": format!("turn-m1-other-{idx}") } }),
            ))
            .expect("send unrelated overflow reply");
            recv_within_guard(&done, "R10 M1 unrelated overflow reply")
                .expect("unrelated overflow waiter should complete");
        }
    }

    // 4d. R10 M2a: When C closes early (`ID-less turn/completed`) before C's
    //     `turn/start` reply, an active successor D starts on ITEM, and B's
    //     retained closed queue is full, C's `closed = true` replay MUST settle
    //     ONLY pre-bound B via its exact RUN locator once (even after B's later
    //     reply and duplicate terminal), leaving C and active successor D with
    //     zero side effects.
    {
        let (turn, worktree) = two_turns("ordinary-reuse-r10-m2-closed-c-bound-run");
        turn.finish();
        let worktree_cwd = cwd(&worktree);
        let runtime = shared_runtime(&turn);
        let pending: CodexPendingRequestMap = Arc::new(Mutex::new(HashMap::new()));
        let rt_token = RuntimeToken::Codex(runtime.runtime_id.clone());

        let run_b = "test-97aa1111-2222-4333-8444-aaaaaaaaaaaa";

        let (gen_b, req_b, resp_b_tx, waiter_b_done) =
            make_start_turn(&turn, &runtime, &pending, &worktree_cwd, "Turn B R10 M2a");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({ "method": "turn/started", "params": { "threadId": THREAD, "turn": {} } }),
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": FOCUSED_CMD },
                }
            }),
        );
        turn.wait_for_snapshots();
        let exec_b = find_obs_id_for_gen(&turn, ITEM, gen_b);
        let obs_b_started_at = obs_started_at(&turn, &exec_b);
        let dir_b =
            write_ordinary_focused_run_at(&worktree, &turn.session_id, run_b, &obs_b_started_at);
        turn.state.observe_test_command_artifact(
            &turn.session_id,
            &EngramObservationProvenance::Runtime {
                token: rt_token.clone(),
                turn_generation: gen_b,
            },
            ITEM,
            FOCUSED_CMD,
            &format!("RUN {}\n", dir_b.display()),
            false,
        );
        assert_obs_bound_run(&turn, &exec_b, run_b);
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({ "method": "turn/completed", "params": { "threadId": THREAD, "turn": { "status": "completed" } } }),
        );

        // Provisional C starts on ITEM, parks B's exact pre-bound RUN terminal,
        // and then C closes early BEFORE C's `turn/start` reply arrives.
        let (gen_c, _req_c, resp_c_tx, waiter_c_done) =
            make_start_turn(&turn, &runtime, &pending, &worktree_cwd, "Turn C R10 M2a");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({ "method": "turn/started", "params": { "threadId": THREAD, "turn": {} } }),
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": FOCUSED_CMD },
                }
            }),
        );
        turn.wait_for_snapshots();
        let exec_c = find_obs_id_for_gen(&turn, ITEM, gen_c);
        let b_terminal_frame = json!({
            "method": "item/completed",
            "params": {
                "threadId": THREAD,
                "turnId": "turn-m2a-b",
                "item": {
                    "type": "commandExecution",
                    "id": ITEM,
                    "cwd": worktree_cwd,
                    "command": FOCUSED_CMD,
                    "status": "completed",
                    "exitCode": 0,
                    "aggregatedOutput": format!("RUN {}\nPASS {run_b} exit=0\nresults: {}/results.json\n", dir_b.display(), dir_b.display()),
                },
            }
        });
        send_codex_msg(&turn, &runtime, &pending, &b_terminal_frame);
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({ "method": "turn/completed", "params": { "threadId": THREAD, "turn": { "status": "completed" } } }),
        );

        // Active successor D starts on ITEM and confirms its own turn ID.
        let (gen_d, _req_d, resp_d_tx, waiter_d_done) =
            make_start_turn(&turn, &runtime, &pending, &worktree_cwd, "Turn D R10 M2a");
        resp_d_tx
            .send(Ok(json!({ "turn": { "id": "turn-m2a-d" } })))
            .expect("send D reply");
        recv_within_guard(&waiter_d_done, "R10 M2a D reply").expect("D waiter should complete");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({ "method": "turn/started", "params": { "threadId": THREAD, "turn": { "id": "turn-m2a-d" } } }),
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-m2a-d",
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": FOCUSED_CMD },
                }
            }),
        );
        turn.wait_for_snapshots();
        let exec_d = find_obs_id_for_gen(&turn, ITEM, gen_d);

        // Fill B's retained closed queue to the handoff limit.
        {
            let sessions = runtime.sessions.lock().unwrap();
            let shared = sessions.get(&turn.session_id).unwrap();
            assert!(
                shared
                    .launch_calls
                    .push_dummy_closed_frames_to_handoff_limit_for_test(&req_b)
            );
        }

        // C's delayed reply triggers `closed = true` replay of C.
        resp_c_tx
            .send(Ok(json!({ "turn": { "id": "turn-m2a-c" } })))
            .expect("send C reply");
        recv_within_guard(&waiter_c_done, "R10 M2a C reply").expect("C waiter should complete");
        wait_for_carried_snapshots(&turn);
        let ended_at_b = {
            let inner = turn.state.inner.lock().unwrap();
            let obs_b = &inner.test_run_observations[&exec_b];
            assert_eq!(
                obs_b.summary.state,
                TestRunState::Passed,
                "closed replay of C with full B queue must settle pre-bound B via exact RUN"
            );
            assert!(obs_b.summary.ended_at.is_some());
            assert_eq!(
                inner.test_run_observations[&exec_c].summary.state,
                TestRunState::Running
            );
            assert!(
                inner.test_run_observations[&exec_c]
                    .summary
                    .ended_at
                    .is_none()
            );
            assert_eq!(
                inner.test_run_observations[&exec_d].summary.state,
                TestRunState::Running
            );
            assert!(
                inner.test_run_observations[&exec_d]
                    .summary
                    .ended_at
                    .is_none()
            );
            obs_b.summary.ended_at.clone()
        };
        assert!(turn.state.has_consumed_codex_terminal_for_turn(
            &turn.session_id,
            &rt_token,
            Some(gen_b),
            ITEM
        ));
        assert!(!turn.state.has_consumed_codex_terminal_for_turn(
            &turn.session_id,
            &rt_token,
            Some(gen_c),
            ITEM
        ));
        assert!(!turn.state.has_consumed_codex_terminal_for_turn(
            &turn.session_id,
            &rt_token,
            Some(gen_d),
            ITEM
        ));
        assert!(turn.record(|record| {
            record
                .engram
                .active_turn_checks
                .iter()
                .any(|check| check.key == ITEM && check.end.is_none())
                && record.engram.carried_checks.iter().any(|carried| {
                    carried.execution_id.as_deref() == Some(exec_b.as_str())
                        && carried.check.end.is_some()
                })
        }));
        assert_eq!(running_exec_ids(&turn, ITEM), vec![Some(exec_c.clone())]);

        // B's later reply and any duplicate terminal must not double-settle B
        // or disturb C or active successor D.
        resp_b_tx
            .send(Ok(json!({ "turn": { "id": "turn-m2a-b" } })))
            .expect("send B reply");
        recv_within_guard(&waiter_b_done, "R10 M2a B reply").expect("B waiter should complete");
        send_codex_msg(&turn, &runtime, &pending, &b_terminal_frame);
        wait_for_carried_snapshots(&turn);
        {
            let inner = turn.state.inner.lock().unwrap();
            assert_eq!(
                inner.test_run_observations[&exec_b].summary.state,
                TestRunState::Passed
            );
            assert_eq!(
                inner.test_run_observations[&exec_b].summary.ended_at,
                ended_at_b
            );
            assert_eq!(
                inner.test_run_observations[&exec_c].summary.state,
                TestRunState::Running
            );
            assert_eq!(
                inner.test_run_observations[&exec_d].summary.state,
                TestRunState::Running
            );
        }
        assert!(!turn.state.has_consumed_codex_terminal_for_turn(
            &turn.session_id,
            &rt_token,
            Some(gen_c),
            ITEM
        ));
        assert!(!turn.state.has_consumed_codex_terminal_for_turn(
            &turn.session_id,
            &rt_token,
            Some(gen_d),
            ITEM
        ));
    }

    // 4e. R10 M2b: Closed replay of C with full B queue MUST still refuse an
    //     UNBOUND `RUN <dir>`, leaving B, C, and active successor D untouched.
    {
        let (turn, worktree) = two_turns("ordinary-reuse-r10-m2-closed-c-unbound-run");
        turn.finish();
        let worktree_cwd = cwd(&worktree);
        let runtime = shared_runtime(&turn);
        let pending: CodexPendingRequestMap = Arc::new(Mutex::new(HashMap::new()));
        let rt_token = RuntimeToken::Codex(runtime.runtime_id.clone());

        let run_unbound = "test-97bb1111-2222-4333-8444-bbbbbbbbbbbb";
        let dir_unbound = write_ordinary_focused_run(&worktree, &turn.session_id, run_unbound);

        let (gen_b, req_b, resp_b_tx, waiter_b_done) =
            make_start_turn(&turn, &runtime, &pending, &worktree_cwd, "Turn B R10 M2b");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({ "method": "turn/started", "params": { "threadId": THREAD, "turn": {} } }),
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": FOCUSED_CMD },
                }
            }),
        );
        turn.wait_for_snapshots();
        let exec_b = find_obs_id_for_gen(&turn, ITEM, gen_b);
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({ "method": "turn/completed", "params": { "threadId": THREAD, "turn": { "status": "completed" } } }),
        );

        let (gen_c, _req_c, resp_c_tx, waiter_c_done) =
            make_start_turn(&turn, &runtime, &pending, &worktree_cwd, "Turn C R10 M2b");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({ "method": "turn/started", "params": { "threadId": THREAD, "turn": {} } }),
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": FOCUSED_CMD },
                }
            }),
        );
        turn.wait_for_snapshots();
        let exec_c = find_obs_id_for_gen(&turn, ITEM, gen_c);
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-m2b-b",
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": FOCUSED_CMD,
                        "status": "completed",
                        "exitCode": 0,
                        "aggregatedOutput": format!("RUN {}\nPASS {run_unbound} exit=0\nresults: {}/results.json\n", dir_unbound.display(), dir_unbound.display()),
                    },
                }
            }),
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({ "method": "turn/completed", "params": { "threadId": THREAD, "turn": { "status": "completed" } } }),
        );

        let (gen_d, _req_d, resp_d_tx, waiter_d_done) =
            make_start_turn(&turn, &runtime, &pending, &worktree_cwd, "Turn D R10 M2b");
        resp_d_tx
            .send(Ok(json!({ "turn": { "id": "turn-m2b-d" } })))
            .expect("send D reply");
        recv_within_guard(&waiter_d_done, "R10 M2b D reply").expect("D waiter should complete");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({ "method": "turn/started", "params": { "threadId": THREAD, "turn": { "id": "turn-m2b-d" } } }),
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-m2b-d",
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": FOCUSED_CMD },
                }
            }),
        );
        turn.wait_for_snapshots();
        let exec_d = find_obs_id_for_gen(&turn, ITEM, gen_d);

        {
            let sessions = runtime.sessions.lock().unwrap();
            let shared = sessions.get(&turn.session_id).unwrap();
            assert!(
                shared
                    .launch_calls
                    .push_dummy_closed_frames_to_handoff_limit_for_test(&req_b)
            );
        }

        resp_c_tx
            .send(Ok(json!({ "turn": { "id": "turn-m2b-c" } })))
            .expect("send C reply");
        recv_within_guard(&waiter_c_done, "R10 M2b C reply").expect("C waiter should complete");
        wait_for_carried_snapshots(&turn);
        {
            let inner = turn.state.inner.lock().unwrap();
            let obs_b = &inner.test_run_observations[&exec_b];
            assert_eq!(
                obs_b.summary.state,
                TestRunState::Running,
                "closed replay of C must refuse an unbound RUN locator"
            );
            assert!(obs_b.summary.ended_at.is_none());
            assert!(obs_b.artifact.is_none());
            assert_eq!(
                inner.test_run_observations[&exec_c].summary.state,
                TestRunState::Running
            );
            assert_eq!(
                inner.test_run_observations[&exec_d].summary.state,
                TestRunState::Running
            );
        }
        assert!(!turn.state.has_consumed_codex_terminal_for_turn(
            &turn.session_id,
            &rt_token,
            Some(gen_b),
            ITEM
        ));
        assert!(!turn.state.has_consumed_codex_terminal_for_turn(
            &turn.session_id,
            &rt_token,
            Some(gen_c),
            ITEM
        ));
        assert!(!turn.state.has_consumed_codex_terminal_for_turn(
            &turn.session_id,
            &rt_token,
            Some(gen_d),
            ITEM
        ));

        resp_b_tx
            .send(Ok(json!({ "turn": { "id": "turn-m2b-b" } })))
            .expect("send B reply");
        recv_within_guard(&waiter_b_done, "R10 M2b B reply").expect("B waiter should complete");
    }

    // 4f. R11 M1: Pre-bound earlier ordinary B whose native tag aged out of
    //     BOTH bounded turn caches (`retired_turn_ids` cap 32 and
    //     `codex_turn_generations` cap 256), followed by early-closed C (sole
    //     retained closed candidate) and provisional D parking B's tagged
    //     terminal:
    //     - (a) Pre-bound before D's reply: D's replay settles B once via the
    //       bound-only resolver BEFORE speculative `D -> C` handoff; C's later
    //       different reply leaves C and D untouched.
    //     - (b) Speculatively handed off `D -> C` while B is still unbound,
    //       then B pre-binds before C's mismatched reply: `handed_off_from_successor`
    //       blocks re-queueing but still lets C's replay run the bound-only
    //       resolver and settle ONLY B once, leaving C and D untouched.
    //     - (c) Unbound control: if B stays unbound when C confirms a different
    //       tag, the handed-off frame is dropped without credit and B/C/D all
    //       stay Running untouched.
    for mode in [
        "prebound_before_d",
        "bound_before_c_reply",
        "unbound_control",
    ] {
        let (turn, worktree) = two_turns(&format!("ordinary-reuse-r11-m1-{mode}"));
        turn.finish();
        let worktree_cwd = cwd(&worktree);
        let runtime = shared_runtime(&turn);
        let pending: CodexPendingRequestMap = Arc::new(Mutex::new(HashMap::new()));
        let rt_token = RuntimeToken::Codex(runtime.runtime_id.clone());

        let run_b = match mode {
            "prebound_before_d" => "test-98aa1111-2222-4333-8444-aaaaaaaaaaaa",
            "bound_before_c_reply" => "test-98bb1111-2222-4333-8444-bbbbbbbbbbbb",
            _ => "test-98cc1111-2222-4333-8444-cccccccccccc",
        };

        // Turn B: confirmed native turn ID, starts ordinary launcher on ITEM,
        // closes while launcher is still Running (carried).
        let (gen_b, _req_b, resp_b_tx, waiter_b_done) =
            make_start_turn(&turn, &runtime, &pending, &worktree_cwd, "Turn B R11 M1");
        resp_b_tx
            .send(Ok(json!({ "turn": { "id": "turn-r11-m1-b" } })))
            .expect("send B reply");
        recv_within_guard(&waiter_b_done, "R11 M1 B reply").expect("B waiter should complete");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({ "method": "turn/started", "params": { "threadId": THREAD, "turn": { "id": "turn-r11-m1-b" } } }),
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-r11-m1-b",
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": FOCUSED_CMD },
                }
            }),
        );
        turn.wait_for_snapshots();
        let exec_b = find_obs_id_for_gen(&turn, ITEM, gen_b);
        let obs_b_started_at = obs_started_at(&turn, &exec_b);
        let dir_b =
            write_ordinary_focused_run_at(&worktree, &turn.session_id, run_b, &obs_b_started_at);
        if mode == "prebound_before_d" {
            turn.state.observe_test_command_artifact(
                &turn.session_id,
                &EngramObservationProvenance::Runtime {
                    token: rt_token.clone(),
                    turn_generation: gen_b,
                },
                ITEM,
                FOCUSED_CMD,
                &format!("RUN {}\n", dir_b.display()),
                false,
            );
            assert_obs_bound_run(&turn, &exec_b, run_b);
        }
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({ "method": "turn/completed", "params": { "threadId": THREAD, "turn": { "id": "turn-r11-m1-b", "status": "completed" } } }),
        );

        // Age "turn-r11-m1-b" out of BOTH bounded turn caches (`retired_turn_ids`
        // cap 32 and `codex_turn_generations` cap 256) via ordinary turn events.
        for idx in 0..260u64 {
            let tid = format!("turn-r11-m1-age-{idx}");
            turn.state.note_codex_turn_and_command_cwd(
                &turn.session_id,
                &rt_token,
                10_000 + idx,
                Some(&tid),
                None,
                None,
            );
            if idx < 40 {
                let mut sessions = runtime.sessions.lock().unwrap();
                let shared = sessions.get_mut(&turn.session_id).unwrap();
                shared.retired_turn_ids.push_back((THREAD.to_owned(), tid));
                while shared.retired_turn_ids.len() > 32 {
                    shared.retired_turn_ids.pop_front();
                }
            }
        }
        {
            let sessions = runtime.sessions.lock().unwrap();
            let shared = sessions.get(&turn.session_id).unwrap();
            assert!(
                !shared
                    .retired_turn_ids
                    .iter()
                    .any(|(_, id)| id == "turn-r11-m1-b")
            );
        }
        assert!(!turn.state.codex_turn_id_known_earlier_generation(
            &turn.session_id,
            &rt_token,
            "turn-r11-m1-b",
            None
        ));

        // Early-close C on the same ITEM (sole retained closed candidate).
        let (gen_c, _req_c, resp_c_tx, waiter_c_done) =
            make_start_turn(&turn, &runtime, &pending, &worktree_cwd, "Turn C R11 M1");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({ "method": "turn/started", "params": { "threadId": THREAD, "turn": {} } }),
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": FOCUSED_CMD },
                }
            }),
        );
        turn.wait_for_snapshots();
        let exec_c = find_obs_id_for_gen(&turn, ITEM, gen_c);
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({ "method": "turn/completed", "params": { "threadId": THREAD, "turn": { "status": "completed" } } }),
        );

        // Provisional D starts on ITEM and parks B's aged-tag terminal.
        let (gen_d, _req_d, resp_d_tx, waiter_d_done) =
            make_start_turn(&turn, &runtime, &pending, &worktree_cwd, "Turn D R11 M1");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({ "method": "turn/started", "params": { "threadId": THREAD, "turn": {} } }),
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": FOCUSED_CMD },
                }
            }),
        );
        turn.wait_for_snapshots();
        let exec_d = find_obs_id_for_gen(&turn, ITEM, gen_d);
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-r11-m1-b",
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": FOCUSED_CMD,
                        "status": "completed",
                        "exitCode": 0,
                        "aggregatedOutput": format!("RUN {}\nPASS {run_b} exit=0\nresults: {}/results.json\n", dir_b.display(), dir_b.display()),
                    },
                }
            }),
        );

        // D confirms "turn-r11-m1-d".
        resp_d_tx
            .send(Ok(json!({ "turn": { "id": "turn-r11-m1-d" } })))
            .expect("send D reply");
        recv_within_guard(&waiter_d_done, "R11 M1 D reply").expect("D waiter should complete");
        wait_for_carried_snapshots(&turn);
        let ended_at_after_d = {
            let inner = turn.state.inner.lock().unwrap();
            if mode == "prebound_before_d" {
                assert_eq!(
                    inner.test_run_observations[&exec_b].summary.state,
                    TestRunState::Passed,
                    "pre-bound B must settle on D's reply BEFORE speculative D->C handoff"
                );
                assert!(
                    inner.test_run_observations[&exec_b]
                        .summary
                        .ended_at
                        .is_some()
                );
            } else {
                assert_eq!(
                    inner.test_run_observations[&exec_b].summary.state,
                    TestRunState::Running,
                    "unbound B must stay Running on D's reply ({mode})"
                );
                assert!(
                    inner.test_run_observations[&exec_b]
                        .summary
                        .ended_at
                        .is_none()
                );
            }
            assert_eq!(
                inner.test_run_observations[&exec_c].summary.state,
                TestRunState::Running
            );
            assert_eq!(
                inner.test_run_observations[&exec_d].summary.state,
                TestRunState::Running
            );
            inner.test_run_observations[&exec_b]
                .summary
                .ended_at
                .clone()
        };

        if mode == "bound_before_c_reply" {
            // B pre-binds its RUN directory after D speculatively handed off
            // the frame to C, before C's mismatched reply arrives.
            turn.state.observe_test_command_artifact(
                &turn.session_id,
                &EngramObservationProvenance::Runtime {
                    token: rt_token.clone(),
                    turn_generation: gen_b,
                },
                ITEM,
                FOCUSED_CMD,
                &format!("RUN {}\n", dir_b.display()),
                false,
            );
            assert_obs_bound_run(&turn, &exec_b, run_b);
        }

        // C confirms a DIFFERENT tag ("turn-r11-m1-c").
        resp_c_tx
            .send(Ok(json!({ "turn": { "id": "turn-r11-m1-c" } })))
            .expect("send C reply");
        recv_within_guard(&waiter_c_done, "R11 M1 C reply").expect("C waiter should complete");
        wait_for_carried_snapshots(&turn);
        {
            let inner = turn.state.inner.lock().unwrap();
            let obs_b = &inner.test_run_observations[&exec_b];
            if mode == "unbound_control" {
                assert_eq!(
                    obs_b.summary.state,
                    TestRunState::Running,
                    "unbound RUN control must stay Running even after C's mismatched reply"
                );
                assert!(obs_b.summary.ended_at.is_none());
                assert!(obs_b.artifact.is_none());
            } else {
                assert_eq!(
                    obs_b.summary.state,
                    TestRunState::Passed,
                    "pre-bound B must settle once ({mode})"
                );
                assert!(obs_b.summary.ended_at.is_some());
                if mode == "prebound_before_d" {
                    assert_eq!(obs_b.summary.ended_at, ended_at_after_d);
                }
            }
            assert_eq!(
                inner.test_run_observations[&exec_c].summary.state,
                TestRunState::Running
            );
            assert!(
                inner.test_run_observations[&exec_c]
                    .summary
                    .ended_at
                    .is_none()
            );
            assert_eq!(
                inner.test_run_observations[&exec_d].summary.state,
                TestRunState::Running
            );
            assert!(
                inner.test_run_observations[&exec_d]
                    .summary
                    .ended_at
                    .is_none()
            );
        }
        assert_eq!(
            turn.state.has_consumed_codex_terminal_for_turn(
                &turn.session_id,
                &rt_token,
                Some(gen_b),
                ITEM
            ),
            mode != "unbound_control"
        );
        assert!(!turn.state.has_consumed_codex_terminal_for_turn(
            &turn.session_id,
            &rt_token,
            Some(gen_c),
            ITEM
        ));
        assert!(!turn.state.has_consumed_codex_terminal_for_turn(
            &turn.session_id,
            &rt_token,
            Some(gen_d),
            ITEM
        ));
        assert!(turn.record(|record| {
            record
                .engram
                .active_turn_checks
                .iter()
                .any(|check| check.key == ITEM && check.end.is_none())
                && record.engram.carried_checks.iter().any(|carried| {
                    carried.execution_id.as_deref() == Some(exec_b.as_str())
                        && carried.check.end.is_some() == (mode != "unbound_control")
                })
        }));
    }

    // 4g. R12 Codex M1: `finish_failed_request` uses the exact same bound-only
    //     earlier-owner resolver before discarding frames on `turn/start`
    //     refusal:
    //     - (a) `c_refusal_bound`: D confirms and hands B's frame to early-closed
    //       C while B is unbound; B then binds exact `RUN`, and C receives a
    //       JSON-RPC refusal -> ONLY B settles Passed once (carried check ended,
    //       overlap marker removed), C and D stay untouched.
    //     - (b) `c_refusal_unbound`: same refusal when B remains unbound ->
    //       zero credit, B stays Running with open carried check and marker.
    //     - (c) `d_refusal_no_queue_bound`: aged-out pre-bound B with NO
    //       eligible closed handoff queue; provisional D parks B's tagged
    //       terminal and D's `turn/start` is refused -> ONLY B settles Passed
    //       once, D stays untouched.
    //     - (d) `d_refusal_no_queue_unbound`: same D refusal when B is unbound
    //       -> zero credit, B stays Running untouched.
    for mode in [
        "c_refusal_bound",
        "c_refusal_unbound",
        "d_refusal_no_queue_bound",
        "d_refusal_no_queue_unbound",
    ] {
        let is_c_refusal = mode.starts_with("c_refusal");
        let is_bound = mode.ends_with("_bound");
        let (turn, worktree) = two_turns(&format!("ordinary-reuse-r12-m1-{mode}"));
        turn.finish();
        let worktree_cwd = cwd(&worktree);
        let runtime = shared_runtime(&turn);
        let pending: CodexPendingRequestMap = Arc::new(Mutex::new(HashMap::new()));
        let rt_token = RuntimeToken::Codex(runtime.runtime_id.clone());

        let run_b = match mode {
            "c_refusal_bound" => "test-99aa1111-2222-4333-8444-aaaaaaaaaaaa",
            "c_refusal_unbound" => "test-99bb1111-2222-4333-8444-bbbbbbbbbbbb",
            "d_refusal_no_queue_bound" => "test-99cc1111-2222-4333-8444-cccccccccccc",
            _ => "test-99dd1111-2222-4333-8444-dddddddddddd",
        };

        // Turn B: confirmed native turn ID, starts ordinary launcher on ITEM,
        // closes while launcher stays Running (carried).
        let (gen_b, _req_b, resp_b_tx, waiter_b_done) =
            make_start_turn(&turn, &runtime, &pending, &worktree_cwd, "Turn B R12 M1");
        resp_b_tx
            .send(Ok(json!({ "turn": { "id": "turn-r12-m1-b" } })))
            .expect("send B reply");
        recv_within_guard(&waiter_b_done, "R12 M1 B reply").expect("B waiter should complete");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({ "method": "turn/started", "params": { "threadId": THREAD, "turn": { "id": "turn-r12-m1-b" } } }),
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-r12-m1-b",
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": FOCUSED_CMD },
                }
            }),
        );
        turn.wait_for_snapshots();
        let exec_b = find_obs_id_for_gen(&turn, ITEM, gen_b);
        let obs_b_started_at = obs_started_at(&turn, &exec_b);
        let dir_b =
            write_ordinary_focused_run_at(&worktree, &turn.session_id, run_b, &obs_b_started_at);
        if !is_c_refusal && is_bound {
            turn.state.observe_test_command_artifact(
                &turn.session_id,
                &EngramObservationProvenance::Runtime {
                    token: rt_token.clone(),
                    turn_generation: gen_b,
                },
                ITEM,
                FOCUSED_CMD,
                &format!("RUN {}\n", dir_b.display()),
                false,
            );
            assert_obs_bound_run(&turn, &exec_b, run_b);
        }
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({ "method": "turn/completed", "params": { "threadId": THREAD, "turn": { "id": "turn-r12-m1-b", "status": "completed" } } }),
        );

        // Age "turn-r12-m1-b" out of both bounded turn caches.
        for idx in 0..260u64 {
            let tid = format!("turn-r12-m1-age-{idx}");
            turn.state.note_codex_turn_and_command_cwd(
                &turn.session_id,
                &rt_token,
                20_000 + idx,
                Some(&tid),
                None,
                None,
            );
            if idx < 40 {
                let mut sessions = runtime.sessions.lock().unwrap();
                let shared = sessions.get_mut(&turn.session_id).unwrap();
                shared.retired_turn_ids.push_back((THREAD.to_owned(), tid));
                while shared.retired_turn_ids.len() > 32 {
                    shared.retired_turn_ids.pop_front();
                }
            }
        }

        let mut c_state = None;
        if is_c_refusal {
            let (gen_c, _req_c, resp_c_tx, waiter_c_done) =
                make_start_turn(&turn, &runtime, &pending, &worktree_cwd, "Turn C R12 M1");
            send_codex_msg(
                &turn,
                &runtime,
                &pending,
                &json!({ "method": "turn/started", "params": { "threadId": THREAD, "turn": {} } }),
            );
            send_codex_msg(
                &turn,
                &runtime,
                &pending,
                &json!({
                    "method": "item/started",
                    "params": {
                        "threadId": THREAD,
                        "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": FOCUSED_CMD },
                    }
                }),
            );
            turn.wait_for_snapshots();
            let exec_c = find_obs_id_for_gen(&turn, ITEM, gen_c);
            send_codex_msg(
                &turn,
                &runtime,
                &pending,
                &json!({ "method": "turn/completed", "params": { "threadId": THREAD, "turn": { "status": "completed" } } }),
            );
            c_state = Some((gen_c, exec_c, resp_c_tx, waiter_c_done));
        }

        // Provisional D starts on ITEM and parks B's aged-tag terminal.
        let (gen_d, _req_d, resp_d_tx, waiter_d_done) =
            make_start_turn(&turn, &runtime, &pending, &worktree_cwd, "Turn D R12 M1");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({ "method": "turn/started", "params": { "threadId": THREAD, "turn": {} } }),
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": FOCUSED_CMD },
                }
            }),
        );
        turn.wait_for_snapshots();
        let exec_d = find_obs_id_for_gen(&turn, ITEM, gen_d);
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-r12-m1-b",
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": FOCUSED_CMD,
                        "status": "completed",
                        "exitCode": 0,
                        "aggregatedOutput": format!("RUN {}\nPASS {run_b} exit=0\nresults: {}/results.json\n", dir_b.display(), dir_b.display()),
                    },
                }
            }),
        );

        if let Some((gen_c, exec_c, resp_c_tx, waiter_c_done)) = c_state {
            // D confirms -> hands off to C while B is still unbound.
            resp_d_tx
                .send(Ok(json!({ "turn": { "id": "turn-r12-m1-d" } })))
                .expect("send D reply");
            recv_within_guard(&waiter_d_done, "R12 M1 D reply").expect("D waiter should complete");
            assert_eq!(
                turn.state.inner.lock().unwrap().test_run_observations[&exec_b]
                    .summary
                    .state,
                TestRunState::Running
            );
            if is_bound {
                turn.state.observe_test_command_artifact(
                    &turn.session_id,
                    &EngramObservationProvenance::Runtime {
                        token: rt_token.clone(),
                        turn_generation: gen_b,
                    },
                    ITEM,
                    FOCUSED_CMD,
                    &format!("RUN {}\n", dir_b.display()),
                    false,
                );
                assert_obs_bound_run(&turn, &exec_b, run_b);
            }
            // C receives a JSON-RPC refusal -> `finish_failed_request`.
            resp_c_tx
                .send(Err(CodexResponseError::JsonRpc(
                    "turn/start refused for C".to_owned(),
                )))
                .expect("send C refusal");
            recv_within_guard(&waiter_c_done, "R12 M1 C refusal")
                .expect("C refusal waiter should complete");
            wait_for_carried_snapshots(&turn);
            {
                let inner = turn.state.inner.lock().unwrap();
                assert_eq!(
                    inner.test_run_observations[&exec_c].summary.state,
                    TestRunState::Running
                );
                assert!(
                    inner.test_run_observations[&exec_c]
                        .summary
                        .ended_at
                        .is_none()
                );
            }
            assert!(!turn.state.has_consumed_codex_terminal_for_turn(
                &turn.session_id,
                &rt_token,
                Some(gen_c),
                ITEM
            ));
        } else {
            // D itself receives a JSON-RPC refusal with no eligible closed queue.
            resp_d_tx
                .send(Err(CodexResponseError::JsonRpc(
                    "turn/start refused for D".to_owned(),
                )))
                .expect("send D refusal");
            recv_within_guard(&waiter_d_done, "R12 M1 D refusal")
                .expect("D refusal waiter should complete");
            wait_for_carried_snapshots(&turn);
        }

        {
            let inner = turn.state.inner.lock().unwrap();
            let obs_b = &inner.test_run_observations[&exec_b];
            if is_bound {
                assert_eq!(
                    obs_b.summary.state,
                    TestRunState::Passed,
                    "refusal must settle pre-bound B via bound-only resolver ({mode})"
                );
                assert!(obs_b.summary.ended_at.is_some());
            } else {
                assert_eq!(
                    obs_b.summary.state,
                    TestRunState::Running,
                    "refusal must NOT settle unbound B ({mode})"
                );
                assert!(obs_b.summary.ended_at.is_none());
                assert!(obs_b.artifact.is_none());
            }
            if is_c_refusal {
                assert_eq!(
                    inner.test_run_observations[&exec_d].summary.state,
                    TestRunState::Running
                );
                assert!(
                    inner.test_run_observations[&exec_d]
                        .summary
                        .ended_at
                        .is_none()
                );
            } else {
                assert_ne!(
                    inner.test_run_observations[&exec_d].summary.state,
                    TestRunState::Passed,
                    "refused D must never receive B's Passed verdict ({mode})"
                );
            }
        }
        assert_eq!(
            turn.state.has_consumed_codex_terminal_for_turn(
                &turn.session_id,
                &rt_token,
                Some(gen_b),
                ITEM
            ),
            is_bound
        );
        assert!(!turn.state.has_consumed_codex_terminal_for_turn(
            &turn.session_id,
            &rt_token,
            Some(gen_d),
            ITEM
        ));
        assert_eq!(
            running_exec_ids(&turn, ITEM).contains(&Some(exec_b.clone())),
            !is_bound,
            "B's overlap marker must clear iff pre-bound B settled ({mode})"
        );
        assert!(turn.record(|record| {
            record.engram.carried_checks.iter().any(|carried| {
                carried.execution_id.as_deref() == Some(exec_b.as_str())
                    && carried.check.end.is_some() == is_bound
            })
        }));
    }

    // 4h. R12 Claude M1: Contradictory `RUN` terminal (two distinct RUN dirs,
    //     both uncompacted and >64 KiB compacted) for early-closed C arriving
    //     while D is provisional:
    //     - D confirms -> contradictory frame is NOT dropped before Step 2;
    //       it is handed off `D -> C` (preserving Contradictory state across
    //       compaction), leaving D untouched.
    //     - C confirms its matching native tag -> C settles `Unknown` (never
    //       `Passed`), C's carried check ends `Unknown`, C's historical card
    //       finishes `Error`, C leaves no orphaned overlap marker, and D
    //       (including D's active check and Running card) stays untouched.
    //     - Wrong-tag control: if C confirms a DIFFERENT tag, neither C nor
    //       any foreign execution is closed.
    //     - D closed before C's reply: both C and D have running markers; C's
    //       matching reply releases only C's marker (never collision-retaining
    //       C) while keeping D's marker, observation, and Running card intact.
    //     - Earlier artifact settlement for C: when C's observation already
    //       has an artifact verdict and `ended_at` before C's reply, C's
    //       matching reply preserves that artifact verdict/timestamp/evidence
    //       while still settling C's open carry Unknown, closing C's card
    //       Error, releasing C's marker, and consuming C's terminal once.
    //     - Failed ID-less early close for C: `turn/completed` with `error`
    //       resets `recorder.command_messages`, yet the pre-reset running-card
    //       snapshot still closes C's historical card Error when C replies.
    //     - Artifact-settled C with refused carry: when C launched amid another
    //       writer (running marker installed, carry refused) and an artifact
    //       already set `ended_at`, D's reply still hands off C's terminal via
    //       the unified provider-end predicate so C's reply preserves C's
    //       artifact verdict, closes C's card Error, releases C's marker
    //       without recreating carry/credit, and leaves D untouched.
    //     - Failed ID-less early close with 16 unrelated Running cards: the
    //       read-only snapshot does not bump `mutation_stamp` and filters to
    //       eligible ordinary launcher cards before `ENGRAM_TURN_CHECK_LIMIT`,
    //       preserving C's launcher card past all 16 unrelated Running cards.
    //     - Reply-before-terminal order: when C's matching `turn/start` reply
    //       arrives BEFORE C's first contradictory terminal, live routing uses
    //       the confirmed turn fence and retained closed card to produce the
    //       exact same outcome (Unknown or preserved artifact verdict, Error
    //       card, single marker removal, D untouched, and idempotent duplicate).
    //     - Duplicate terminal after settlement is an idempotent no-op for
    //       both C and D.
    for (
        mode,
        compact_large,
        wrong_tag,
        close_d_before_c_reply,
        artifact_settles_c_before_reply,
        refuse_c_carry_via_other_writer,
        fail_c_early_close,
        seed_unrelated_running_cards,
        c_reply_before_terminal,
    ) in [
        (
            "small_matching",
            false,
            false,
            false,
            false,
            false,
            false,
            false,
            false,
        ),
        (
            "compacted_matching",
            true,
            false,
            false,
            false,
            false,
            false,
            false,
            false,
        ),
        (
            "compacted_json_overflow_matching",
            true,
            false,
            false,
            false,
            false,
            false,
            false,
            false,
        ),
        (
            "wrong_tag_refused",
            false,
            true,
            false,
            false,
            false,
            false,
            false,
            false,
        ),
        (
            "d_closed_before_c_reply",
            false,
            false,
            true,
            false,
            false,
            false,
            false,
            false,
        ),
        (
            "artifact_settled_before_c_reply",
            false,
            false,
            false,
            true,
            false,
            false,
            false,
            false,
        ),
        (
            "artifact_settled_carry_refused_before_c_reply",
            false,
            false,
            false,
            true,
            true,
            false,
            false,
            false,
        ),
        (
            "failed_early_close",
            false,
            false,
            false,
            false,
            false,
            true,
            false,
            false,
        ),
        (
            "failed_early_close_with_unrelated_running_cards",
            false,
            false,
            false,
            false,
            false,
            true,
            true,
            false,
        ),
        (
            "reply_before_terminal_active_d",
            false,
            false,
            false,
            false,
            false,
            false,
            false,
            true,
        ),
        (
            "reply_before_terminal_artifact_settled",
            false,
            false,
            false,
            true,
            false,
            false,
            false,
            true,
        ),
    ] {
        let (turn, worktree) = two_turns(&format!("ordinary-reuse-r12-claude-m1-{mode}"));
        turn.finish();
        let worktree_cwd = cwd(&worktree);
        let runtime = shared_runtime(&turn);
        let pending: CodexPendingRequestMap = Arc::new(Mutex::new(HashMap::new()));
        let rt_token = RuntimeToken::Codex(runtime.runtime_id.clone());

        let dir_1 = write_ordinary_focused_run(
            &worktree,
            &turn.session_id,
            "test-9aaa1111-2222-4333-8444-aaaaaaaaaaaa",
        );
        let dir_2 = write_ordinary_focused_run(
            &worktree,
            &turn.session_id,
            "test-9bbb1111-2222-4333-8444-bbbbbbbbbbbb",
        );

        // When exercising the carry-refused artifact-settled branch, start an
        // overlapping earlier writer in the same worktree on a distinct item ID
        // and close its turn so `engram_carry_running_codex_checks` installs C's
        // running marker while refusing C's carry.
        if refuse_c_carry_via_other_writer {
            let (_gen_w, _req_w, resp_w_tx, waiter_w_done) = make_start_turn(
                &turn,
                &runtime,
                &pending,
                &worktree_cwd,
                "Turn W overlapping writer",
            );
            resp_w_tx
                .send(Ok(json!({ "turn": { "id": "turn-other-writer" } })))
                .expect("send W reply");
            recv_within_guard(&waiter_w_done, "overlapping writer reply")
                .expect("W waiter should complete");
            send_codex_msg(
                &turn,
                &runtime,
                &pending,
                &json!({
                    "method": "turn/started",
                    "params": { "threadId": THREAD, "turn": { "id": "turn-other-writer" } },
                }),
            );
            send_codex_msg(
                &turn,
                &runtime,
                &pending,
                &json!({
                    "method": "item/started",
                    "params": {
                        "threadId": THREAD,
                        "turnId": "turn-other-writer",
                        "item": {
                            "type": "commandExecution",
                            "id": "item-other-writer",
                            "cwd": worktree_cwd,
                            "command": FOCUSED_CMD,
                        },
                    },
                }),
            );
            turn.wait_for_snapshots();
            send_codex_msg(
                &turn,
                &runtime,
                &pending,
                &json!({
                    "method": "turn/completed",
                    "params": {
                        "threadId": THREAD,
                        "turn": { "id": "turn-other-writer", "status": "completed" },
                    },
                }),
            );
        }

        // Early-closed C starts ordinary launcher on ITEM (creating C's
        // visible Running command card) and closes via ID-less `turn/completed`.
        let (gen_c, _req_c, resp_c_tx, waiter_c_done) = make_start_turn(
            &turn,
            &runtime,
            &pending,
            &worktree_cwd,
            "Turn C R12 Claude M1",
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({ "method": "turn/started", "params": { "threadId": THREAD, "turn": {} } }),
        );
        if seed_unrelated_running_cards {
            for idx in 0..crate::engram::turn_checks::ENGRAM_TURN_CHECK_LIMIT {
                send_codex_msg(
                    &turn,
                    &runtime,
                    &pending,
                    &json!({
                        "method": "item/started",
                        "params": {
                            "threadId": THREAD,
                            "item": {
                                "type": "commandExecution",
                                "id": format!("unrelated-cmd-{idx}"),
                                "cwd": worktree_cwd,
                                "command": format!("echo unrelated-{idx}"),
                            },
                        },
                    }),
                );
            }
        }
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": FOCUSED_CMD },
                }
            }),
        );
        turn.wait_for_snapshots();
        let exec_c = find_obs_id_for_gen(&turn, ITEM, gen_c);
        let card_c = {
            let sessions = runtime.sessions.lock().unwrap();
            sessions
                .get(&turn.session_id)
                .unwrap()
                .recorder
                .command_messages
                .get(ITEM)
                .cloned()
                .expect("C created a visible command card")
        };
        if seed_unrelated_running_cards {
            // Exercise the real production read-only early-close snapshot
            // directly against the live session record (with 16 unrelated
            // Running cards plus C's Running ordinary launcher card) and verify
            // it retains C's card without advancing either mutation stamp.
            let live_command_messages = {
                let sessions = runtime.sessions.lock().unwrap();
                sessions
                    .get(&turn.session_id)
                    .unwrap()
                    .recorder
                    .command_messages
                    .clone()
            };
            assert_eq!(
                live_command_messages.len(),
                crate::engram::turn_checks::ENGRAM_TURN_CHECK_LIMIT + 1,
                "fixture must present 16 unrelated Running cards plus C's launcher ({mode})"
            );
            let stamps_before = {
                let inner = turn.state.inner.lock().unwrap();
                (
                    inner.last_mutation_stamp,
                    inner.session_mutation_stamps.get(&turn.session_id).copied(),
                )
            };
            let snapped = crate::codex::snapshot_early_close_ordinary_launcher_cards(
                &turn.state,
                &turn.session_id,
                &rt_token,
                &live_command_messages,
            )
            .expect("snapshot must include C's eligible ordinary launcher card");
            let stamps_after = {
                let inner = turn.state.inner.lock().unwrap();
                (
                    inner.last_mutation_stamp,
                    inner.session_mutation_stamps.get(&turn.session_id).copied(),
                )
            };
            assert_eq!(
                snapped.len(),
                1,
                "snapshot must exclude unrelated Running cards before ENGRAM_TURN_CHECK_LIMIT ({mode}): {snapped:?}"
            );
            assert_eq!(
                snapped.get(ITEM).map(String::as_str),
                Some(card_c.as_str()),
                "snapshot must retain C's ordinary launcher card ID ({mode})"
            );
            assert_eq!(
                stamps_after, stamps_before,
                "read-only early-close card snapshot must not advance mutation stamps ({mode})"
            );
        }
        let c_close_payload = if fail_c_early_close {
            json!({
                "method": "turn/completed",
                "params": {
                    "threadId": THREAD,
                    "turn": {
                        "status": "failed",
                        "error": { "message": "synthetic early close turn failure" },
                    },
                },
            })
        } else {
            json!({
                "method": "turn/completed",
                "params": { "threadId": THREAD, "turn": { "status": "completed" } },
            })
        };
        send_codex_msg(&turn, &runtime, &pending, &c_close_payload);
        if fail_c_early_close {
            let sessions = runtime.sessions.lock().unwrap();
            let shared = sessions.get(&turn.session_id).unwrap();
            assert!(
                shared.recorder.command_messages.is_empty(),
                "failed ID-less turn/completed must reset recorder.command_messages ({mode})"
            );
            if seed_unrelated_running_cards {
                let locked = shared.launch_calls.pending.lock().unwrap();
                assert_eq!(
                    locked.closed_command_cards.len(),
                    1,
                    "early-close snapshot must filter out unrelated Running cards before the limit ({mode}): {:?}",
                    locked.closed_command_cards
                );
                assert_eq!(
                    locked.closed_command_cards.get(ITEM).map(String::as_str),
                    Some(card_c.as_str()),
                    "early-close snapshot must retain C's ordinary launcher card ({mode})"
                );
            }
        }
        if refuse_c_carry_via_other_writer {
            assert!(
                running_exec_ids(&turn, ITEM).contains(&Some(exec_c.clone())),
                "carry-refused C must still retain its running marker ({mode})"
            );
            assert!(
                turn.record(|record| {
                    !record
                        .engram
                        .carried_checks
                        .iter()
                        .any(|carried| carried.execution_id.as_deref() == Some(exec_c.as_str()))
                }),
                "C launched amid another writer must have its carry refused ({mode})"
            );
        }

        let artifact_ended_at = "2026-12-17T00:00:00Z".to_owned();
        let artifact_detail_version = "artifact-digest-c".to_owned();
        let artifact_run_dir = dir_1.display().to_string();
        if artifact_settles_c_before_reply {
            let mut inner = turn.state.inner.lock().unwrap();
            let updated = inner.test_run_observations.update(&exec_c, |row| {
                row.summary.state = TestRunState::Passed;
                row.summary.exit_code = Some(0);
                row.summary.ended_at = Some(artifact_ended_at.clone());
                row.summary.error = None;
                row.summary.detail_version = Some(artifact_detail_version.clone());
                row.summary.run_dir = artifact_run_dir.clone();
                true
            });
            assert_eq!(updated, Some(true), "seeded C artifact verdict ({mode})");
        }

        // Provisional D reuses ITEM and receives C's contradictory terminal.
        let (gen_d, _req_d, resp_d_tx, waiter_d_done) = make_start_turn(
            &turn,
            &runtime,
            &pending,
            &worktree_cwd,
            "Turn D R12 Claude M1",
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({ "method": "turn/started", "params": { "threadId": THREAD, "turn": {} } }),
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": FOCUSED_CMD },
                }
            }),
        );
        turn.wait_for_snapshots();
        let exec_d = find_obs_id_for_gen(&turn, ITEM, gen_d);
        let card_d = {
            let sessions = runtime.sessions.lock().unwrap();
            sessions
                .get(&turn.session_id)
                .unwrap()
                .recorder
                .command_messages
                .get(ITEM)
                .cloned()
                .expect("D created its own visible command card")
        };
        assert_ne!(card_c, card_d);

        let mut contradictory_output = format!("RUN {}\n", dir_1.display());
        if mode == "compacted_json_overflow_matching" {
            // Retain a <32 KiB raw `results:` line whose valid ANSI escapes
            // expand past the 64 KiB JSON budget (`CODEX_DEFERRED_TERMINAL_BYTES`)
            // during compact-frame measurement, forcing the marker fallback.
            contradictory_output.push_str(&"x".repeat(40 * 1024));
            contradictory_output.push('\n');
            contradictory_output.push_str(&format!(
                "RUN {}\nPASS test-9aaa1111-2222-4333-8444-aaaaaaaaaaaa exit=0\nresults: {}{}\n",
                dir_2.display(),
                dir_1.join("results.json").display(),
                "\x1b[0m".repeat(7_500),
            ));
        } else {
            if compact_large {
                contradictory_output.push_str(&"x".repeat(70 * 1024));
                contradictory_output.push('\n');
            }
            contradictory_output.push_str(&format!(
                "RUN {}\nPASS test-9aaa1111-2222-4333-8444-aaaaaaaaaaaa exit=0\n",
                dir_2.display()
            ));
        }
        let contradictory_terminal = json!({
            "method": "item/completed",
            "params": {
                "threadId": THREAD,
                "turnId": "turn-r12-claude-c",
                "item": {
                    "type": "commandExecution",
                    "id": ITEM,
                    "cwd": worktree_cwd,
                    "command": FOCUSED_CMD,
                    "status": "completed",
                    "exitCode": 0,
                    "aggregatedOutput": contradictory_output,
                },
            }
        });
        let c_reply_id = if wrong_tag {
            "turn-r12-claude-wrong"
        } else {
            "turn-r12-claude-c"
        };
        if c_reply_before_terminal {
            // Reverse order: C's matching turn/start reply arrives BEFORE C's
            // first contradictory terminal, draining C's closed queue and
            // retaining C's unconsumed card ID; D confirms, then C's
            // contradictory terminal arrives live and settles C identically.
            resp_c_tx
                .send(Ok(json!({ "turn": { "id": c_reply_id } })))
                .expect("send C reply before terminal");
            recv_within_guard(&waiter_c_done, "C reply before terminal")
                .expect("C waiter should complete");
            resp_d_tx
                .send(Ok(json!({ "turn": { "id": "turn-r12-claude-d" } })))
                .expect("send D reply");
            recv_within_guard(&waiter_d_done, "D reply before live terminal")
                .expect("D waiter should complete");
            send_codex_msg(&turn, &runtime, &pending, &contradictory_terminal);
            wait_for_carried_snapshots(&turn);
        } else {
            send_codex_msg(&turn, &runtime, &pending, &contradictory_terminal);

            // D confirms its own turn ID -> frame hands off to C; C keeps its
            // pre-reply state and D stays Running.
            resp_d_tx
                .send(Ok(json!({ "turn": { "id": "turn-r12-claude-d" } })))
                .expect("send D reply");
            recv_within_guard(&waiter_d_done, "R12 Claude M1 D reply")
                .expect("D waiter should complete");
            if close_d_before_c_reply {
                send_codex_msg(
                    &turn,
                    &runtime,
                    &pending,
                    &json!({
                        "method": "turn/completed",
                        "params": {
                            "threadId": THREAD,
                            "turn": { "id": "turn-r12-claude-d", "status": "completed" },
                        },
                    }),
                );
                let pre_c_markers = running_exec_ids(&turn, ITEM);
                assert!(
                    pre_c_markers.contains(&Some(exec_c.clone()))
                        && pre_c_markers.contains(&Some(exec_d.clone())),
                    "both C and D running markers must be present once D closes before C replies ({mode}): {pre_c_markers:?}"
                );
            }
            {
                let inner = turn.state.inner.lock().unwrap();
                assert_eq!(
                    inner.test_run_observations[&exec_c].summary.state,
                    if artifact_settles_c_before_reply {
                        TestRunState::Passed
                    } else {
                        TestRunState::Running
                    }
                );
                assert_eq!(
                    inner.test_run_observations[&exec_d].summary.state,
                    TestRunState::Running
                );
            }

            // C replies with either its matching tag or a wrong tag.
            resp_c_tx
                .send(Ok(json!({ "turn": { "id": c_reply_id } })))
                .expect("send C reply");
            recv_within_guard(&waiter_c_done, "R12 Claude M1 C reply")
                .expect("C waiter should complete");
            wait_for_carried_snapshots(&turn);
        }

        let verify_post_c_state = |phase: &str| {
            let obs_c_ended_at = {
                let inner = turn.state.inner.lock().unwrap();
                let obs_c = &inner.test_run_observations[&exec_c];
                if wrong_tag {
                    assert_eq!(
                        obs_c.summary.state,
                        TestRunState::Running,
                        "wrong tag on C reply must NOT close C ({mode}/{phase})"
                    );
                    assert!(obs_c.summary.ended_at.is_none());
                } else if artifact_settles_c_before_reply {
                    assert_eq!(
                        obs_c.summary.state,
                        TestRunState::Passed,
                        "earlier artifact verdict for C must be preserved ({mode}/{phase})"
                    );
                    assert_eq!(obs_c.summary.exit_code, Some(0));
                    assert_eq!(
                        obs_c.summary.ended_at.as_deref(),
                        Some(artifact_ended_at.as_str())
                    );
                    assert!(obs_c.summary.error.is_none());
                    assert_eq!(
                        obs_c.summary.detail_version.as_deref(),
                        Some(artifact_detail_version.as_str())
                    );
                    assert_eq!(obs_c.summary.run_dir, artifact_run_dir);
                } else {
                    assert_eq!(
                        obs_c.summary.state,
                        TestRunState::Unknown,
                        "matching C reply with contradictory RUN must settle C Unknown, never Passed ({mode}/{phase})"
                    );
                    assert!(
                        obs_c.artifact.is_none(),
                        "contradictory RUN must not attach an artifact ({mode}/{phase})"
                    );
                    assert!(obs_c.summary.ended_at.is_some());
                    assert_eq!(obs_c.summary.exit_code, None);
                }
                assert_eq!(
                    inner.test_run_observations[&exec_d].summary.state,
                    TestRunState::Running,
                    "D must stay untouched ({mode}/{phase})"
                );
                assert!(
                    inner.test_run_observations[&exec_d]
                        .summary
                        .ended_at
                        .is_none()
                );
                obs_c.summary.ended_at.clone()
            };
            assert_eq!(
                turn.state.has_consumed_codex_terminal_for_turn(
                    &turn.session_id,
                    &rt_token,
                    Some(gen_c),
                    ITEM
                ),
                !wrong_tag
            );
            assert!(!turn.state.has_consumed_codex_terminal_for_turn(
                &turn.session_id,
                &rt_token,
                Some(gen_d),
                ITEM
            ));
            let markers = running_exec_ids(&turn, ITEM);
            assert_eq!(
                markers.contains(&Some(exec_c.clone())),
                wrong_tag,
                "contradictory C must not leave a running or collision-retained marker ({mode}/{phase}): {markers:?}"
            );
            assert!(
                turn.record(|record| !record.engram.is_collision_retained_codex_execution(&exec_c)),
                "tag-proven contradictory C must never be collision-retained ({mode}/{phase})"
            );
            if close_d_before_c_reply {
                assert!(
                    markers.contains(&Some(exec_d.clone())),
                    "D's running marker must remain protected after C settles ({mode}/{phase}): {markers:?}"
                );
            }
            let (card_c_status, card_d_status) = turn.record(|record| {
                let find_status = |id: &str| {
                    record.session.messages.iter().find_map(|msg| match msg {
                        Message::Command {
                            id: msg_id, status, ..
                        } if msg_id == id => Some(*status),
                        _ => None,
                    })
                };
                (find_status(&card_c), find_status(&card_d))
            });
            assert_eq!(
                card_c_status,
                Some(if wrong_tag {
                    CommandStatus::Running
                } else {
                    CommandStatus::Error
                }),
                "C historical command card status ({mode}/{phase})"
            );
            assert_eq!(
                card_d_status,
                Some(CommandStatus::Running),
                "D visible command card must remain Running ({mode}/{phase})"
            );
            assert!(
                turn.record(|record| {
                    let d_open = if close_d_before_c_reply {
                        // D started while C was still running in the same root,
                        // so D was overlapped on start and is tracked via its
                        // open observation, running marker, and Running card
                        // rather than a new carried check.
                        record.engram.active_turn_checks.is_empty()
                    } else {
                        record
                            .engram
                            .active_turn_checks
                            .iter()
                            .any(|check| check.key == ITEM && check.end.is_none())
                    };
                    let c_carry =
                        if refuse_c_carry_via_other_writer || seed_unrelated_running_cards {
                            // Concurrent running command(s) in the same worktree
                            // mark C overlapped on start, so C has no carried check
                            // and settles via its observation, running marker, and
                            // captured historical launcher card.
                            !record.engram.carried_checks.iter().any(|carried| {
                                carried.execution_id.as_deref() == Some(exec_c.as_str())
                            })
                        } else {
                            record.engram.carried_checks.iter().any(|carried| {
                                carried.execution_id.as_deref() == Some(exec_c.as_str())
                                    && if wrong_tag {
                                        carried.check.end.is_none()
                                    } else {
                                        carried.check.end.as_ref().is_some_and(|end| {
                                            end.exit == EngramCommandExit::Unknown
                                        })
                                    }
                            })
                        };
                    d_open && c_carry
                }),
                "carry/active check state mismatch ({mode}/{phase})"
            );
            obs_c_ended_at
        };

        let ended_at_before_dup = verify_post_c_state("after_c_reply");

        if !wrong_tag {
            // Resending C's exact contradictory terminal must be an idempotent
            // no-op for both C and D.
            send_codex_msg(&turn, &runtime, &pending, &contradictory_terminal);
            wait_for_carried_snapshots(&turn);
            let ended_at_after_dup = verify_post_c_state("after_duplicate_terminal");
            assert_eq!(
                ended_at_after_dup, ended_at_before_dup,
                "duplicate terminal must not rewrite C's ended_at ({mode})"
            );
        }
    }

    // 4i. Carry-refused artifact-settled C awaiting provider completion must
    //     count as a competitor on BOTH live (`classify_codex_reused_ordinary_terminal_locked`)
    //     and idle (`resolve_codex_earlier_no_locator_locked`) turnless,
    //     locatorless terminals: D never receives C's exit/output, and C
    //     preserves its existing artifact verdict.
    for (mode, close_d_before_terminal) in [("live_successor_d", false), ("idle_closed_d", true)] {
        let (turn, worktree) = two_turns(&format!("ordinary-reuse-artifact-competitor-{mode}"));
        turn.finish();
        let worktree_cwd = cwd(&worktree);
        let runtime = shared_runtime(&turn);
        let pending: CodexPendingRequestMap = Arc::new(Mutex::new(HashMap::new()));

        // Overlapping earlier writer W on a distinct item ID so C's carry is
        // refused while C's running marker is installed.
        let (_gen_w, _req_w, resp_w_tx, waiter_w_done) = make_start_turn(
            &turn,
            &runtime,
            &pending,
            &worktree_cwd,
            "Turn W overlap writer",
        );
        resp_w_tx
            .send(Ok(json!({ "turn": { "id": "turn-w-overlap" } })))
            .expect("send W reply");
        recv_within_guard(&waiter_w_done, "W overlap reply").expect("W waiter");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "turn/started",
                "params": { "threadId": THREAD, "turn": { "id": "turn-w-overlap" } },
            }),
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-w-overlap",
                    "item": { "type": "commandExecution", "id": "item-other-writer", "cwd": worktree_cwd, "command": FOCUSED_CMD },
                },
            }),
        );
        turn.wait_for_snapshots();
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "turn/completed",
                "params": { "threadId": THREAD, "turn": { "id": "turn-w-overlap", "status": "completed" } },
            }),
        );

        // Start C on ITEM, close C (refused carry, running marker retained),
        // then seed C's artifact verdict (`Failed`, exit_code=1).
        let (gen_c, _req_c, resp_c_tx, waiter_c_done) = make_start_turn(
            &turn,
            &runtime,
            &pending,
            &worktree_cwd,
            "Turn C artifact settled",
        );
        resp_c_tx
            .send(Ok(json!({ "turn": { "id": "turn-c-artifact" } })))
            .expect("send C reply");
        recv_within_guard(&waiter_c_done, "C reply").expect("C waiter");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "turn/started",
                "params": { "threadId": THREAD, "turn": { "id": "turn-c-artifact" } },
            }),
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-c-artifact",
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": FOCUSED_CMD },
                },
            }),
        );
        turn.wait_for_snapshots();
        let exec_c = find_obs_id_for_gen(&turn, ITEM, gen_c);
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "turn/completed",
                "params": { "threadId": THREAD, "turn": { "id": "turn-c-artifact", "status": "completed" } },
            }),
        );
        assert!(running_exec_ids(&turn, ITEM).contains(&Some(exec_c.clone())));
        assert!(turn.record(|record| {
            !record
                .engram
                .carried_checks
                .iter()
                .any(|carried| carried.execution_id.as_deref() == Some(exec_c.as_str()))
        }));
        let c_artifact_ended = "2026-12-17T01:02:03Z".to_owned();
        let c_artifact_digest = "artifact-digest-c-failed".to_owned();
        {
            let mut inner = turn.state.inner.lock().unwrap();
            inner.test_run_observations.update(&exec_c, |row| {
                row.summary.state = TestRunState::Failed;
                row.summary.exit_code = Some(1);
                row.summary.ended_at = Some(c_artifact_ended.clone());
                row.summary.detail_version = Some(c_artifact_digest.clone());
                true
            });
        }

        // Start successor D on the SAME ITEM, command, and cwd.
        let (gen_d, _req_d, resp_d_tx, waiter_d_done) =
            make_start_turn(&turn, &runtime, &pending, &worktree_cwd, "Turn D successor");
        resp_d_tx
            .send(Ok(json!({ "turn": { "id": "turn-d-successor" } })))
            .expect("send D reply");
        recv_within_guard(&waiter_d_done, "D reply").expect("D waiter");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "turn/started",
                "params": { "threadId": THREAD, "turn": { "id": "turn-d-successor" } },
            }),
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-d-successor",
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": FOCUSED_CMD },
                },
            }),
        );
        turn.wait_for_snapshots();
        let exec_d = find_obs_id_for_gen(&turn, ITEM, gen_d);
        let card_d = {
            let sessions = runtime.sessions.lock().unwrap();
            sessions
                .get(&turn.session_id)
                .unwrap()
                .recorder
                .command_messages
                .get(ITEM)
                .cloned()
                .expect("D created a command card")
        };
        if close_d_before_terminal {
            send_codex_msg(
                &turn,
                &runtime,
                &pending,
                &json!({
                    "method": "turn/completed",
                    "params": { "threadId": THREAD, "turn": { "id": "turn-d-successor", "status": "completed" } },
                }),
            );
        }

        // Deliver a turnless, locatorless terminal (exitCode 0).
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": FOCUSED_CMD,
                        "status": "completed",
                        "exitCode": 0,
                        "aggregatedOutput": "turnless locatorless completion\n",
                    },
                },
            }),
        );
        wait_for_carried_snapshots(&turn);

        {
            let inner = turn.state.inner.lock().unwrap();
            let obs_c = &inner.test_run_observations[&exec_c];
            assert_eq!(
                obs_c.summary.state,
                TestRunState::Failed,
                "C must preserve its existing artifact verdict ({mode})"
            );
            assert_eq!(obs_c.summary.exit_code, Some(1));
            assert_eq!(
                obs_c.summary.ended_at.as_deref(),
                Some(c_artifact_ended.as_str())
            );
            assert_eq!(
                obs_c.summary.detail_version.as_deref(),
                Some(c_artifact_digest.as_str())
            );
            let obs_d = &inner.test_run_observations[&exec_d];
            assert_eq!(
                obs_d.summary.state,
                TestRunState::Unknown,
                "D must NEVER receive the locatorless exit=0 result while artifact-settled C awaits provider end ({mode})"
            );
            assert_eq!(obs_d.summary.exit_code, None);
        }
        assert!(turn.record(|record| {
            record.engram.is_collision_retained_codex_execution(&exec_c)
                && record.engram.is_collision_retained_codex_execution(&exec_d)
        }));
        if !close_d_before_terminal {
            let card_d_status = turn.record(|record| {
                record.session.messages.iter().find_map(|msg| match msg {
                    Message::Command {
                        id: msg_id, status, ..
                    } if msg_id == &card_d => Some(*status),
                    _ => None,
                })
            });
            assert_eq!(
                card_d_status,
                Some(CommandStatus::Error),
                "live D command card must finish Error on collision, never Success ({mode})"
            );
        }
    }

    // 4j. POSIX native directory identity for ordinary RUN ownership proofs:
    //     two distinct POSIX directories sharing the same `run_id` and
    //     `test_run_path_key` (`sub\a/<run_id>` vs `sub/a/<run_id>`) must not
    //     settle each other or release each other's running marker.
    #[cfg(not(windows))]
    {
        let (turn, worktree) = two_turns("ordinary-reuse-posix-native-dir-ownership");
        turn.finish();
        let worktree_cwd = cwd(&worktree);
        let runtime = shared_runtime(&turn);
        let pending: CodexPendingRequestMap = Arc::new(Mutex::new(HashMap::new()));
        let rt_token = RuntimeToken::Codex(runtime.runtime_id.clone());

        let run_id = "test-77770000-1111-4222-8333-444455556666";
        let base_dir = worktree
            .as_path()
            .join(".tmp")
            .join("posix-native-dir-proof");
        let dir_backslash = base_dir.join(r"sub\a").join(run_id);
        let dir_slash = base_dir.join("sub").join("a").join(run_id);
        std::fs::create_dir_all(&dir_backslash).expect("create literal backslash dir");
        std::fs::create_dir_all(&dir_slash).expect("create slash dir");
        assert_ne!(dir_backslash, dir_slash);
        assert_eq!(
            crate::test_run::test_run_path_key(&dir_backslash.to_string_lossy()),
            crate::test_run::test_run_path_key(&dir_slash.to_string_lossy()),
            "both directories must collide under test_run_path_key on POSIX"
        );

        // Earlier open execution A bound to `dir_backslash`.
        let (gen_a, _req_a, resp_a_tx, waiter_a_done) =
            make_start_turn(&turn, &runtime, &pending, &worktree_cwd, "Turn A POSIX");
        resp_a_tx
            .send(Ok(json!({ "turn": { "id": "turn-posix-a" } })))
            .expect("send A reply");
        recv_within_guard(&waiter_a_done, "POSIX A reply").expect("A waiter");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "turn/started",
                "params": { "threadId": THREAD, "turn": { "id": "turn-posix-a" } },
            }),
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-posix-a",
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": FOCUSED_CMD },
                },
            }),
        );
        turn.wait_for_snapshots();
        let exec_a = find_obs_id_for_gen(&turn, ITEM, gen_a);
        {
            let mut inner = turn.state.inner.lock().unwrap();
            inner.test_run_observations.update(&exec_a, |row| {
                row.artifact = Some(TestRunObservedArtifact {
                    run_id: run_id.to_owned(),
                    run_directory: dir_backslash.to_string_lossy().into_owned(),
                    request_identity: None,
                    terminal_digest: None,
                });
                true
            });
        }
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "turn/completed",
                "params": { "threadId": THREAD, "turn": { "id": "turn-posix-a", "status": "completed" } },
            }),
        );

        // Successor B reuses ITEM with no locator, then an untagged terminal
        // naming the OTHER native directory `dir_slash` arrives.
        let (_gen_b, _req_b, resp_b_tx, waiter_b_done) =
            make_start_turn(&turn, &runtime, &pending, &worktree_cwd, "Turn B POSIX");
        resp_b_tx
            .send(Ok(json!({ "turn": { "id": "turn-posix-b" } })))
            .expect("send B reply");
        recv_within_guard(&waiter_b_done, "POSIX B reply").expect("B waiter");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "turn/started",
                "params": { "threadId": THREAD, "turn": { "id": "turn-posix-b" } },
            }),
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-posix-b",
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": FOCUSED_CMD },
                },
            }),
        );
        turn.wait_for_snapshots();
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": FOCUSED_CMD,
                        "status": "completed",
                        "exitCode": 0,
                        "aggregatedOutput": format!("RUN {}\nPASS {run_id} exit=0\n", dir_slash.display()),
                    },
                },
            }),
        );
        wait_for_carried_snapshots(&turn);

        {
            let inner = turn.state.inner.lock().unwrap();
            let obs_a = &inner.test_run_observations[&exec_a];
            assert_eq!(
                obs_a.summary.state,
                TestRunState::Running,
                "terminal for distinct native POSIX directory must NOT settle earlier execution A"
            );
            assert!(obs_a.summary.ended_at.is_none());
        }
        assert!(
            !turn.state.has_consumed_codex_terminal_for_turn(
                &turn.session_id,
                &rt_token,
                Some(gen_a),
                ITEM
            ),
            "distinct native POSIX directory must NOT consume A's provider end"
        );
        assert!(
            running_exec_ids(&turn, ITEM).contains(&Some(exec_a.clone())),
            "distinct native POSIX directory must NOT release A's running marker"
        );
    }

    // 4k. Mixed selected-key parity for contradictory ordinary completions
    //     across both reply orders: with two earlier same-command ordinary
    //     executions (A closed normally, C early-closed) awaiting provider end
    //     on `ITEM` and a selected FULL active on `ITEM` before C settles,
    //     both `terminal_before_c_reply` (closed replay) and
    //     `reply_before_terminal` (live delivery) route through the same
    //     mixed-key `ByCommand` path, leaving A, C, their cards, their running
    //     markers, and the selected FULL completely untouched.
    for (mode, reply_before_terminal) in [
        ("mixed_selected_replay_order", false),
        ("mixed_selected_live_order", true),
    ] {
        const SELECTED_FULL_CMD: &str = "node scripts/test-launcher.mjs full --input commit --request-message-id mailbox-message-11111111-2222-4333-8444-555555555555";
        assert!(is_selected_codex_launcher_command(SELECTED_FULL_CMD));
        assert!(is_selected_codex_full_command(SELECTED_FULL_CMD));

        let (turn, worktree) = two_turns(&format!("ordinary-reuse-{mode}"));
        turn.finish();
        let worktree_cwd = cwd(&worktree);
        let runtime = shared_runtime(&turn);
        let pending: CodexPendingRequestMap = Arc::new(Mutex::new(HashMap::new()));
        let rt_token = RuntimeToken::Codex(runtime.runtime_id.clone());

        let dir_1 = write_ordinary_focused_run(
            &worktree,
            &turn.session_id,
            "test-6aaa1111-2222-4333-8444-aaaaaaaaaaaa",
        );
        let dir_2 = write_ordinary_focused_run(
            &worktree,
            &turn.session_id,
            "test-6bbb1111-2222-4333-8444-bbbbbbbbbbbb",
        );

        // Earlier ordinary A on ITEM closes normally and awaits provider end.
        let (gen_a, _req_a, resp_a_tx, waiter_a_done) =
            make_start_turn(&turn, &runtime, &pending, &worktree_cwd, "Turn A mixed");
        resp_a_tx
            .send(Ok(json!({ "turn": { "id": "turn-mixed-a" } })))
            .expect("send A reply");
        recv_within_guard(&waiter_a_done, "mixed A reply").expect("A waiter");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "turn/started",
                "params": { "threadId": THREAD, "turn": { "id": "turn-mixed-a" } },
            }),
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-mixed-a",
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": FOCUSED_CMD },
                },
            }),
        );
        turn.wait_for_snapshots();
        let exec_a = find_obs_id_for_gen(&turn, ITEM, gen_a);
        let card_a = {
            let sessions = runtime.sessions.lock().unwrap();
            sessions
                .get(&turn.session_id)
                .unwrap()
                .recorder
                .command_messages
                .get(ITEM)
                .cloned()
                .expect("A created a command card")
        };
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "turn/completed",
                "params": { "threadId": THREAD, "turn": { "id": "turn-mixed-a", "status": "completed" } },
            }),
        );

        // Second earlier ordinary C on ITEM closes early via ID-less `turn/completed`.
        let (gen_c, _req_c, resp_c_tx, waiter_c_done) =
            make_start_turn(&turn, &runtime, &pending, &worktree_cwd, "Turn C mixed");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({ "method": "turn/started", "params": { "threadId": THREAD, "turn": {} } }),
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": FOCUSED_CMD },
                },
            }),
        );
        turn.wait_for_snapshots();
        let exec_c = find_obs_id_for_gen(&turn, ITEM, gen_c);
        let card_c = {
            let sessions = runtime.sessions.lock().unwrap();
            sessions
                .get(&turn.session_id)
                .unwrap()
                .recorder
                .command_messages
                .get(ITEM)
                .cloned()
                .expect("C created a command card")
        };
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({ "method": "turn/completed", "params": { "threadId": THREAD, "turn": { "status": "completed" } } }),
        );

        let contradictory_terminal = json!({
            "method": "item/completed",
            "params": {
                "threadId": THREAD,
                "turnId": "turn-mixed-c",
                "item": {
                    "type": "commandExecution",
                    "id": ITEM,
                    "cwd": worktree_cwd,
                    "command": FOCUSED_CMD,
                    "status": "completed",
                    "exitCode": 0,
                    "aggregatedOutput": format!(
                        "RUN {}\nRUN {}\nPASS test-6aaa1111-2222-4333-8444-aaaaaaaaaaaa exit=0\n",
                        dir_1.display(),
                        dir_2.display()
                    ),
                },
            }
        });

        if !reply_before_terminal {
            // Queue C's contradictory tagged terminal into C's closed queue
            // BEFORE C's start reply and BEFORE the selected FULL starts.
            send_codex_msg(&turn, &runtime, &pending, &contradictory_terminal);
        } else {
            // Confirm C's start reply FIRST (draining C's closed queue).
            resp_c_tx
                .send(Ok(json!({ "turn": { "id": "turn-mixed-c" } })))
                .expect("send C reply");
            recv_within_guard(&waiter_c_done, "mixed C reply first").expect("C waiter");
        }

        // Start a selected FULL on the SAME `ITEM` before C settles.
        let (gen_sel, _req_sel, resp_sel_tx, waiter_sel_done) = make_start_turn(
            &turn,
            &runtime,
            &pending,
            &worktree_cwd,
            "Turn S selected FULL",
        );
        resp_sel_tx
            .send(Ok(json!({ "turn": { "id": "turn-mixed-selected" } })))
            .expect("send selected reply");
        recv_within_guard(&waiter_sel_done, "selected reply").expect("selected waiter");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "turn/started",
                "params": { "threadId": THREAD, "turn": { "id": "turn-mixed-selected" } },
            }),
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-mixed-selected",
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": SELECTED_FULL_CMD },
                },
            }),
        );
        turn.wait_for_snapshots();
        let exec_sel = find_obs_id_for_gen(&turn, ITEM, gen_sel);
        let card_sel = {
            let sessions = runtime.sessions.lock().unwrap();
            sessions
                .get(&turn.session_id)
                .unwrap()
                .recorder
                .command_messages
                .get(ITEM)
                .cloned()
                .expect("selected FULL created a command card")
        };

        if !reply_before_terminal {
            // Now C's matching reply triggers closed replay on the mixed key.
            resp_c_tx
                .send(Ok(json!({ "turn": { "id": "turn-mixed-c" } })))
                .expect("send C reply on mixed key");
            recv_within_guard(&waiter_c_done, "mixed C replay reply").expect("C waiter");
        } else {
            // Now C's contradictory terminal arrives live on the mixed key.
            send_codex_msg(&turn, &runtime, &pending, &contradictory_terminal);
        }
        wait_for_carried_snapshots(&turn);

        // Both orders must leave earlier A, earlier C, their markers, their
        // historical cards, and active selected FULL completely untouched.
        {
            let inner = turn.state.inner.lock().unwrap();
            assert_eq!(
                inner.test_run_observations[&exec_a].summary.state,
                TestRunState::Running,
                "earlier A must stay Running on mixed selected key ({mode})"
            );
            assert!(
                inner.test_run_observations[&exec_a]
                    .summary
                    .ended_at
                    .is_none()
            );
            assert_eq!(
                inner.test_run_observations[&exec_c].summary.state,
                TestRunState::Running,
                "earlier C must stay Running on mixed selected key in both orders ({mode})"
            );
            assert!(
                inner.test_run_observations[&exec_c]
                    .summary
                    .ended_at
                    .is_none()
            );
            assert_eq!(
                inner.test_run_observations[&exec_sel].summary.state,
                TestRunState::Running,
                "active selected FULL must stay Running ({mode})"
            );
            assert!(
                inner.test_run_observations[&exec_sel]
                    .summary
                    .ended_at
                    .is_none()
            );
        }
        assert!(!turn.state.has_consumed_codex_terminal_for_turn(
            &turn.session_id,
            &rt_token,
            Some(gen_a),
            ITEM
        ));
        assert!(!turn.state.has_consumed_codex_terminal_for_turn(
            &turn.session_id,
            &rt_token,
            Some(gen_c),
            ITEM
        ));
        let markers = running_exec_ids(&turn, ITEM);
        assert!(
            markers.contains(&Some(exec_a.clone())) && markers.contains(&Some(exec_c.clone())),
            "both earlier ordinary running markers must remain intact on mixed selected key ({mode}): {markers:?}"
        );
        let (card_a_status, card_c_status, card_sel_status) = turn.record(|record| {
            let find_status = |id: &str| {
                record.session.messages.iter().find_map(|msg| match msg {
                    Message::Command {
                        id: msg_id, status, ..
                    } if msg_id == id => Some(*status),
                    _ => None,
                })
            };
            (
                find_status(&card_a),
                find_status(&card_c),
                find_status(&card_sel),
            )
        });
        assert_eq!(
            card_a_status,
            Some(CommandStatus::Running),
            "card A ({mode})"
        );
        assert_eq!(
            card_c_status,
            Some(CommandStatus::Running),
            "card C ({mode})"
        );
        assert_eq!(
            card_sel_status,
            Some(CommandStatus::Running),
            "card selected FULL ({mode})"
        );
    }

    // 4k-ii. Single-eligible-carry >64 KiB (<=256 KiB) mixed-key parity:
    //        when C is the sole open matching ordinary carried check on `ITEM`
    //        and a selected FULL joins `ITEM` before C settles, compacting a
    //        >64 KiB contradictory launcher terminal on closed-queue replay
    //        must preserve bounded validator lines (`PASS` + `results:`) so
    //        replay and live delivery produce the exact same validated verdict
    //        without disturbing the active selected FULL.
    let mut mixed_single_carry_verdicts = Vec::new();
    for (mode, reply_before_terminal) in [
        ("mixed_single_carry_oversized_replay", false),
        ("mixed_single_carry_oversized_live", true),
    ] {
        const FOCUSED_NODE_CMD: &str =
            "node scripts/test-launcher.mjs focused -- node --test scripts/sample.test.mjs";
        const SELECTED_FULL_CMD: &str = "node scripts/test-launcher.mjs full --input commit --request-message-id mailbox-message-11111111-2222-4333-8444-555555555555";
        let (turn, worktree) = two_turns(&format!("ordinary-reuse-{mode}"));
        turn.finish();
        let worktree_cwd = cwd(&worktree);
        let runtime = shared_runtime(&turn);
        let pending: CodexPendingRequestMap = Arc::new(Mutex::new(HashMap::new()));

        let run_id_c = "test-7ccc1111-2222-4333-8444-cccccccccccc";
        let dir_other = write_ordinary_focused_run(
            &worktree,
            &turn.session_id,
            "test-7ddd1111-2222-4333-8444-dddddddddddd",
        );

        // Earlier distinct ordinary A (`SIZE_TEST`) on ITEM settles cleanly so
        // `ITEM` is a reused ordinary key while C remains the sole matching
        // `FOCUSED_NODE_CMD` execution.
        let (_gen_a, _req_a, resp_a_tx, waiter_a_done) = make_start_turn(
            &turn,
            &runtime,
            &pending,
            &worktree_cwd,
            "Turn A prior distinct",
        );
        resp_a_tx
            .send(Ok(json!({ "turn": { "id": "turn-mixed-single-a" } })))
            .expect("send A reply");
        recv_within_guard(&waiter_a_done, "single A reply").expect("A waiter");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "turn/started",
                "params": { "threadId": THREAD, "turn": { "id": "turn-mixed-single-a" } },
            }),
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-mixed-single-a",
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": SIZE_TEST },
                },
            }),
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-mixed-single-a",
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": SIZE_TEST,
                        "status": "completed",
                        "exitCode": 0,
                        "aggregatedOutput": PASSING,
                    },
                },
            }),
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "turn/completed",
                "params": { "threadId": THREAD, "turn": { "id": "turn-mixed-single-a", "status": "completed" } },
            }),
        );

        // Sole open earlier ordinary C on ITEM closes early via ID-less
        // `turn/completed`.
        let (gen_c, _req_c, resp_c_tx, waiter_c_done) =
            make_start_turn(&turn, &runtime, &pending, &worktree_cwd, "Turn C single");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({ "method": "turn/started", "params": { "threadId": THREAD, "turn": {} } }),
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": FOCUSED_NODE_CMD },
                },
            }),
        );
        turn.wait_for_snapshots();
        let exec_c = find_obs_id_for_gen(&turn, ITEM, gen_c);
        let dir_c = write_passed_ordinary_focused_run(
            &worktree,
            &turn.session_id,
            run_id_c,
            "node",
            &["--test", "scripts/sample.test.mjs"],
            "node-test",
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({ "method": "turn/completed", "params": { "threadId": THREAD, "turn": { "status": "completed" } } }),
        );

        let oversized_contradictory_output = format!(
            "RUN {}\nRUN {}\n{}\nPASS {run_id_c} exit=0\nresults: {}\nfocused: passed exit=0 log={}\n",
            dir_c.display(),
            dir_other.display(),
            "q".repeat(CODEX_DEFERRED_TERMINAL_BYTES + 4096),
            dir_c.join("results.json").display(),
            dir_c.join("focused.log").display(),
        );
        assert!(oversized_contradictory_output.len() > CODEX_DEFERRED_TERMINAL_BYTES);
        assert!(oversized_contradictory_output.len() < 256 * 1024);
        let contradictory_terminal = json!({
            "method": "item/completed",
            "params": {
                "threadId": THREAD,
                "turnId": "turn-mixed-single-c",
                "item": {
                    "type": "commandExecution",
                    "id": ITEM,
                    "cwd": worktree_cwd,
                    "command": FOCUSED_NODE_CMD,
                    "status": "completed",
                    "exitCode": 0,
                    "aggregatedOutput": oversized_contradictory_output,
                },
            }
        });

        if !reply_before_terminal {
            send_codex_msg(&turn, &runtime, &pending, &contradictory_terminal);
        } else {
            resp_c_tx
                .send(Ok(json!({ "turn": { "id": "turn-mixed-single-c" } })))
                .expect("send single C reply");
            recv_within_guard(&waiter_c_done, "single C reply first").expect("C waiter");
        }

        // Start a selected FULL on the SAME `ITEM` before C settles.
        let (gen_sel, _req_sel, resp_sel_tx, waiter_sel_done) = make_start_turn(
            &turn,
            &runtime,
            &pending,
            &worktree_cwd,
            "Turn S selected FULL single carry",
        );
        resp_sel_tx
            .send(Ok(json!({ "turn": { "id": "turn-mixed-single-sel" } })))
            .expect("send selected reply");
        recv_within_guard(&waiter_sel_done, "selected single reply").expect("selected waiter");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "turn/started",
                "params": { "threadId": THREAD, "turn": { "id": "turn-mixed-single-sel" } },
            }),
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-mixed-single-sel",
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": SELECTED_FULL_CMD },
                },
            }),
        );
        turn.wait_for_snapshots();
        let exec_sel = find_obs_id_for_gen(&turn, ITEM, gen_sel);

        if !reply_before_terminal {
            resp_c_tx
                .send(Ok(json!({ "turn": { "id": "turn-mixed-single-c" } })))
                .expect("send single C replay reply");
            recv_within_guard(&waiter_c_done, "single C replay reply").expect("C waiter");
        } else {
            send_codex_msg(&turn, &runtime, &pending, &contradictory_terminal);
        }
        wait_for_carried_snapshots(&turn);

        let (c_state, c_artifact_present, c_artifact_refusal, sel_state) = {
            let inner = turn.state.inner.lock().unwrap();
            let obs_c = &inner.test_run_observations[&exec_c];
            (
                obs_c.summary.state,
                obs_c.artifact.is_some(),
                obs_c.native_completion_refusal.clone(),
                inner.test_run_observations[&exec_sel].summary.state,
            )
        };
        let carried_end = turn.record(|record| {
            record
                .engram
                .carried_checks
                .iter()
                .find(|carried| carried.execution_id.as_deref() == Some(exec_c.as_str()))
                .and_then(|carried| carried.check.end.as_ref())
                .map(|end| (end.exit, end.showed_passing_tests))
        });
        assert_eq!(
            sel_state,
            TestRunState::Running,
            "active selected FULL must stay Running ({mode})"
        );
        assert_eq!(
            c_state,
            TestRunState::Passed,
            "sole carried C observation must settle Passed ({mode})"
        );
        assert!(
            !c_artifact_present,
            "contradictory mixed-key output must not attach an artifact ({mode})"
        );
        assert_eq!(
            c_artifact_refusal,
            Some(TestRunNativeCompletionRefusal::new(
                TestRunNativeCompletionPhase::ArtifactAssociation,
                TestRunNativeCompletionRefusalCode::ArtifactLocatorAmbiguous,
                &[(TestRunNativeCompletionFact::SingleLocator, false)],
            )),
            "contradictory mixed-key output must retain ArtifactLocatorAmbiguous refusal ({mode})"
        );
        assert_eq!(
            carried_end,
            Some((EngramCommandExit::Code(0), true)),
            "sole carried C check must preserve PASS + results: validator verdict ({mode})"
        );
        mixed_single_carry_verdicts.push((
            c_state,
            c_artifact_present,
            c_artifact_refusal,
            carried_end,
            sel_state,
        ));
    }
    assert_eq!(
        mixed_single_carry_verdicts[0], mixed_single_carry_verdicts[1],
        "compacted replay and live delivery must match on single-carry >64 KiB mixed-key fallback"
    );

    // 4k-iii. Current-turn mixed-key >64 KiB contradictory live/replay parity
    //         plus next-turn refusal isolation:
    //         - Turn 1 finishes a selected FULL on `ITEM` (so `ITEM` involves
    //           selected ownership).
    //         - Turn 2 starts a distinct foreground focused Node check during
    //           an ID-less `turn/started` and receives a 64-256 KiB terminal
    //           with conflicting `RUN` lines and `results: B` either before
    //           (replay) or after (live) its `turn/start` reply.
    //         - Both replay and live must leave `artifact == None`, persist
    //           `ArtifactLocatorAmbiguous / SingleLocator=false`, and preserve
    //           the exact active-check validator verdict.
    //         - A subsequent valid Turn 3 terminal reusing `ITEM` must still
    //           attach its own artifact with no leaked refusal.
    let mut current_turn_mixed_verdicts = Vec::new();
    for (mode, reply_before_terminal) in [
        ("mixed_current_turn_oversized_replay", false),
        ("mixed_current_turn_oversized_live", true),
    ] {
        const FOCUSED_NODE_CMD: &str =
            "node scripts/test-launcher.mjs focused -- node --test scripts/sample.test.mjs";
        const SELECTED_FULL_CMD: &str = "node scripts/test-launcher.mjs full --input commit --request-message-id mailbox-message-11111111-2222-4333-8444-555555555555";
        let (turn, worktree) = two_turns(&format!("ordinary-reuse-{mode}"));
        turn.finish();
        let worktree_cwd = cwd(&worktree);
        let runtime = shared_runtime(&turn);
        let pending: CodexPendingRequestMap = Arc::new(Mutex::new(HashMap::new()));

        // Turn 1: earlier selected FULL finishes cleanly on `ITEM`.
        let (_gen_sel, _req_sel, resp_sel_tx, waiter_sel_done) = make_start_turn(
            &turn,
            &runtime,
            &pending,
            &worktree_cwd,
            "Turn 1 settled selected FULL",
        );
        resp_sel_tx
            .send(Ok(json!({ "turn": { "id": "turn-curr-sel-1" } })))
            .expect("send sel reply");
        recv_within_guard(&waiter_sel_done, "sel reply").expect("sel waiter");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "turn/started",
                "params": { "threadId": THREAD, "turn": { "id": "turn-curr-sel-1" } },
            }),
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-curr-sel-1",
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": SELECTED_FULL_CMD },
                },
            }),
        );
        turn.wait_for_snapshots();
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-curr-sel-1",
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": SELECTED_FULL_CMD,
                        "status": "completed",
                        "exitCode": 0,
                        "aggregatedOutput": "ok\n",
                    },
                },
            }),
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "turn/completed",
                "params": { "threadId": THREAD, "turn": { "id": "turn-curr-sel-1", "status": "completed" } },
            }),
        );

        // Turn 2: current foreground focused Node check starts during an
        // ID-less `turn/started`.
        let (gen_b, _req_b, resp_b_tx, waiter_b_done) = make_start_turn(
            &turn,
            &runtime,
            &pending,
            &worktree_cwd,
            "Turn 2 current focused Node",
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({ "method": "turn/started", "params": { "threadId": THREAD, "turn": {} } }),
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": FOCUSED_NODE_CMD },
                },
            }),
        );
        turn.wait_for_snapshots();
        let exec_b = find_obs_id_for_gen(&turn, ITEM, gen_b);
        let run_id_b = "test-8bbb1111-2222-4333-8444-bbbbbbbbbbbb";
        let dir_b = write_passed_ordinary_focused_run(
            &worktree,
            &turn.session_id,
            run_id_b,
            "node",
            &["--test", "scripts/sample.test.mjs"],
            "node-test",
        );
        let dir_other = write_ordinary_focused_run(
            &worktree,
            &turn.session_id,
            "test-8ddd1111-2222-4333-8444-dddddddddddd",
        );
        let oversized_contradictory_output = format!(
            "RUN {}\nRUN {}\n{}\nPASS {run_id_b} exit=0\nresults: {}\nfocused: passed exit=0 log={}\n",
            dir_b.display(),
            dir_other.display(),
            "q".repeat(CODEX_DEFERRED_TERMINAL_BYTES + 4096),
            dir_b.join("results.json").display(),
            dir_b.join("focused.log").display(),
        );
        assert!(oversized_contradictory_output.len() > CODEX_DEFERRED_TERMINAL_BYTES);
        assert!(oversized_contradictory_output.len() < 256 * 1024);
        let contradictory_terminal = json!({
            "method": "item/completed",
            "params": {
                "threadId": THREAD,
                "turnId": "turn-curr-b",
                "item": {
                    "type": "commandExecution",
                    "id": ITEM,
                    "cwd": worktree_cwd,
                    "command": FOCUSED_NODE_CMD,
                    "status": "completed",
                    "exitCode": 0,
                    "aggregatedOutput": oversized_contradictory_output,
                },
            }
        });

        if !reply_before_terminal {
            send_codex_msg(&turn, &runtime, &pending, &contradictory_terminal);
            resp_b_tx
                .send(Ok(json!({ "turn": { "id": "turn-curr-b" } })))
                .expect("send B reply after terminal");
            recv_within_guard(&waiter_b_done, "B replay reply").expect("B waiter");
        } else {
            resp_b_tx
                .send(Ok(json!({ "turn": { "id": "turn-curr-b" } })))
                .expect("send B reply before terminal");
            recv_within_guard(&waiter_b_done, "B live reply").expect("B waiter");
            send_codex_msg(&turn, &runtime, &pending, &contradictory_terminal);
        }
        turn.wait_for_snapshots();

        let (b_state, b_artifact_present, b_artifact_refusal) = {
            let inner = turn.state.inner.lock().unwrap();
            let obs_b = &inner.test_run_observations[&exec_b];
            (
                obs_b.summary.state,
                obs_b.artifact.is_some(),
                obs_b.native_completion_refusal.clone(),
            )
        };
        let b_check_end = turn.record(|record| {
            record
                .engram
                .active_turn_checks
                .iter()
                .rev()
                .find(|c| c.key == ITEM)
                .and_then(|c| c.end.as_ref())
                .map(|end| (end.exit, end.showed_passing_tests))
        });
        assert_eq!(
            b_state,
            TestRunState::Passed,
            "current-turn focused Node observation must settle Passed ({mode})"
        );
        assert!(
            !b_artifact_present,
            "current-turn contradictory mixed-key output must not attach an artifact ({mode})"
        );
        assert_eq!(
            b_artifact_refusal,
            Some(TestRunNativeCompletionRefusal::new(
                TestRunNativeCompletionPhase::ArtifactAssociation,
                TestRunNativeCompletionRefusalCode::ArtifactLocatorAmbiguous,
                &[(TestRunNativeCompletionFact::SingleLocator, false)],
            )),
            "current-turn contradictory mixed-key output must retain ArtifactLocatorAmbiguous ({mode})"
        );
        assert_eq!(
            b_check_end,
            Some((EngramCommandExit::Code(0), true)),
            "current-turn focused Node check must preserve validator verdict ({mode})"
        );
        current_turn_mixed_verdicts.push((
            b_state,
            b_artifact_present,
            b_artifact_refusal,
            b_check_end,
        ));

        // Close Turn 2 and verify refusal isolation: a subsequent valid Turn 3
        // terminal reusing `ITEM` attaches its own artifact with no refusal.
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "turn/completed",
                "params": { "threadId": THREAD, "turn": { "id": "turn-curr-b", "status": "completed" } },
            }),
        );
        let (gen_c, _req_c, resp_c_tx, waiter_c_done) = make_start_turn(
            &turn,
            &runtime,
            &pending,
            &worktree_cwd,
            "Turn 3 valid follow-up focused Node",
        );
        resp_c_tx
            .send(Ok(json!({ "turn": { "id": "turn-curr-c" } })))
            .expect("send C reply");
        recv_within_guard(&waiter_c_done, "C reply").expect("C waiter");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "turn/started",
                "params": { "threadId": THREAD, "turn": { "id": "turn-curr-c" } },
            }),
        );
        const FOCUSED_NODE_CMD_2: &str =
            "node scripts/test-launcher.mjs focused -- node --test scripts/other.test.mjs";
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-curr-c",
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": FOCUSED_NODE_CMD_2 },
                },
            }),
        );
        turn.wait_for_snapshots();
        let exec_c = find_obs_id_for_gen(&turn, ITEM, gen_c);
        let run_id_c = "test-8ccc1111-2222-4333-8444-cccccccccccc";
        let dir_c = write_passed_ordinary_focused_run(
            &worktree,
            &turn.session_id,
            run_id_c,
            "node",
            &["--test", "scripts/other.test.mjs"],
            "node-test",
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-curr-c",
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": FOCUSED_NODE_CMD_2,
                        "status": "completed",
                        "exitCode": 0,
                        "aggregatedOutput": format!(
                            "RUN {}\nPASS {run_id_c} exit=0\nresults: {}\nfocused: passed exit=0 log={}\n",
                            dir_c.display(),
                            dir_c.join("results.json").display(),
                            dir_c.join("focused.log").display(),
                        ),
                    },
                },
            }),
        );
        turn.wait_for_snapshots();
        {
            let inner = turn.state.inner.lock().unwrap();
            let obs_c = &inner.test_run_observations[&exec_c];
            assert_eq!(
                obs_c.artifact.as_ref().map(|a| a.run_id.as_str()),
                Some(run_id_c),
                "subsequent valid Turn 3 terminal on reused ITEM must attach its own artifact ({mode})"
            );
            assert!(
                obs_c.native_completion_refusal.is_none(),
                "Turn 2 refusal must not leak onto valid Turn 3 observation ({mode})"
            );
        }
    }
    assert_eq!(
        current_turn_mixed_verdicts[0], current_turn_mixed_verdicts[1],
        "current-turn mixed-key >64 KiB replay and live delivery must match"
    );

    // 4k-iv. Single noncanonical `run_id` refusal parity across live and replay:
    //        a >64 KiB (<256 KiB) terminal with one absolute local RUN dir
    //        whose basename is noncanonical must persist `ArtifactRunIdInvalid`
    //        (`RunIdValid=false`), never `ArtifactLocatorAmbiguous`, on both
    //        replay and live delivery.
    let mut noncanonical_refusals = Vec::new();
    for (mode, reply_before_terminal) in [
        ("mixed_single_carry_noncanonical_run_id_replay", false),
        ("mixed_single_carry_noncanonical_run_id_live", true),
    ] {
        const FOCUSED_NODE_CMD: &str =
            "node scripts/test-launcher.mjs focused -- node --test scripts/sample.test.mjs";
        const SELECTED_FULL_CMD: &str = "node scripts/test-launcher.mjs full --input commit --request-message-id mailbox-message-11111111-2222-4333-8444-555555555555";
        let (turn, worktree) = two_turns(&format!("ordinary-reuse-{mode}"));
        turn.finish();
        let worktree_cwd = cwd(&worktree);
        let runtime = shared_runtime(&turn);
        let pending: CodexPendingRequestMap = Arc::new(Mutex::new(HashMap::new()));

        // Prior distinct ordinary A (`SIZE_TEST`) settles cleanly so `ITEM` is reused.
        let (_gen_a, _req_a, resp_a_tx, waiter_a_done) = make_start_turn(
            &turn,
            &runtime,
            &pending,
            &worktree_cwd,
            "Turn A noncanonical prior",
        );
        resp_a_tx
            .send(Ok(json!({ "turn": { "id": "turn-noncanon-a" } })))
            .expect("send A reply");
        recv_within_guard(&waiter_a_done, "noncanon A reply").expect("A waiter");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "turn/started",
                "params": { "threadId": THREAD, "turn": { "id": "turn-noncanon-a" } },
            }),
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-noncanon-a",
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": SIZE_TEST },
                },
            }),
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-noncanon-a",
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": SIZE_TEST,
                        "status": "completed",
                        "exitCode": 0,
                        "aggregatedOutput": PASSING,
                    },
                },
            }),
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "turn/completed",
                "params": { "threadId": THREAD, "turn": { "id": "turn-noncanon-a", "status": "completed" } },
            }),
        );

        // Sole open earlier ordinary C closes early via ID-less `turn/completed`.
        let (gen_c, _req_c, resp_c_tx, waiter_c_done) =
            make_start_turn(&turn, &runtime, &pending, &worktree_cwd, "Turn C noncanon");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({ "method": "turn/started", "params": { "threadId": THREAD, "turn": {} } }),
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": FOCUSED_NODE_CMD },
                },
            }),
        );
        turn.wait_for_snapshots();
        let exec_c = find_obs_id_for_gen(&turn, ITEM, gen_c);
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({ "method": "turn/completed", "params": { "threadId": THREAD, "turn": { "status": "completed" } } }),
        );

        let noncanonical_dir = EngramHost::run_artifact_directory(&worktree)
            .expect("runs root")
            .join("not-a-canonical-run-id");
        let noncanonical_output = format!(
            "RUN {}\n{}\n",
            noncanonical_dir.display(),
            "n".repeat(CODEX_DEFERRED_TERMINAL_BYTES + 4096),
        );
        let noncanonical_terminal = json!({
            "method": "item/completed",
            "params": {
                "threadId": THREAD,
                "turnId": "turn-noncanon-c",
                "item": {
                    "type": "commandExecution",
                    "id": ITEM,
                    "cwd": worktree_cwd,
                    "command": FOCUSED_NODE_CMD,
                    "status": "completed",
                    "exitCode": 0,
                    "aggregatedOutput": noncanonical_output,
                },
            }
        });

        if !reply_before_terminal {
            send_codex_msg(&turn, &runtime, &pending, &noncanonical_terminal);
        } else {
            resp_c_tx
                .send(Ok(json!({ "turn": { "id": "turn-noncanon-c" } })))
                .expect("send noncanon C reply");
            recv_within_guard(&waiter_c_done, "noncanon C reply first").expect("C waiter");
        }

        // Selected FULL joins `ITEM` before C settles.
        let (_gen_sel, _req_sel, resp_sel_tx, waiter_sel_done) = make_start_turn(
            &turn,
            &runtime,
            &pending,
            &worktree_cwd,
            "Turn S selected noncanon",
        );
        resp_sel_tx
            .send(Ok(json!({ "turn": { "id": "turn-noncanon-sel" } })))
            .expect("send sel reply");
        recv_within_guard(&waiter_sel_done, "noncanon sel reply").expect("sel waiter");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "turn/started",
                "params": { "threadId": THREAD, "turn": { "id": "turn-noncanon-sel" } },
            }),
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-noncanon-sel",
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": SELECTED_FULL_CMD },
                },
            }),
        );
        turn.wait_for_snapshots();

        if !reply_before_terminal {
            resp_c_tx
                .send(Ok(json!({ "turn": { "id": "turn-noncanon-c" } })))
                .expect("send noncanon C replay reply");
            recv_within_guard(&waiter_c_done, "noncanon C replay reply").expect("C waiter");
        } else {
            send_codex_msg(&turn, &runtime, &pending, &noncanonical_terminal);
        }
        wait_for_carried_snapshots(&turn);

        let (c_artifact_present, c_refusal) = {
            let inner = turn.state.inner.lock().unwrap();
            let obs_c = &inner.test_run_observations[&exec_c];
            (
                obs_c.artifact.is_some(),
                obs_c.native_completion_refusal.clone(),
            )
        };
        assert!(
            !c_artifact_present,
            "noncanonical run_id must not attach an artifact ({mode})"
        );
        assert_eq!(
            c_refusal,
            Some(TestRunNativeCompletionRefusal::new(
                TestRunNativeCompletionPhase::ArtifactAssociation,
                TestRunNativeCompletionRefusalCode::ArtifactRunIdInvalid,
                &[(TestRunNativeCompletionFact::RunIdValid, false)],
            )),
            "single noncanonical run_id must persist ArtifactRunIdInvalid ({mode})"
        );
        noncanonical_refusals.push(c_refusal);
    }
    assert_eq!(
        noncanonical_refusals[0], noncanonical_refusals[1],
        "noncanonical run_id refusal must match between replay and live delivery"
    );

    // 4k-v. Compacted replay parity for:
    //       (a) valid `results: .../results.json` followed by trailing
    //           non-locator diagnostic `results: relative/...` (no RUN/STARTED),
    //       (b) `Parsed` routing alongside a native-absolute indented
    //           over-length `RUN` line (`ArtifactLocatorInvalid` refusal parity)
    //           both on still-open and closed-before-reply (`ByUnboundLocator`)
    //           turns,
    //       (c) 64 KiB JSON marker fallback where `Associate` still fits within
    //           the 64 KiB evidence budget (valid artifact preserved without
    //           changing truncated check-verdict behavior),
    //       (d) 64 KiB JSON marker fallback where `marker + Associate` exceeds
    //           the 64 KiB evidence budget (`Associate` downgraded to
    //           `Suppress`: no artifact, no synthesized refusal), and
    //       (e) 64 KiB JSON marker boundary for `Refuse`: stripping the optional
    //           marker preserves `Refuse` within 64 KiB, and just above the
    //           minimum envelope + `Refuse` threshold settles safely without
    //           exceeding the budget, attaching an artifact, or granting credit.
    #[derive(Clone, Copy)]
    enum CompactedArtifactCase {
        TrailingDiagnosticAssociates,
        C1ControlStageLineAssociates,
        ParsedIndentedOverlengthRunRefuses,
        ClosedBeforeReplyIndentedOverlengthRunRefuses,
        JsonOverflowMarkerPreservesAssociate,
        JsonOverflowEvidenceBudgetSuppressesAssociate,
        JsonOverflowRefuseStripsMarkerToFit,
        JsonOverflowRefuseAboveMinimumDowngradesSafely,
    }
    for (variant, case_kind) in [
        (
            "trailing_diagnostic_results_associates",
            CompactedArtifactCase::TrailingDiagnosticAssociates,
        ),
        (
            "c1_control_stage_line_associates",
            CompactedArtifactCase::C1ControlStageLineAssociates,
        ),
        (
            "parsed_indented_overlength_run_refuses",
            CompactedArtifactCase::ParsedIndentedOverlengthRunRefuses,
        ),
        (
            "closed_before_reply_indented_overlength_run_refuses",
            CompactedArtifactCase::ClosedBeforeReplyIndentedOverlengthRunRefuses,
        ),
        (
            "json_overflow_marker_preserves_associate",
            CompactedArtifactCase::JsonOverflowMarkerPreservesAssociate,
        ),
        (
            "json_overflow_evidence_budget_suppresses_associate",
            CompactedArtifactCase::JsonOverflowEvidenceBudgetSuppressesAssociate,
        ),
        (
            "json_overflow_refuse_strips_marker_to_fit",
            CompactedArtifactCase::JsonOverflowRefuseStripsMarkerToFit,
        ),
        (
            "json_overflow_refuse_above_minimum_downgrades_safely",
            CompactedArtifactCase::JsonOverflowRefuseAboveMinimumDowngradesSafely,
        ),
    ] {
        let mut variant_verdicts = Vec::new();
        for (order, reply_before_terminal) in [("replay", false), ("live", true)] {
            const FOCUSED_NODE_CMD: &str =
                "node scripts/test-launcher.mjs focused -- node --test scripts/sample.test.mjs";
            const FOCUSED_CARGO_CMD: &str =
                "node scripts/test-launcher.mjs focused -- cargo test --lib";
            const FOCUSED_NODE_CMD_2: &str =
                "node scripts/test-launcher.mjs focused -- node --test scripts/other.test.mjs";
            const SELECTED_FULL_CMD: &str = "node scripts/test-launcher.mjs full --input commit --request-message-id mailbox-message-11111111-2222-4333-8444-555555555555";
            let turn_2_cmd = if matches!(
                case_kind,
                CompactedArtifactCase::C1ControlStageLineAssociates
            ) {
                FOCUSED_CARGO_CMD
            } else {
                FOCUSED_NODE_CMD
            };
            let mode = format!("{variant}_{order}");
            let (turn, worktree) = two_turns(&format!("ordinary-reuse-{mode}"));
            turn.finish();
            let worktree_cwd = cwd(&worktree);
            let runtime = shared_runtime(&turn);
            let pending: CodexPendingRequestMap = Arc::new(Mutex::new(HashMap::new()));

            // Turn 1: for pure-ordinary closed-before-reply (`ByUnboundLocator`),
            // settle an earlier ordinary check on `ITEM`; for the mixed-key cases,
            // settle an earlier selected FULL on `ITEM`.
            let turn_1_cmd = if matches!(
                case_kind,
                CompactedArtifactCase::ClosedBeforeReplyIndentedOverlengthRunRefuses
            ) {
                FOCUSED_NODE_CMD
            } else {
                SELECTED_FULL_CMD
            };
            let (_gen_sel, _req_sel, resp_sel_tx, waiter_sel_done) = make_start_turn(
                &turn,
                &runtime,
                &pending,
                &worktree_cwd,
                "Turn 1 settled earlier command",
            );
            resp_sel_tx
                .send(Ok(json!({ "turn": { "id": "turn-compacted-sel-1" } })))
                .expect("send sel reply");
            recv_within_guard(&waiter_sel_done, "sel reply").expect("sel waiter");
            send_codex_msg(
                &turn,
                &runtime,
                &pending,
                &json!({
                    "method": "turn/started",
                    "params": { "threadId": THREAD, "turn": { "id": "turn-compacted-sel-1" } },
                }),
            );
            send_codex_msg(
                &turn,
                &runtime,
                &pending,
                &json!({
                    "method": "item/started",
                    "params": {
                        "threadId": THREAD,
                        "turnId": "turn-compacted-sel-1",
                        "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": turn_1_cmd },
                    },
                }),
            );
            turn.wait_for_snapshots();
            send_codex_msg(
                &turn,
                &runtime,
                &pending,
                &json!({
                    "method": "item/completed",
                    "params": {
                        "threadId": THREAD,
                        "turnId": "turn-compacted-sel-1",
                        "item": {
                            "type": "commandExecution",
                            "id": ITEM,
                            "cwd": worktree_cwd,
                            "command": turn_1_cmd,
                            "status": "completed",
                            "exitCode": 0,
                            "aggregatedOutput": "ok\n",
                        },
                    },
                }),
            );
            send_codex_msg(
                &turn,
                &runtime,
                &pending,
                &json!({
                    "method": "turn/completed",
                    "params": { "threadId": THREAD, "turn": { "id": "turn-compacted-sel-1", "status": "completed" } },
                }),
            );

            // Turn 2: current foreground focused Node check during ID-less start.
            let run_id_b = "test-9bbb1111-2222-4333-8444-bbbbbbbbbbbb";
            let turn_id_b = match case_kind {
                CompactedArtifactCase::JsonOverflowEvidenceBudgetSuppressesAssociate
                | CompactedArtifactCase::JsonOverflowRefuseStripsMarkerToFit => {
                    let probe_frame = json!({
                        "method": "item/completed",
                        "params": {
                            "threadId": THREAD,
                            "turnId": "turn-compacted-b-",
                            "item": {
                                "type": "commandExecution",
                                "id": ITEM,
                                "command": FOCUSED_NODE_CMD,
                                "cwd": &worktree_cwd,
                                "status": "completed",
                                "exitCode": 0,
                                "aggregatedOutput": "[output truncated while awaiting turn confirmation]",
                            }
                        }
                    });
                    let base_len = serde_json::to_string(&probe_frame).unwrap().len();
                    let headroom = match case_kind {
                        CompactedArtifactCase::JsonOverflowEvidenceBudgetSuppressesAssociate => 64,
                        // Conservative `Refuse` cost (120 B) exceeds 60 B
                        // headroom with the 72-byte marker present, so stripping
                        // the marker yields 132 B headroom >= 120 B and keeps
                        // the exact refusal strictly within 64 KiB.
                        CompactedArtifactCase::JsonOverflowRefuseStripsMarkerToFit => 60,
                        _ => unreachable!(),
                    };
                    let pad_len = CODEX_DEFERRED_TERMINAL_BYTES
                        .saturating_sub(base_len)
                        .saturating_sub(headroom);
                    format!("turn-compacted-b-{}", "t".repeat(pad_len))
                }
                CompactedArtifactCase::JsonOverflowRefuseAboveMinimumDowngradesSafely => {
                    // Size `turnId` so the minimal envelope WITHOUT
                    // `aggregatedOutput` fits within 64 KiB with only 60 bytes
                    // left (less than the conservative refusal cost of 120 B).
                    let probe_frame = json!({
                        "method": "item/completed",
                        "params": {
                            "threadId": THREAD,
                            "turnId": "turn-compacted-b-",
                            "item": {
                                "type": "commandExecution",
                                "id": ITEM,
                                "command": FOCUSED_NODE_CMD,
                                "cwd": &worktree_cwd,
                                "status": "completed",
                                "exitCode": 0,
                            }
                        }
                    });
                    let base_len = serde_json::to_string(&probe_frame).unwrap().len();
                    let pad_len = CODEX_DEFERRED_TERMINAL_BYTES
                        .saturating_sub(base_len)
                        .saturating_sub(60);
                    format!("turn-compacted-b-{}", "t".repeat(pad_len))
                }
                _ => "turn-compacted-b".to_owned(),
            };
            let (gen_b, _req_b, resp_b_tx, waiter_b_done) = make_start_turn(
                &turn,
                &runtime,
                &pending,
                &worktree_cwd,
                "Turn 2 compacted focused Node",
            );
            send_codex_msg(
                &turn,
                &runtime,
                &pending,
                &json!({ "method": "turn/started", "params": { "threadId": THREAD, "turn": {} } }),
            );
            send_codex_msg(
                &turn,
                &runtime,
                &pending,
                &json!({
                    "method": "item/started",
                    "params": {
                        "threadId": THREAD,
                        "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": turn_2_cmd },
                    },
                }),
            );
            turn.wait_for_snapshots();
            let exec_b = find_obs_id_for_gen(&turn, ITEM, gen_b);
            let dir_b = if matches!(
                case_kind,
                CompactedArtifactCase::C1ControlStageLineAssociates
            ) {
                write_passed_ordinary_focused_run(
                    &worktree,
                    &turn.session_id,
                    run_id_b,
                    "cargo",
                    &["test", "--lib"],
                    "cargo-libtest",
                )
            } else {
                write_passed_ordinary_focused_run(
                    &worktree,
                    &turn.session_id,
                    run_id_b,
                    "node",
                    &["--test", "scripts/sample.test.mjs"],
                    "node-test",
                )
            };
            if matches!(
                case_kind,
                CompactedArtifactCase::JsonOverflowEvidenceBudgetSuppressesAssociate
            ) {
                assert!(
                    dir_b.as_os_str().len() + run_id_b.len() > 64,
                    "associate evidence must exceed the remaining 64-byte budget headroom"
                );
            }
            // Text-only over-length RUN built from the native absolute `dir_b`
            // with the smallest suffix exceeding the routing reader's
            // `TEST_RUN_PATH_MAX_BYTES + 16` line buffer (never created on
            // disk; portable across POSIX and Windows): mixed-selected keys
            // still reach artifact refusal (`ArtifactLocatorInvalid`), while
            // pure-ordinary keys classify `RUN` + over-cap indented `RUN` as
            // `Contradictory` (`Unknown`, no artifact) identically on live and
            // compacted replay.
            let dir_b_display = dir_b.display().to_string();
            let overlength_suffix_len = (TEST_RUN_PATH_MAX_BYTES + 16)
                .saturating_sub(dir_b_display.len())
                .saturating_add(1);
            let overlength_run_path = dir_b.join("z".repeat(overlength_suffix_len));
            assert!(
                overlength_run_path.is_absolute(),
                "synthetic over-length RUN must be natively absolute"
            );
            assert!(
                overlength_run_path.to_string_lossy().len() > TEST_RUN_PATH_MAX_BYTES,
                "synthetic over-length RUN must exceed TEST_RUN_PATH_MAX_BYTES"
            );
            let output = match case_kind {
                CompactedArtifactCase::TrailingDiagnosticAssociates => format!(
                    "{}\nPASS {run_id_b} exit=0\nresults: {}\nfocused: passed exit=0 log={}\nresults: relative/not-absolute.json\n",
                    "q".repeat(CODEX_DEFERRED_TERMINAL_BYTES + 4096),
                    dir_b.join("results.json").display(),
                    dir_b.join("focused.log").display(),
                ),
                CompactedArtifactCase::C1ControlStageLineAssociates => format!(
                    "{}\nPASS {run_id_b} exit=0\nresults: {}\n\u{009b}focused: passed exit=0 log={}\n",
                    "q".repeat(CODEX_DEFERRED_TERMINAL_BYTES + 4096),
                    dir_b.join("results.json").display(),
                    dir_b.join("focused.log").display(),
                ),
                CompactedArtifactCase::ParsedIndentedOverlengthRunRefuses
                | CompactedArtifactCase::ClosedBeforeReplyIndentedOverlengthRunRefuses => format!(
                    "RUN {}\n  RUN {}\n{}\nPASS {run_id_b} exit=0\nresults: {}\nfocused: passed exit=0 log={}\n",
                    dir_b.display(),
                    overlength_run_path.display(),
                    "q".repeat(CODEX_DEFERRED_TERMINAL_BYTES + 4096),
                    dir_b.join("results.json").display(),
                    dir_b.join("focused.log").display(),
                ),
                CompactedArtifactCase::JsonOverflowMarkerPreservesAssociate
                | CompactedArtifactCase::JsonOverflowEvidenceBudgetSuppressesAssociate => format!(
                    "{}\nPASS {run_id_b} exit=0 {}\nresults: {}\nfocused: passed exit=0 log={}\n",
                    "q".repeat(40 * 1024),
                    "\x1b[0m".repeat(7_500),
                    dir_b.join("results.json").display(),
                    dir_b.join("focused.log").display(),
                ),
                CompactedArtifactCase::JsonOverflowRefuseStripsMarkerToFit
                | CompactedArtifactCase::JsonOverflowRefuseAboveMinimumDowngradesSafely => format!(
                    "RUN {}\n  RUN {}\n{}\nPASS {run_id_b} exit=0 {}\nresults: {}\nfocused: passed exit=0 log={}\n",
                    dir_b.display(),
                    overlength_run_path.display(),
                    "q".repeat(40 * 1024),
                    "\x1b[0m".repeat(7_500),
                    dir_b.join("results.json").display(),
                    dir_b.join("focused.log").display(),
                ),
            };
            assert!(output.len() > CODEX_DEFERRED_TERMINAL_BYTES);
            assert!(output.len() < 256 * 1024);
            let terminal = json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "turnId": turn_id_b,
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": turn_2_cmd,
                        "status": "completed",
                        "exitCode": 0,
                        "aggregatedOutput": output,
                    },
                }
            });

            let mut successor_exec_id = None;
            let mut successor_reply_tx = None;
            let mut successor_waiter = None;
            if matches!(
                case_kind,
                CompactedArtifactCase::ClosedBeforeReplyIndentedOverlengthRunRefuses
            ) {
                if !reply_before_terminal {
                    // Turn 2's terminal arrives during ID-less start, then Turn 2
                    // closes early BEFORE Turn 2's `turn/start` reply, and Turn 3
                    // opens on the reused `ITEM` before Turn 2's reply replays
                    // Turn 2's closed queue via `ByUnboundLocator`.
                    send_codex_msg(&turn, &runtime, &pending, &terminal);
                    send_codex_msg(
                        &turn,
                        &runtime,
                        &pending,
                        &json!({
                            "method": "turn/completed",
                            "params": { "threadId": THREAD, "turn": { "status": "completed" } },
                        }),
                    );
                    let (gen_c, _req_c, resp_c_tx, waiter_c_done) = make_start_turn(
                        &turn,
                        &runtime,
                        &pending,
                        &worktree_cwd,
                        "Turn 3 successor on reused item",
                    );
                    send_codex_msg(
                        &turn,
                        &runtime,
                        &pending,
                        &json!({
                            "method": "turn/started",
                            "params": { "threadId": THREAD, "turn": {} },
                        }),
                    );
                    send_codex_msg(
                        &turn,
                        &runtime,
                        &pending,
                        &json!({
                            "method": "item/started",
                            "params": {
                                "threadId": THREAD,
                                "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": FOCUSED_NODE_CMD_2 },
                            },
                        }),
                    );
                    turn.wait_for_snapshots();
                    successor_exec_id = Some(find_obs_id_for_gen(&turn, ITEM, gen_c));
                    successor_reply_tx = Some(resp_c_tx);
                    successor_waiter = Some(waiter_c_done);

                    resp_b_tx
                        .send(Ok(json!({ "turn": { "id": turn_id_b } })))
                        .expect("send B closed replay reply");
                    recv_within_guard(&waiter_b_done, "B closed replay reply").expect("B waiter");
                    wait_for_carried_snapshots(&turn);
                } else {
                    // Live counterpart: Turn 2 confirms first, closes early while
                    // running, Turn 3 opens on `ITEM`, then Turn 2's live
                    // terminal arrives via `ByUnboundLocator`.
                    resp_b_tx
                        .send(Ok(json!({ "turn": { "id": turn_id_b } })))
                        .expect("send B live reply");
                    recv_within_guard(&waiter_b_done, "B live reply").expect("B waiter");
                    send_codex_msg(
                        &turn,
                        &runtime,
                        &pending,
                        &json!({
                            "method": "turn/completed",
                            "params": { "threadId": THREAD, "turn": { "id": turn_id_b, "status": "completed" } },
                        }),
                    );
                    let (gen_c, _req_c, resp_c_tx, waiter_c_done) = make_start_turn(
                        &turn,
                        &runtime,
                        &pending,
                        &worktree_cwd,
                        "Turn 3 successor on reused item",
                    );
                    resp_c_tx
                        .send(Ok(json!({ "turn": { "id": "turn-compacted-c" } })))
                        .expect("send C live reply");
                    recv_within_guard(&waiter_c_done, "C live reply").expect("C waiter");
                    send_codex_msg(
                        &turn,
                        &runtime,
                        &pending,
                        &json!({
                            "method": "turn/started",
                            "params": { "threadId": THREAD, "turn": { "id": "turn-compacted-c" } },
                        }),
                    );
                    send_codex_msg(
                        &turn,
                        &runtime,
                        &pending,
                        &json!({
                            "method": "item/started",
                            "params": {
                                "threadId": THREAD,
                                "turnId": "turn-compacted-c",
                                "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": FOCUSED_NODE_CMD_2 },
                            },
                        }),
                    );
                    turn.wait_for_snapshots();
                    successor_exec_id = Some(find_obs_id_for_gen(&turn, ITEM, gen_c));
                    send_codex_msg(&turn, &runtime, &pending, &terminal);
                    wait_for_carried_snapshots(&turn);
                }
            } else if !reply_before_terminal {
                send_codex_msg(&turn, &runtime, &pending, &terminal);
                resp_b_tx
                    .send(Ok(json!({ "turn": { "id": turn_id_b } })))
                    .expect("send B replay reply");
                recv_within_guard(&waiter_b_done, "B replay reply").expect("B waiter");
            } else {
                resp_b_tx
                    .send(Ok(json!({ "turn": { "id": turn_id_b } })))
                    .expect("send B live reply");
                recv_within_guard(&waiter_b_done, "B live reply").expect("B waiter");
                send_codex_msg(&turn, &runtime, &pending, &terminal);
            }
            turn.wait_for_snapshots();

            let (b_state, b_artifact_run_id, b_refusal) = {
                let inner = turn.state.inner.lock().unwrap();
                let obs_b = &inner.test_run_observations[&exec_b];
                if let Some(exec_c) = successor_exec_id.as_deref() {
                    let obs_c = &inner.test_run_observations[exec_c];
                    assert_eq!(
                        obs_c.summary.state,
                        TestRunState::Running,
                        "successor Turn 3 must stay Running untouched ({mode})"
                    );
                    assert!(
                        obs_c.artifact.is_none() && obs_c.native_completion_refusal.is_none(),
                        "successor Turn 3 must receive neither artifact nor refusal ({mode})"
                    );
                }
                (
                    obs_b.summary.state,
                    obs_b.artifact.as_ref().map(|a| a.run_id.clone()),
                    obs_b.native_completion_refusal.clone(),
                )
            };
            if let (Some(tx), Some(done)) = (successor_reply_tx, successor_waiter) {
                let _ = tx.send(Ok(json!({ "turn": { "id": "turn-compacted-c" } })));
                let _ = recv_within_guard(&done, "C cleanup reply");
            }
            let b_check_end = turn.record(|record| {
                record
                    .engram
                    .active_turn_checks
                    .iter()
                    .rev()
                    .find(|c| c.key == ITEM)
                    .and_then(|c| c.end.as_ref())
                    .map(|end| (end.exit, end.showed_passing_tests))
            });
            let expected_overlength_refusal = Some(TestRunNativeCompletionRefusal::new(
                TestRunNativeCompletionPhase::ArtifactAssociation,
                TestRunNativeCompletionRefusalCode::ArtifactLocatorInvalid,
                &[
                    (TestRunNativeCompletionFact::LocatorAbsolute, true),
                    (TestRunNativeCompletionFact::LocatorWithinBound, false),
                    (TestRunNativeCompletionFact::LocatorLocal, true),
                ],
            ));
            match case_kind {
                CompactedArtifactCase::ClosedBeforeReplyIndentedOverlengthRunRefuses => {
                    assert_eq!(
                        b_state,
                        TestRunState::Unknown,
                        "pure-ordinary RUN + over-length indented RUN must settle Unknown identically on live and replay ({mode})"
                    );
                    assert!(
                        b_artifact_run_id.is_none(),
                        "contradictory indented over-length RUN must not attach artifact ({mode})"
                    );
                }
                CompactedArtifactCase::TrailingDiagnosticAssociates
                | CompactedArtifactCase::C1ControlStageLineAssociates
                | CompactedArtifactCase::JsonOverflowMarkerPreservesAssociate => {
                    assert_eq!(b_state, TestRunState::Passed, "obs state ({mode})");
                    assert_eq!(
                        b_artifact_run_id.as_deref(),
                        Some(run_id_b),
                        "valid results.json must attach artifact ({mode})"
                    );
                    assert!(
                        b_refusal.is_none(),
                        "valid results.json must persist no refusal ({mode}): {b_refusal:?}"
                    );
                    if matches!(
                        case_kind,
                        CompactedArtifactCase::C1ControlStageLineAssociates
                    ) {
                        assert_eq!(
                            b_check_end,
                            Some((EngramCommandExit::Code(0), true)),
                            "C1 control-prefixed stage line must preserve passing test evidence ({mode})"
                        );
                    }
                }
                CompactedArtifactCase::ParsedIndentedOverlengthRunRefuses
                | CompactedArtifactCase::JsonOverflowRefuseStripsMarkerToFit => {
                    assert_eq!(b_state, TestRunState::Passed, "obs state ({mode})");
                    assert!(
                        b_artifact_run_id.is_none(),
                        "indented over-length RUN must not attach artifact ({mode})"
                    );
                    assert_eq!(
                        b_refusal, expected_overlength_refusal,
                        "indented over-length RUN must persist ArtifactLocatorInvalid ({mode})"
                    );
                }
                CompactedArtifactCase::JsonOverflowEvidenceBudgetSuppressesAssociate => {
                    assert_eq!(b_state, TestRunState::Passed, "obs state ({mode})");
                    if reply_before_terminal {
                        assert_eq!(
                            b_artifact_run_id.as_deref(),
                            Some(run_id_b),
                            "live delivery with valid artifact must still attach ({mode})"
                        );
                    } else {
                        assert!(
                            b_artifact_run_id.is_none(),
                            "evidence-budget overflow on marker fallback must suppress Associate ({mode})"
                        );
                    }
                    assert!(
                        b_refusal.is_none(),
                        "evidence-budget suppression must not synthesize a refusal ({mode}): {b_refusal:?}"
                    );
                }
                CompactedArtifactCase::JsonOverflowRefuseAboveMinimumDowngradesSafely => {
                    assert_eq!(b_state, TestRunState::Passed, "obs state ({mode})");
                    assert!(
                        b_artifact_run_id.is_none(),
                        "over-budget refusal fallback must never attach an artifact ({mode})"
                    );
                    if reply_before_terminal {
                        assert_eq!(
                            b_refusal, expected_overlength_refusal,
                            "live delivery must still record ArtifactLocatorInvalid ({mode})"
                        );
                    } else {
                        assert!(
                            b_refusal.is_none(),
                            "minimal-envelope overflow must drop Refuse to stay within 64 KiB ({mode}): {b_refusal:?}"
                        );
                        assert_eq!(
                            b_check_end,
                            Some((EngramCommandExit::Unknown, false)),
                            "minimal-envelope overflow must grant no check credit ({mode})"
                        );
                    }
                }
            }
            variant_verdicts.push((b_state, b_artifact_run_id, b_refusal, b_check_end));
        }
        match case_kind {
            CompactedArtifactCase::TrailingDiagnosticAssociates
            | CompactedArtifactCase::C1ControlStageLineAssociates
            | CompactedArtifactCase::ParsedIndentedOverlengthRunRefuses
            | CompactedArtifactCase::ClosedBeforeReplyIndentedOverlengthRunRefuses
            | CompactedArtifactCase::JsonOverflowMarkerPreservesAssociate
            | CompactedArtifactCase::JsonOverflowRefuseStripsMarkerToFit => {
                assert_eq!(
                    variant_verdicts[0], variant_verdicts[1],
                    "replay and live delivery must match for {variant}"
                );
            }
            CompactedArtifactCase::JsonOverflowEvidenceBudgetSuppressesAssociate
            | CompactedArtifactCase::JsonOverflowRefuseAboveMinimumDowngradesSafely => {}
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ordinary_reused_item_r36_closed_pending_handoff_and_launch_only_locator_parity() {
    let make_start_turn = |turn: &EOCheckedTurn,
                           runtime: &SharedCodexRuntime,
                           pending: &CodexPendingRequestMap,
                           worktree_cwd: &str,
                           prompt: &str| {
        dispatch_next_turn(turn);
        let turn_gen = turn.record(|record| record.active_turn_generation);
        let mut writer = Vec::new();
        handle_shared_codex_start_turn(
            &mut writer,
            pending,
            &turn.state,
            &runtime.runtime_id,
            &runtime.sessions,
            &runtime.thread_sessions,
            None,
            &turn.session_id,
            THREAD,
            None,
            CodexPromptCommand {
                active_turn_generation: turn_gen,
                approval_policy: CodexApprovalPolicy::Never,
                attachments: Vec::new(),
                cwd: worktree_cwd.to_owned(),
                model: "gpt-5.4".to_owned(),
                prompt: prompt.to_owned(),
                reasoning_effort: CodexReasoningEffort::Medium,
                service_tier: None,
                resume_thread_id: None,
                sandbox_mode: CodexSandboxMode::WorkspaceWrite,
                delivery_receipt: None,
            },
        )
        .expect("start_turn should arm pending request");
        let (req, tx) = take_pending_codex_request(pending);
        let done = register_codex_reply_waiter_done(&req);
        (turn_gen, req, tx, done)
    };

    let write_passed_detached_focused_run_at =
        |worktree: &FsPath, session_id: &str, run_id: &str, args: &[&str], ts: &str| -> PathBuf {
            let worktree_cwd = cwd(worktree);
            let dir = prepare_ordinary_focused_run_dir(worktree, run_id);
            let source_id = json!({
                "commit": "1111111111111111111111111111111111111111",
                "tree": "2222222222222222222222222222222222222222",
                "git_delta": {
                    "sha256": "3333333333333333333333333333333333333333333333333333333333333333",
                    "dirty": false,
                    "gitlinks": []
                }
            });
            let mut stage_command = vec![
                worktree
                    .join("bin")
                    .join("cargo")
                    .to_string_lossy()
                    .into_owned(),
            ];
            stage_command.extend(args.iter().map(|arg| (*arg).to_owned()));
            fs::write(
                dir.join("request.json"),
                serde_json::to_vec(&json!({
                    "runId": run_id,
                    "root": worktree_cwd,
                    "owner": session_id,
                    "full": false,
                    "detached": true,
                    "input": "commit",
                    "started": ts,
                    "creatorPid": std::process::id(),
                    "sourceId": source_id,
                    "stages": [{"name": "focused", "command": "cargo", "args": args}],
                }))
                .unwrap(),
            )
            .unwrap();
            fs::write(
                dir.join("results.json"),
                serde_json::to_vec(&json!({
                    "runId": run_id,
                    "owner": session_id,
                    "started": ts,
                    "ended": ts,
                    "state": "passed",
                    "exitCode": 0,
                    "sourceIdBefore": source_id,
                    "sourceIdAfter": source_id,
                    "stages": [{
                        "name": "focused",
                        "state": "passed",
                        "code": 0,
                        "command": stage_command,
                        "cwd": worktree_cwd,
                        "started": ts,
                        "ended": ts,
                        "tests": {
                            "runner": "cargo-libtest",
                            "passed": 2,
                            "failed": 0,
                            "ignored": 0
                        }
                    }],
                }))
                .unwrap(),
            )
            .unwrap();
            dir
        };

    let mut red_failures: Vec<String> = Vec::new();

    // 1. M1: Provisional successor C queues a tagged detached-focused start +
    //    locatorless completion on reused ITEM while earlier closed B has
    //    SIZE_TEST open, then C closes ID-less BEFORE either reply (still
    //    `launch_calls.pending`, not yet in `closed_queues`). Across all four
    //    orders: the three within-budget orders (`c_replies_first`,
    //    `b_replies_first`, `b_refused`, at `BUDGET - 1ns`) must finish C's
    //    single card cleanly without leaving it Running, while the cutoff
    //    order (`b_replies_first_at_budget_cutoff`, at exact `BUDGET`) refuses
    //    the expired closed start and produces no C card; in every order B
    //    stays Running and nothing forwards or duplicates onto a future turn D.
    const DETACHED_C_CMD: &str = "node scripts/test-launcher.mjs focused --detach --input commit -- cargo test --lib closed_c_handoff";
    for order in [
        "c_replies_first",
        "b_replies_first",
        "b_refused",
        "b_replies_first_at_budget_cutoff",
    ] {
        let (turn, worktree) = two_turns(&format!("ordinary-reuse-r36-m1-closed-c-{order}"));
        let worktree_cwd = cwd(&worktree);
        let runtime = shared_runtime(&turn);
        let pending: CodexPendingRequestMap = Arc::new(Mutex::new(HashMap::new()));

        let gen_a = activate_codex_turn(&turn, &runtime, "turn-r36-m1-a");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-r36-m1-a",
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": SIZE_TEST },
                }
            }),
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-r36-m1-a",
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": SIZE_TEST,
                        "status": "completed",
                        "exitCode": 0,
                        "aggregatedOutput": PASSING,
                    },
                }
            }),
        );
        turn.wait_for_snapshots();
        let _ = find_obs_id_for_gen(&turn, ITEM, gen_a);
        turn.finish();
        mark_codex_turn_idle(&turn, &runtime, "turn-r36-m1-a");

        // Turn 2 (B): SIZE_TEST open across ID-less close.
        let (gen_b, _req_b, resp_b_tx, waiter_b_done) =
            make_start_turn(&turn, &runtime, &pending, &worktree_cwd, "Turn B (R36 M1)");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({ "method": "turn/started", "params": { "threadId": THREAD, "turn": {} } }),
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": SIZE_TEST },
                }
            }),
        );
        turn.wait_for_snapshots();
        let exec_b = find_obs_id_for_gen(&turn, ITEM, gen_b);
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({ "method": "turn/completed", "params": { "threadId": THREAD, "turn": { "status": "completed" } } }),
        );

        // Turn 3 (C): provisional; tagged detached-focused start defers in C's
        // queue, tagged locatorless completion parks in B's closed queue, then
        // C closes ID-less BEFORE either reply (still `launch_calls.pending`).
        let (_gen_c, req_c, resp_c_tx, waiter_c_done) =
            make_start_turn(&turn, &runtime, &pending, &worktree_cwd, "Turn C (R36 M1)");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({ "method": "turn/started", "params": { "threadId": THREAD, "turn": {} } }),
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-r36-m1-c",
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": DETACHED_C_CMD },
                }
            }),
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-r36-m1-c",
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": DETACHED_C_CMD,
                        "status": "completed",
                        "exitCode": 0,
                        "aggregatedOutput": "detached ok\n",
                    },
                }
            }),
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({ "method": "turn/completed", "params": { "threadId": THREAD, "turn": { "status": "completed" } } }),
        );
        let closed_age = if order == "b_replies_first_at_budget_cutoff" {
            TEST_RUN_REGISTRATION_DURABILITY_BUDGET
        } else {
            TEST_RUN_REGISTRATION_DURABILITY_BUDGET - std::time::Duration::from_nanos(1)
        };
        set_closed_replay_elapsed(&runtime, &turn.session_id, &req_c, closed_age);

        match order {
            "c_replies_first" => {
                resp_c_tx
                    .send(Ok(json!({ "turn": { "id": "turn-r36-m1-c" } })))
                    .expect("send C reply");
                recv_within_guard(&waiter_c_done, "R36 M1 C reply").expect("C waiter");
                resp_b_tx
                    .send(Ok(json!({ "turn": { "id": "turn-r36-m1-b" } })))
                    .expect("send B reply");
                recv_within_guard(&waiter_b_done, "R36 M1 B reply").expect("B waiter");
            }
            "b_replies_first" | "b_replies_first_at_budget_cutoff" => {
                resp_b_tx
                    .send(Ok(json!({ "turn": { "id": "turn-r36-m1-b" } })))
                    .expect("send B reply");
                recv_within_guard(&waiter_b_done, "R36 M1 B reply").expect("B waiter");
                resp_c_tx
                    .send(Ok(json!({ "turn": { "id": "turn-r36-m1-c" } })))
                    .expect("send C reply");
                recv_within_guard(&waiter_c_done, "R36 M1 C reply").expect("C waiter");
            }
            "b_refused" => {
                resp_b_tx
                    .send(Err(CodexResponseError::JsonRpc("refused B".to_owned())))
                    .expect("send B refusal");
                recv_within_guard(&waiter_b_done, "R36 M1 B refusal").expect("B waiter");
                resp_c_tx
                    .send(Ok(json!({ "turn": { "id": "turn-r36-m1-c" } })))
                    .expect("send C reply");
                recv_within_guard(&waiter_c_done, "R36 M1 C reply").expect("C waiter");
            }
            _ => unreachable!(),
        }
        wait_for_carried_snapshots(&turn);
        turn.wait_for_snapshots();

        let expected_c_cards = if order == "b_replies_first_at_budget_cutoff" {
            Vec::new()
        } else {
            vec![CommandStatus::Success]
        };
        let c_cards: Vec<CommandStatus> = turn.record(|record| {
            record
                .session
                .messages
                .iter()
                .filter_map(|m| match m {
                    Message::Command {
                        command, status, ..
                    } if command == DETACHED_C_CMD => Some(*status),
                    _ => None,
                })
                .collect()
        });
        let b_state = turn.state.inner.lock().unwrap().test_run_observations[&exec_b]
            .summary
            .state;
        if c_cards != expected_c_cards || b_state != TestRunState::Running {
            red_failures.push(format!(
                "M1/{order}: c_cards={c_cards:?} (expected {expected_c_cards:?}), b_state={b_state:?} (expected Running)"
            ));
        }

        // Start a future Turn D and verify C's terminal was neither forwarded nor duplicated.
        let (_gen_d, _req_d, resp_d_tx, waiter_d_done) =
            make_start_turn(&turn, &runtime, &pending, &worktree_cwd, "Turn D future");
        resp_d_tx
            .send(Ok(json!({ "turn": { "id": "turn-r36-m1-d" } })))
            .expect("send D reply");
        recv_within_guard(&waiter_d_done, "R36 M1 D reply").expect("D waiter");
        let c_cards_after_d: Vec<CommandStatus> = turn.record(|record| {
            record
                .session
                .messages
                .iter()
                .filter_map(|m| match m {
                    Message::Command {
                        command, status, ..
                    } if command == DETACHED_C_CMD => Some(*status),
                    _ => None,
                })
                .collect()
        });
        if c_cards_after_d != expected_c_cards {
            red_failures.push(format!(
                "M1/{order}/after_d: c_cards={c_cards_after_d:?} (expected {expected_c_cards:?})"
            ));
        }
        if order != "b_refused" {
            send_codex_msg(
                &turn,
                &runtime,
                &pending,
                &json!({
                    "method": "item/completed",
                    "params": {
                        "threadId": THREAD,
                        "turnId": "turn-r36-m1-b",
                        "item": {
                            "type": "commandExecution",
                            "id": ITEM,
                            "cwd": worktree_cwd,
                            "command": SIZE_TEST,
                            "status": "completed",
                            "exitCode": 0,
                            "aggregatedOutput": PASSING,
                        },
                    }
                }),
            );
            wait_for_carried_snapshots(&turn);
            let b_final = turn.state.inner.lock().unwrap().test_run_observations[&exec_b]
                .summary
                .state;
            if b_final != TestRunState::Passed {
                red_failures.push(format!("M1/{order}/b_own_end: b_final={b_final:?}"));
            }
        }
    }

    // 2. Low: `handoff_provisional_receipt_frame` must preserve source generation
    //    in `handoff_source_generation`. When a foreign-tagged frame (`turn-r36-x`)
    //    carries a RUN pre-bound to B, B's mismatching reply (even after B's
    //    turn-ID entry ages out of the bounded cache) or B's refusal hands it
    //    off to C; C's mismatching reply must NOT settle excluded B.
    for low_mode in ["b_mismatch_cache_evicted", "b_refused"] {
        const FOCUSED_CMD: &str = "node scripts/test-launcher.mjs focused -- cargo test --lib";
        let (turn, worktree) = two_turns(&format!("ordinary-reuse-r36-low-{low_mode}"));
        let worktree_cwd = cwd(&worktree);
        let runtime = shared_runtime(&turn);
        let pending: CodexPendingRequestMap = Arc::new(Mutex::new(HashMap::new()));

        let gen_a = activate_codex_turn(&turn, &runtime, "turn-r36-low-a");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-r36-low-a",
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": SIZE_TEST },
                }
            }),
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-r36-low-a",
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": SIZE_TEST,
                        "status": "completed",
                        "exitCode": 0,
                        "aggregatedOutput": PASSING,
                    },
                }
            }),
        );
        turn.wait_for_snapshots();
        let _ = find_obs_id_for_gen(&turn, ITEM, gen_a);
        turn.finish();
        mark_codex_turn_idle(&turn, &runtime, "turn-r36-low-a");

        let run_id_b = "test-36bb1111-2222-4333-8444-bbbbbbbbbbbb";

        // Turn 2 (B): FOCUSED_CMD pre-binds RUN `dir_b` before ID-less close.
        let (gen_b, _req_b, resp_b_tx, waiter_b_done) =
            make_start_turn(&turn, &runtime, &pending, &worktree_cwd, "Turn B (Low)");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({ "method": "turn/started", "params": { "threadId": THREAD, "turn": {} } }),
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": FOCUSED_CMD },
                }
            }),
        );
        turn.wait_for_snapshots();
        let exec_b = find_obs_id_for_gen(&turn, ITEM, gen_b);
        let obs_b_started_at = obs_started_at(&turn, &exec_b);
        let dir_b =
            write_ordinary_focused_run_at(&worktree, &turn.session_id, run_id_b, &obs_b_started_at);
        let token = RuntimeToken::Codex(runtime.runtime_id.clone());
        turn.state.observe_test_command_artifact(
            &turn.session_id,
            &EngramObservationProvenance::Runtime {
                token: token.clone(),
                turn_generation: gen_b,
            },
            ITEM,
            FOCUSED_CMD,
            &format!("RUN {}\n", dir_b.display()),
            false,
        );
        assert_obs_bound_run(&turn, &exec_b, run_id_b);
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({ "method": "turn/completed", "params": { "threadId": THREAD, "turn": { "status": "completed" } } }),
        );

        // Turn 3 (C): provisional, no open ITEM on C; foreign tag X carries B's pre-bound RUN.
        let (_gen_c, _req_c, resp_c_tx, waiter_c_done) =
            make_start_turn(&turn, &runtime, &pending, &worktree_cwd, "Turn C (Low)");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({ "method": "turn/started", "params": { "threadId": THREAD, "turn": {} } }),
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-r36-foreign-x",
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": FOCUSED_CMD,
                        "status": "completed",
                        "exitCode": 0,
                        "aggregatedOutput": format!("RUN {}\nPASS {run_id_b} exit=0\n{PASSING}", dir_b.display()),
                    },
                }
            }),
        );

        if low_mode == "b_mismatch_cache_evicted" {
            // B confirms a different ID -> hands off to C; then B's turn-ID
            // entry ages out of the bounded 256-entry cache before C mismatches.
            resp_b_tx
                .send(Ok(json!({ "turn": { "id": "turn-r36-low-b" } })))
                .expect("send B reply");
            recv_within_guard(&waiter_b_done, "R36 Low B reply").expect("B waiter");
            for i in 0..300u64 {
                turn.state.note_codex_turn_and_command_cwd(
                    &turn.session_id,
                    &token,
                    2000 + i,
                    Some(&format!("turn-evict-low-{i}")),
                    None,
                    None,
                );
            }
        } else {
            // B's turn/start fails -> hands off to C with no recorded turn ID for B.
            resp_b_tx
                .send(Err(CodexResponseError::JsonRpc("refused B".to_owned())))
                .expect("send B refusal");
            recv_within_guard(&waiter_b_done, "R36 Low B refusal").expect("B waiter");
        }
        resp_c_tx
            .send(Ok(json!({ "turn": { "id": "turn-r36-low-c" } })))
            .expect("send C reply");
        recv_within_guard(&waiter_c_done, "R36 Low C reply").expect("C waiter");
        wait_for_carried_snapshots(&turn);
        turn.wait_for_snapshots();

        let b_state = turn.state.inner.lock().unwrap().test_run_observations[&exec_b]
            .summary
            .state;
        if b_state != TestRunState::Running {
            red_failures.push(format!(
                "Low/{low_mode}: b_state={b_state:?} (expected Running; foreign tag X must not settle excluded B via pre-bound RUN)"
            ));
        }
    }

    // 3. M2: Launch-only detached-focused replay vs live parity for compacted
    //    `> 64 KiB` encoded (`< 256 KiB` raw) output with two distinct valid
    //    `results:` directories and no `RUN`, plus positive unambiguous control.
    const DETACHED_PARITY_CMD: &str = "node scripts/test-launcher.mjs focused --detach --input commit -- cargo test --lib launch_only_parity";
    for (variant, contradictory) in [
        ("contradictory_two_results", true),
        ("positive_single_result", false),
    ] {
        let mut verdicts: Vec<Option<String>> = Vec::new();
        for reply_before_events in [false, true] {
            let mode = if reply_before_events {
                "live"
            } else {
                "replay"
            };
            let (turn, worktree) = two_turns(&format!("ordinary-reuse-r36-m2-{variant}-{mode}"));
            let worktree_cwd = cwd(&worktree);
            let runtime = shared_runtime(&turn);
            let pending: CodexPendingRequestMap = Arc::new(Mutex::new(HashMap::new()));

            // Seed Turn 1 (A) settled on ITEM so ITEM is reused.
            let gen_a = activate_codex_turn(&turn, &runtime, "turn-r36-m2-a");
            send_codex_msg(
                &turn,
                &runtime,
                &pending,
                &json!({
                    "method": "item/started",
                    "params": {
                        "threadId": THREAD,
                        "turnId": "turn-r36-m2-a",
                        "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": SIZE_TEST },
                    }
                }),
            );
            send_codex_msg(
                &turn,
                &runtime,
                &pending,
                &json!({
                    "method": "item/completed",
                    "params": {
                        "threadId": THREAD,
                        "turnId": "turn-r36-m2-a",
                        "item": {
                            "type": "commandExecution",
                            "id": ITEM,
                            "cwd": worktree_cwd,
                            "command": SIZE_TEST,
                            "status": "completed",
                            "exitCode": 0,
                            "aggregatedOutput": PASSING,
                        },
                    }
                }),
            );
            turn.wait_for_snapshots();
            let _ = find_obs_id_for_gen(&turn, ITEM, gen_a);
            turn.finish();
            mark_codex_turn_idle(&turn, &runtime, "turn-r36-m2-a");

            let run_id_1 = "test-36cc1111-2222-4333-8444-111111111111";
            let run_id_2 = "test-36cc2222-2222-4333-8444-222222222222";
            let dir_1 = prepare_ordinary_focused_run_dir(&worktree, run_id_1);
            let dir_2 = prepare_ordinary_focused_run_dir(&worktree, run_id_2);

            let body = if contradictory {
                format!(
                    "{}\nPASS {run_id_1} exit=0\nresults: {}\nresults: {}\n",
                    "q".repeat(CODEX_DEFERRED_TERMINAL_BYTES + 2048),
                    dir_1.join("results.json").display(),
                    dir_2.join("results.json").display(),
                )
            } else {
                format!(
                    "{}\nPASS {run_id_1} exit=0\nresults: {}\n",
                    "q".repeat(CODEX_DEFERRED_TERMINAL_BYTES + 2048),
                    dir_1.join("results.json").display(),
                )
            };
            assert!(body.len() > CODEX_DEFERRED_TERMINAL_BYTES);
            assert!(body.len() < 256 * 1024);

            let start_frame = json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-r36-m2-b",
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": DETACHED_PARITY_CMD },
                }
            });
            let end_frame = json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-r36-m2-b",
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": DETACHED_PARITY_CMD,
                        "status": "completed",
                        "exitCode": 0,
                        "aggregatedOutput": body,
                    },
                }
            });
            assert!(
                serde_json::to_string(&end_frame).unwrap().len() > CODEX_DEFERRED_TERMINAL_BYTES
            );

            let (gen_b, _req_b, resp_b_tx, waiter_b_done) =
                make_start_turn(&turn, &runtime, &pending, &worktree_cwd, "Turn B (M2)");
            send_codex_msg(
                &turn,
                &runtime,
                &pending,
                &json!({ "method": "turn/started", "params": { "threadId": THREAD, "turn": {} } }),
            );
            if reply_before_events {
                resp_b_tx
                    .send(Ok(json!({ "turn": { "id": "turn-r36-m2-b" } })))
                    .expect("send B live reply");
                recv_within_guard(&waiter_b_done, "R36 M2 B live reply").expect("B waiter");
                send_codex_msg(&turn, &runtime, &pending, &start_frame);
                turn.wait_for_snapshots();
                let obs_b_started_at = {
                    let inner = turn.state.inner.lock().unwrap();
                    inner
                        .test_run_observations
                        .values()
                        .find(|row| {
                            row.tool_identity == sha256_hex(ITEM.as_bytes())
                                && row.turn_generation == gen_b
                        })
                        .and_then(|row| row.summary.started_at.clone())
                        .expect("live B observation started_at")
                };
                write_passed_detached_focused_run_at(
                    &worktree,
                    &turn.session_id,
                    run_id_1,
                    &["test", "--lib", "launch_only_parity"],
                    &obs_b_started_at,
                );
                write_passed_detached_focused_run_at(
                    &worktree,
                    &turn.session_id,
                    run_id_2,
                    &["test", "--lib", "launch_only_parity"],
                    &obs_b_started_at,
                );
                send_codex_msg(&turn, &runtime, &pending, &end_frame);
            } else {
                send_codex_msg(&turn, &runtime, &pending, &start_frame);
                let after_start_ts = test_run_timestamp();
                write_passed_detached_focused_run_at(
                    &worktree,
                    &turn.session_id,
                    run_id_1,
                    &["test", "--lib", "launch_only_parity"],
                    &after_start_ts,
                );
                write_passed_detached_focused_run_at(
                    &worktree,
                    &turn.session_id,
                    run_id_2,
                    &["test", "--lib", "launch_only_parity"],
                    &after_start_ts,
                );
                send_codex_msg(&turn, &runtime, &pending, &end_frame);
                resp_b_tx
                    .send(Ok(json!({ "turn": { "id": "turn-r36-m2-b" } })))
                    .expect("send B replay reply");
                recv_within_guard(&waiter_b_done, "R36 M2 B replay reply").expect("B waiter");
            }
            turn.wait_for_snapshots();

            let artifact_run_id = {
                let inner = turn.state.inner.lock().unwrap();
                inner
                    .test_run_observations
                    .values()
                    .find(|row| {
                        row.tool_identity == sha256_hex(ITEM.as_bytes())
                            && row.turn_generation == gen_b
                    })
                    .and_then(|row| row.artifact.as_ref().map(|a| a.run_id.clone()))
            };
            let expected = if contradictory {
                None
            } else {
                Some(run_id_1.to_owned())
            };
            if artifact_run_id != expected {
                red_failures.push(format!(
                    "M2/{variant}/{mode}: artifact_run_id={artifact_run_id:?} (expected {expected:?})"
                ));
            }
            verdicts.push(artifact_run_id);
        }
        if verdicts[0] != verdicts[1] {
            red_failures.push(format!(
                "M2/{variant}: replay={:?} != live={:?}",
                verdicts[0], verdicts[1]
            ));
        }
    }

    assert!(
        red_failures.is_empty(),
        "R36 assertions failed:\n{}",
        red_failures.join("\n")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ordinary_reused_item_r37_cross_queue_receive_order_and_delta_coalescing() {
    let make_start_turn = |turn: &EOCheckedTurn,
                           runtime: &SharedCodexRuntime,
                           pending: &CodexPendingRequestMap,
                           worktree_cwd: &str,
                           prompt: &str| {
        dispatch_next_turn(turn);
        let turn_gen = turn.record(|record| record.active_turn_generation);
        let mut writer = Vec::new();
        handle_shared_codex_start_turn(
            &mut writer,
            pending,
            &turn.state,
            &runtime.runtime_id,
            &runtime.sessions,
            &runtime.thread_sessions,
            None,
            &turn.session_id,
            THREAD,
            None,
            CodexPromptCommand {
                active_turn_generation: turn_gen,
                approval_policy: CodexApprovalPolicy::Never,
                attachments: Vec::new(),
                cwd: worktree_cwd.to_owned(),
                model: "gpt-5.4".to_owned(),
                prompt: prompt.to_owned(),
                reasoning_effort: CodexReasoningEffort::Medium,
                service_tier: None,
                resume_thread_id: None,
                sandbox_mode: CodexSandboxMode::WorkspaceWrite,
                delivery_receipt: None,
            },
        )
        .expect("start_turn should arm pending request");
        let (req, tx) = take_pending_codex_request(pending);
        let done = register_codex_reply_waiter_done(&req);
        (turn_gen, req, tx, done)
    };

    let write_passed_detached_focused_run_at =
        |worktree: &FsPath, session_id: &str, run_id: &str, args: &[&str], ts: &str| -> PathBuf {
            let worktree_cwd = cwd(worktree);
            let dir = prepare_ordinary_focused_run_dir(worktree, run_id);
            let source_id = json!({
                "commit": "1111111111111111111111111111111111111111",
                "tree": "2222222222222222222222222222222222222222",
                "git_delta": {
                    "sha256": "3333333333333333333333333333333333333333333333333333333333333333",
                    "dirty": false,
                    "gitlinks": []
                }
            });
            let mut stage_command = vec![
                worktree
                    .join("bin")
                    .join("cargo")
                    .to_string_lossy()
                    .into_owned(),
            ];
            stage_command.extend(args.iter().map(|arg| (*arg).to_owned()));
            fs::write(
                dir.join("request.json"),
                serde_json::to_vec(&json!({
                    "runId": run_id,
                    "root": worktree_cwd,
                    "owner": session_id,
                    "full": false,
                    "detached": true,
                    "input": "commit",
                    "started": ts,
                    "creatorPid": std::process::id(),
                    "sourceId": source_id,
                    "stages": [{"name": "focused", "command": "cargo", "args": args}],
                }))
                .unwrap(),
            )
            .unwrap();
            fs::write(
                dir.join("results.json"),
                serde_json::to_vec(&json!({
                    "runId": run_id,
                    "owner": session_id,
                    "started": ts,
                    "ended": ts,
                    "state": "passed",
                    "exitCode": 0,
                    "sourceIdBefore": source_id,
                    "sourceIdAfter": source_id,
                    "stages": [{
                        "name": "focused",
                        "state": "passed",
                        "code": 0,
                        "command": stage_command,
                        "cwd": worktree_cwd,
                        "started": ts,
                        "ended": ts,
                        "tests": {
                            "runner": "cargo-libtest",
                            "passed": 2,
                            "failed": 0,
                            "ignored": 0
                        }
                    }],
                }))
                .unwrap(),
            )
            .unwrap();
            dir
        };

    const DETACHED_ORDER_CMD: &str = "node scripts/test-launcher.mjs focused --detach --input commit -- cargo test --lib receive_order_parity";

    let mut failures: Vec<String> = Vec::new();

    // Cover all three cross-queue receive-order scenarios against live baseline:
    // - `post_completion_delta`: C started -> parked completed (results A) -> later delta (RUN B)
    // - `split_deltas_around_completion`: C started -> delta1 (benign) -> parked completed (results A) -> delta2 (RUN B)
    // - `pre_completion_contradictory_delta`: C started -> delta (RUN B) -> parked completed (results A) -> MUST refuse
    for scenario in [
        "post_completion_delta",
        "split_deltas_around_completion",
        "pre_completion_contradictory_delta",
    ] {
        let mut live_artifact: Option<Option<String>> = None;
        for mode in ["live", "c_replies_first", "b_replies_first", "b_refused"] {
            let (turn, worktree) = two_turns(&format!("ordinary-reuse-r37-{scenario}-{mode}"));
            let worktree_cwd = cwd(&worktree);
            let runtime = shared_runtime(&turn);
            let pending: CodexPendingRequestMap = Arc::new(Mutex::new(HashMap::new()));

            // Seed Turn 1 (A) settled on ITEM so ITEM is reused.
            let gen_a = activate_codex_turn(&turn, &runtime, "turn-r37-a");
            send_codex_msg(
                &turn,
                &runtime,
                &pending,
                &json!({
                    "method": "item/started",
                    "params": {
                        "threadId": THREAD,
                        "turnId": "turn-r37-a",
                        "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": SIZE_TEST },
                    }
                }),
            );
            send_codex_msg(
                &turn,
                &runtime,
                &pending,
                &json!({
                    "method": "item/completed",
                    "params": {
                        "threadId": THREAD,
                        "turnId": "turn-r37-a",
                        "item": {
                            "type": "commandExecution",
                            "id": ITEM,
                            "cwd": worktree_cwd,
                            "command": SIZE_TEST,
                            "status": "completed",
                            "exitCode": 0,
                            "aggregatedOutput": PASSING,
                        },
                    }
                }),
            );
            turn.wait_for_snapshots();
            let _ = find_obs_id_for_gen(&turn, ITEM, gen_a);
            turn.finish();
            mark_codex_turn_idle(&turn, &runtime, "turn-r37-a");

            // Turn 2 (B): SIZE_TEST open across ID-less close (retained in closed_queues).
            let (gen_b, _req_b, resp_b_tx, waiter_b_done) =
                make_start_turn(&turn, &runtime, &pending, &worktree_cwd, "Turn B (R37)");
            send_codex_msg(
                &turn,
                &runtime,
                &pending,
                &json!({ "method": "turn/started", "params": { "threadId": THREAD, "turn": {} } }),
            );
            send_codex_msg(
                &turn,
                &runtime,
                &pending,
                &json!({
                    "method": "item/started",
                    "params": {
                        "threadId": THREAD,
                        "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": SIZE_TEST },
                    }
                }),
            );
            turn.wait_for_snapshots();
            let exec_b = find_obs_id_for_gen(&turn, ITEM, gen_b);
            send_codex_msg(
                &turn,
                &runtime,
                &pending,
                &json!({ "method": "turn/completed", "params": { "threadId": THREAD, "turn": { "status": "completed" } } }),
            );

            let run_id_a = "test-37aa1111-2222-4333-8444-111111111111";
            let run_id_b = "test-37bb2222-2222-4333-8444-222222222222";
            let dir_a = prepare_ordinary_focused_run_dir(&worktree, run_id_a);
            let dir_b = prepare_ordinary_focused_run_dir(&worktree, run_id_b);

            let (gen_c, req_c, resp_c_tx, waiter_c_done) =
                make_start_turn(&turn, &runtime, &pending, &worktree_cwd, "Turn C (R37)");
            send_codex_msg(
                &turn,
                &runtime,
                &pending,
                &json!({ "method": "turn/started", "params": { "threadId": THREAD, "turn": {} } }),
            );
            if mode == "live" {
                resp_c_tx
                    .send(Ok(json!({ "turn": { "id": "turn-r37-c" } })))
                    .expect("send live C reply");
                recv_within_guard(&waiter_c_done, "R37 live C reply").expect("live C waiter");
            }

            let start_frame = json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-r37-c",
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": DETACHED_ORDER_CMD },
                }
            });
            let benign_delta = json!({
                "method": "item/commandExecution/outputDelta",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-r37-c",
                    "itemId": ITEM,
                    "delta": "preparing...\n",
                }
            });
            let conflicting_delta = json!({
                "method": "item/commandExecution/outputDelta",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-r37-c",
                    "itemId": ITEM,
                    "delta": format!("RUN {}\n", dir_b.display()),
                }
            });
            let end_frame = json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-r37-c",
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": DETACHED_ORDER_CMD,
                        "status": "completed",
                        "exitCode": 0,
                        "aggregatedOutput": format!(
                            "PASS {run_id_a} exit=0\nresults: {}\n",
                            dir_a.join("results.json").display()
                        ),
                    },
                }
            });

            send_codex_msg(&turn, &runtime, &pending, &start_frame);
            let started_c_ts = if mode == "live" {
                turn.wait_for_snapshots();
                let inner = turn.state.inner.lock().unwrap();
                inner
                    .test_run_observations
                    .values()
                    .find(|row| {
                        row.tool_identity == sha256_hex(ITEM.as_bytes())
                            && row.turn_generation == gen_c
                    })
                    .and_then(|row| row.summary.started_at.clone())
                    .expect("live C observation started_at")
            } else {
                test_run_timestamp()
            };
            write_passed_detached_focused_run_at(
                &worktree,
                &turn.session_id,
                run_id_a,
                &["test", "--lib", "receive_order_parity"],
                &started_c_ts,
            );
            write_passed_detached_focused_run_at(
                &worktree,
                &turn.session_id,
                run_id_b,
                &["test", "--lib", "receive_order_parity"],
                &started_c_ts,
            );
            match scenario {
                "post_completion_delta" => {
                    send_codex_msg(&turn, &runtime, &pending, &end_frame);
                    send_codex_msg(&turn, &runtime, &pending, &conflicting_delta);
                }
                "split_deltas_around_completion" => {
                    send_codex_msg(&turn, &runtime, &pending, &benign_delta);
                    send_codex_msg(&turn, &runtime, &pending, &end_frame);
                    send_codex_msg(&turn, &runtime, &pending, &conflicting_delta);
                }
                "pre_completion_contradictory_delta" => {
                    send_codex_msg(&turn, &runtime, &pending, &conflicting_delta);
                    send_codex_msg(&turn, &runtime, &pending, &end_frame);
                }
                _ => unreachable!(),
            }
            send_codex_msg(
                &turn,
                &runtime,
                &pending,
                &json!({ "method": "turn/completed", "params": { "threadId": THREAD, "turn": { "status": "completed" } } }),
            );
            if mode != "live" {
                set_closed_replay_elapsed(
                    &runtime,
                    &turn.session_id,
                    &req_c,
                    std::time::Duration::ZERO,
                );
            }

            match mode {
                "live" => {
                    resp_b_tx
                        .send(Ok(json!({ "turn": { "id": "turn-r37-b" } })))
                        .expect("send live B reply");
                    recv_within_guard(&waiter_b_done, "R37 live B reply").expect("live B waiter");
                }
                "c_replies_first" => {
                    resp_c_tx
                        .send(Ok(json!({ "turn": { "id": "turn-r37-c" } })))
                        .expect("send C reply");
                    recv_within_guard(&waiter_c_done, "R37 C reply").expect("C waiter");
                    resp_b_tx
                        .send(Ok(json!({ "turn": { "id": "turn-r37-b" } })))
                        .expect("send B reply");
                    recv_within_guard(&waiter_b_done, "R37 B reply").expect("B waiter");
                }
                "b_replies_first" => {
                    resp_b_tx
                        .send(Ok(json!({ "turn": { "id": "turn-r37-b" } })))
                        .expect("send B reply");
                    recv_within_guard(&waiter_b_done, "R37 B reply").expect("B waiter");
                    resp_c_tx
                        .send(Ok(json!({ "turn": { "id": "turn-r37-c" } })))
                        .expect("send C reply");
                    recv_within_guard(&waiter_c_done, "R37 C reply").expect("C waiter");
                }
                "b_refused" => {
                    resp_b_tx
                        .send(Err(CodexResponseError::JsonRpc("refused B".to_owned())))
                        .expect("send B refusal");
                    recv_within_guard(&waiter_b_done, "R37 B refusal").expect("B waiter");
                    resp_c_tx
                        .send(Ok(json!({ "turn": { "id": "turn-r37-c" } })))
                        .expect("send C reply");
                    recv_within_guard(&waiter_c_done, "R37 C reply").expect("C waiter");
                }
                _ => unreachable!(),
            }
            wait_for_carried_snapshots(&turn);
            turn.wait_for_snapshots();

            let (c_artifacts, b_state) = {
                let inner = turn.state.inner.lock().unwrap();
                let c_arts: Vec<Option<String>> = inner
                    .test_run_observations
                    .values()
                    .filter(|row| {
                        row.tool_identity == sha256_hex(ITEM.as_bytes())
                            && row.turn_generation == gen_c
                    })
                    .map(|row| row.artifact.as_ref().map(|a| a.run_id.clone()))
                    .collect();
                let b_st = inner.test_run_observations[&exec_b].summary.state;
                (c_arts, b_st)
            };
            let c_cards: Vec<CommandStatus> = turn.record(|record| {
                record
                    .session
                    .messages
                    .iter()
                    .filter_map(|m| match m {
                        Message::Command {
                            command, status, ..
                        } if command == DETACHED_ORDER_CMD => Some(*status),
                        _ => None,
                    })
                    .collect()
            });
            let expected_artifact = if scenario == "pre_completion_contradictory_delta" {
                None
            } else {
                Some(run_id_a.to_owned())
            };
            let actual_artifact = c_artifacts.first().cloned().flatten();
            if mode == "live" {
                live_artifact = Some(actual_artifact.clone());
            }
            if c_artifacts.len() != 1
                || actual_artifact != expected_artifact
                || live_artifact.as_ref() != Some(&actual_artifact)
                || c_cards != vec![CommandStatus::Success]
                || b_state != TestRunState::Running
            {
                failures.push(format!(
                    "{scenario}/{mode}: c_artifacts={c_artifacts:?} (expected [{expected_artifact:?}], live={live_artifact:?}), c_cards={c_cards:?}, b_state={b_state:?}"
                ));
            }
        }
    }

    assert!(
        failures.is_empty(),
        "R37 receive-order assertions failed:\n{}",
        failures.join("\n")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ordinary_reused_item_r38_receive_seq_preserved_across_turn_rollover() {
    let make_start_turn = |turn: &EOCheckedTurn,
                           runtime: &SharedCodexRuntime,
                           pending: &CodexPendingRequestMap,
                           worktree_cwd: &str,
                           prompt: &str| {
        dispatch_next_turn(turn);
        let turn_gen = turn.record(|record| record.active_turn_generation);
        let mut writer = Vec::new();
        handle_shared_codex_start_turn(
            &mut writer,
            pending,
            &turn.state,
            &runtime.runtime_id,
            &runtime.sessions,
            &runtime.thread_sessions,
            None,
            &turn.session_id,
            THREAD,
            None,
            CodexPromptCommand {
                active_turn_generation: turn_gen,
                approval_policy: CodexApprovalPolicy::Never,
                attachments: Vec::new(),
                cwd: worktree_cwd.to_owned(),
                model: "gpt-5.4".to_owned(),
                prompt: prompt.to_owned(),
                reasoning_effort: CodexReasoningEffort::Medium,
                service_tier: None,
                resume_thread_id: None,
                sandbox_mode: CodexSandboxMode::WorkspaceWrite,
                delivery_receipt: None,
            },
        )
        .expect("start_turn should arm pending request");
        let (req, tx) = take_pending_codex_request(pending);
        let done = register_codex_reply_waiter_done(&req);
        (turn_gen, req, tx, done)
    };

    let write_passed_detached_focused_run_at =
        |worktree: &FsPath, session_id: &str, run_id: &str, args: &[&str], ts: &str| -> PathBuf {
            let worktree_cwd = cwd(worktree);
            let dir = prepare_ordinary_focused_run_dir(worktree, run_id);
            let source_id = json!({
                "commit": "1111111111111111111111111111111111111111",
                "tree": "2222222222222222222222222222222222222222",
                "git_delta": {
                    "sha256": "3333333333333333333333333333333333333333333333333333333333333333",
                    "dirty": false,
                    "gitlinks": []
                }
            });
            let mut stage_command = vec![
                worktree
                    .join("bin")
                    .join("cargo")
                    .to_string_lossy()
                    .into_owned(),
            ];
            stage_command.extend(args.iter().map(|arg| (*arg).to_owned()));
            fs::write(
                dir.join("request.json"),
                serde_json::to_vec(&json!({
                    "runId": run_id,
                    "root": worktree_cwd,
                    "owner": session_id,
                    "full": false,
                    "detached": true,
                    "input": "commit",
                    "started": ts,
                    "creatorPid": std::process::id(),
                    "sourceId": source_id,
                    "stages": [{"name": "focused", "command": "cargo", "args": args}],
                }))
                .unwrap(),
            )
            .unwrap();
            fs::write(
                dir.join("results.json"),
                serde_json::to_vec(&json!({
                    "runId": run_id,
                    "owner": session_id,
                    "started": ts,
                    "ended": ts,
                    "state": "passed",
                    "exitCode": 0,
                    "sourceIdBefore": source_id,
                    "sourceIdAfter": source_id,
                    "stages": [{
                        "name": "focused",
                        "state": "passed",
                        "code": 0,
                        "command": stage_command,
                        "cwd": worktree_cwd,
                        "started": ts,
                        "ended": ts,
                        "tests": {
                            "runner": "cargo-libtest",
                            "passed": 2,
                            "failed": 0,
                            "ignored": 0
                        }
                    }],
                }))
                .unwrap(),
            )
            .unwrap();
            dir
        };

    const DETACHED_ROLLOVER_CMD: &str = "node scripts/test-launcher.mjs focused --detach --input commit -- cargo test --lib rollover_seq_parity";

    let mut failures: Vec<String> = Vec::new();

    // 1. Codex R37 scenario (both contradictory pre-completion delta AND
    //    clean non-contradictory positive control): C queues tagged start +
    //    delta, closes without a reply, D starts (same thread/runtime rollover
    //    via real `handle_shared_codex_start_turn`), late C completion parks in
    //    B, and C's reply extracts it from B. Verifies D still owns `(req_d,
    //    gen_d)`, C's command card finishes `[Success]` once, B stays Running,
    //    and artifact is `[None]` on contradictory delta vs `[Some(run_id_a)]`
    //    on the clean control.
    for (label, contradictory_delta) in [
        ("contradictory_delta", true),
        ("clean_positive_control", false),
    ] {
        let (turn, worktree) = two_turns(&format!("ordinary-reuse-r38-c-to-d-rollover-{label}"));
        let worktree_cwd = cwd(&worktree);
        let runtime = shared_runtime(&turn);
        let pending: CodexPendingRequestMap = Arc::new(Mutex::new(HashMap::new()));

        let gen_a = activate_codex_turn(&turn, &runtime, "turn-r38-1a");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-r38-1a",
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": SIZE_TEST },
                }
            }),
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-r38-1a",
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": SIZE_TEST,
                        "status": "completed",
                        "exitCode": 0,
                        "aggregatedOutput": PASSING,
                    },
                }
            }),
        );
        turn.wait_for_snapshots();
        let _ = find_obs_id_for_gen(&turn, ITEM, gen_a);
        turn.finish();
        mark_codex_turn_idle(&turn, &runtime, "turn-r38-1a");

        // Turn 2 (B): SIZE_TEST open across ID-less close (retained in closed_queues).
        let (gen_b, _req_b, resp_b_tx, waiter_b_done) =
            make_start_turn(&turn, &runtime, &pending, &worktree_cwd, "Turn B (R38-1)");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({ "method": "turn/started", "params": { "threadId": THREAD, "turn": {} } }),
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": SIZE_TEST },
                }
            }),
        );
        turn.wait_for_snapshots();
        let exec_b = find_obs_id_for_gen(&turn, ITEM, gen_b);
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({ "method": "turn/completed", "params": { "threadId": THREAD, "turn": { "status": "completed" } } }),
        );

        let run_id_a = "test-38aa1111-2222-4333-8444-111111111111";
        let run_id_b = "test-38bb2222-2222-4333-8444-222222222222";
        let dir_a = prepare_ordinary_focused_run_dir(&worktree, run_id_a);
        let dir_b = prepare_ordinary_focused_run_dir(&worktree, run_id_b);

        // Turn 3 (C): queues tagged start + delta (contradictory or benign), then closes ID-less.
        let (gen_c, req_c, resp_c_tx, waiter_c_done) =
            make_start_turn(&turn, &runtime, &pending, &worktree_cwd, "Turn C (R38-1)");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({ "method": "turn/started", "params": { "threadId": THREAD, "turn": {} } }),
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-r38-1c",
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": DETACHED_ROLLOVER_CMD },
                }
            }),
        );
        let after_start_ts = test_run_timestamp();
        write_passed_detached_focused_run_at(
            &worktree,
            &turn.session_id,
            run_id_a,
            &["test", "--lib", "rollover_seq_parity"],
            &after_start_ts,
        );
        write_passed_detached_focused_run_at(
            &worktree,
            &turn.session_id,
            run_id_b,
            &["test", "--lib", "rollover_seq_parity"],
            &after_start_ts,
        );
        let pre_delta = if contradictory_delta {
            format!("RUN {}\n", dir_b.display())
        } else {
            "preparing...\n".to_owned()
        };
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/commandExecution/outputDelta",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-r38-1c",
                    "itemId": ITEM,
                    "delta": pre_delta,
                }
            }),
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({ "method": "turn/completed", "params": { "threadId": THREAD, "turn": { "status": "completed" } } }),
        );
        set_closed_replay_elapsed(
            &runtime,
            &turn.session_id,
            &req_c,
            std::time::Duration::ZERO,
        );

        // Turn 4 (D): starts via real handle_shared_codex_start_turn (same thread/runtime).
        let (gen_d, req_d, resp_d_tx, waiter_d_done) =
            make_start_turn(&turn, &runtime, &pending, &worktree_cwd, "Turn D (R38-1)");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({ "method": "turn/started", "params": { "threadId": THREAD, "turn": {} } }),
        );

        // Late C-tagged completion arrives during D -> parks in retained B.
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-r38-1c",
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": DETACHED_ROLLOVER_CMD,
                        "status": "completed",
                        "exitCode": 0,
                        "aggregatedOutput": format!(
                            "PASS {run_id_a} exit=0\nresults: {}\n",
                            dir_a.join("results.json").display()
                        ),
                    },
                }
            }),
        );

        // C replies and extracts its completion from retained B.
        resp_c_tx
            .send(Ok(json!({ "turn": { "id": "turn-r38-1c" } })))
            .expect("send C reply");
        recv_within_guard(&waiter_c_done, "R38-1 C reply").expect("C waiter");
        wait_for_carried_snapshots(&turn);
        turn.wait_for_snapshots();

        let (c_artifacts, b_state) = {
            let inner = turn.state.inner.lock().unwrap();
            let c_arts: Vec<Option<String>> = inner
                .test_run_observations
                .values()
                .filter(|row| {
                    row.tool_identity == sha256_hex(ITEM.as_bytes()) && row.turn_generation == gen_c
                })
                .map(|row| row.artifact.as_ref().map(|a| a.run_id.clone()))
                .collect();
            let b_st = inner.test_run_observations[&exec_b].summary.state;
            (c_arts, b_st)
        };
        let c_cards: Vec<CommandStatus> = turn.record(|record| {
            record
                .session
                .messages
                .iter()
                .filter_map(|m| match m {
                    Message::Command {
                        command, status, ..
                    } if command == DETACHED_ROLLOVER_CMD => Some(*status),
                    _ => None,
                })
                .collect()
        });
        let (d_pending_req, d_active_gen) = {
            let sessions = runtime.sessions.lock().unwrap();
            let shared = sessions.get(&turn.session_id).unwrap();
            (
                shared.pending_turn_start_request_id.clone(),
                shared.active_turn_generation,
            )
        };
        let expected_artifacts = if contradictory_delta {
            vec![None]
        } else {
            vec![Some(run_id_a.to_owned())]
        };
        if c_artifacts != expected_artifacts
            || c_cards != vec![CommandStatus::Success]
            || b_state != TestRunState::Running
            || d_pending_req.as_deref() != Some(req_d.as_str())
            || d_active_gen != Some(gen_d)
        {
            failures.push(format!(
                "R38-1/{label} (C->D rollover): c_artifacts={c_artifacts:?} (expected {expected_artifacts:?}), c_cards={c_cards:?}, b_state={b_state:?}, d_pending_req={d_pending_req:?} (expected Some({req_d})), d_active_gen={d_active_gen:?} (expected Some({gen_d}))"
            ));
        }
        let _ = resp_b_tx.send(Ok(json!({ "turn": { "id": "turn-r38-1b" } })));
        let _ = recv_within_guard(&waiter_b_done, "R38-1 B cleanup");
        let _ = resp_d_tx.send(Ok(json!({ "turn": { "id": "turn-r38-1d" } })));
        let _ = recv_within_guard(&waiter_d_done, "R38-1 D cleanup");
    }

    // 2. Claude R37 scenario: B queues >=2 B-era frames (tagged start +
    //    conflicting RUN delta) and closes ID-less before C starts; late
    //    B-tagged completion arrives during C (parks in C's pending queue) and
    //    returns from C to B on B's reply -> MUST refuse artifact (contradictory
    //    delta came before completion) without disturbing C.
    {
        let (turn, worktree) = two_turns("ordinary-reuse-r38-b-multi-frame-then-c-extract");
        let worktree_cwd = cwd(&worktree);
        let runtime = shared_runtime(&turn);
        let pending: CodexPendingRequestMap = Arc::new(Mutex::new(HashMap::new()));

        let gen_a = activate_codex_turn(&turn, &runtime, "turn-r38-2a");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-r38-2a",
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": SIZE_TEST },
                }
            }),
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-r38-2a",
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": SIZE_TEST,
                        "status": "completed",
                        "exitCode": 0,
                        "aggregatedOutput": PASSING,
                    },
                }
            }),
        );
        turn.wait_for_snapshots();
        let _ = find_obs_id_for_gen(&turn, ITEM, gen_a);
        turn.finish();
        mark_codex_turn_idle(&turn, &runtime, "turn-r38-2a");

        let run_id_a = "test-38cc1111-2222-4333-8444-111111111111";
        let run_id_b = "test-38dd2222-2222-4333-8444-222222222222";
        let dir_a = prepare_ordinary_focused_run_dir(&worktree, run_id_a);
        let dir_b = prepare_ordinary_focused_run_dir(&worktree, run_id_b);

        // Turn 2 (B): queues B-era start (seq 1) + conflicting RUN delta (seq 2),
        // then closes ID-less before reply.
        let (gen_b, req_b, resp_b_tx, waiter_b_done) =
            make_start_turn(&turn, &runtime, &pending, &worktree_cwd, "Turn B (R38-2)");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({ "method": "turn/started", "params": { "threadId": THREAD, "turn": {} } }),
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-r38-2b",
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": DETACHED_ROLLOVER_CMD },
                }
            }),
        );
        let after_start_ts = test_run_timestamp();
        write_passed_detached_focused_run_at(
            &worktree,
            &turn.session_id,
            run_id_a,
            &["test", "--lib", "rollover_seq_parity"],
            &after_start_ts,
        );
        write_passed_detached_focused_run_at(
            &worktree,
            &turn.session_id,
            run_id_b,
            &["test", "--lib", "rollover_seq_parity"],
            &after_start_ts,
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/commandExecution/outputDelta",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-r38-2b",
                    "itemId": ITEM,
                    "delta": format!("RUN {}\n", dir_b.display()),
                }
            }),
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({ "method": "turn/completed", "params": { "threadId": THREAD, "turn": { "status": "completed" } } }),
        );
        set_closed_replay_elapsed(
            &runtime,
            &turn.session_id,
            &req_b,
            std::time::Duration::ZERO,
        );

        // Turn 3 (C): starts via real handle_shared_codex_start_turn and opens ITEM.
        let (gen_c, _req_c, resp_c_tx, waiter_c_done) =
            make_start_turn(&turn, &runtime, &pending, &worktree_cwd, "Turn C (R38-2)");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({ "method": "turn/started", "params": { "threadId": THREAD, "turn": {} } }),
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": SIZE_TEST },
                }
            }),
        );
        turn.wait_for_snapshots();
        let exec_c = find_obs_id_for_gen(&turn, ITEM, gen_c);

        // Late B-tagged completion arrives during C -> parks in C's pending queue.
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-r38-2b",
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": DETACHED_ROLLOVER_CMD,
                        "status": "completed",
                        "exitCode": 0,
                        "aggregatedOutput": format!(
                            "PASS {run_id_a} exit=0\nresults: {}\n",
                            dir_a.join("results.json").display()
                        ),
                    },
                }
            }),
        );

        // B replies -> extracts its completion from C's pending queue into B.
        resp_b_tx
            .send(Ok(json!({ "turn": { "id": "turn-r38-2b" } })))
            .expect("send B reply");
        recv_within_guard(&waiter_b_done, "R38-2 B reply").expect("B waiter");
        wait_for_carried_snapshots(&turn);
        turn.wait_for_snapshots();

        let (b_artifacts, c_state) = {
            let inner = turn.state.inner.lock().unwrap();
            let b_arts: Vec<Option<String>> = inner
                .test_run_observations
                .values()
                .filter(|row| {
                    row.tool_identity == sha256_hex(ITEM.as_bytes()) && row.turn_generation == gen_b
                })
                .map(|row| row.artifact.as_ref().map(|a| a.run_id.clone()))
                .collect();
            let c_st = inner.test_run_observations[&exec_c].summary.state;
            (b_arts, c_st)
        };
        let b_cards: Vec<CommandStatus> = turn.record(|record| {
            record
                .session
                .messages
                .iter()
                .filter_map(|m| match m {
                    Message::Command {
                        command, status, ..
                    } if command == DETACHED_ROLLOVER_CMD => Some(*status),
                    _ => None,
                })
                .collect()
        });
        if b_artifacts != vec![None]
            || b_cards != vec![CommandStatus::Success]
            || c_state != TestRunState::Running
        {
            failures.push(format!(
                "R38-2 (B multi-frame + C extract): b_artifacts={b_artifacts:?} (expected [None]), b_cards={b_cards:?}, c_state={c_state:?} (expected Running)"
            ));
        }
        let _ = resp_c_tx.send(Ok(json!({ "turn": { "id": "turn-r38-2c" } })));
        let _ = recv_within_guard(&waiter_c_done, "R38-2 C cleanup");
    }

    assert!(
        failures.is_empty(),
        "R38 rollover receive_seq assertions failed:\n{}",
        failures.join("\n")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ordinary_reused_item_r39_foreground_contradictory_stream_refuses_artifact() {
    const FOCUSED_FG_CMD: &str = "node scripts/test-launcher.mjs focused -- cargo test --lib";

    let mut failures: Vec<String> = Vec::new();
    for (variant, contradictory_stream, confirmed_turnless_noise_delta) in [
        ("contradictory_stream_refuses_artifact", true, false),
        ("clean_stream_associates_once", false, false),
        (
            "clean_stream_with_confirmed_turnless_noise_delta",
            false,
            true,
        ),
    ] {
        let (turn, worktree) = two_turns(&format!("ordinary-reuse-r39-fg-{variant}"));
        let worktree_cwd = cwd(&worktree);
        let runtime = shared_runtime(&turn);
        let pending: CodexPendingRequestMap = Arc::new(Mutex::new(HashMap::new()));

        // Turn 1 (A): settled earlier execution on ITEM so ITEM is reused.
        let gen_a = activate_codex_turn(&turn, &runtime, "turn-r39-a");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-r39-a",
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": SIZE_TEST },
                }
            }),
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-r39-a",
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": SIZE_TEST,
                        "status": "completed",
                        "exitCode": 0,
                        "aggregatedOutput": PASSING,
                    },
                }
            }),
        );
        turn.wait_for_snapshots();
        let exec_a = find_obs_id_for_gen(&turn, ITEM, gen_a);
        let a_before = turn.state.inner.lock().unwrap().test_run_observations[&exec_a]
            .summary
            .state;
        assert_eq!(a_before, TestRunState::Passed);
        turn.finish();
        mark_codex_turn_idle(&turn, &runtime, "turn-r39-a");

        // Turn 2 (B): foreground focused launcher on reused ITEM.
        let run_id_1 = "test-39aa1111-2222-4333-8444-111111111111";
        let run_id_2 = "test-39bb2222-2222-4333-8444-222222222222";
        let run_id_3 = "test-39cc3333-2222-4333-8444-333333333333";
        let runs_root = EngramHost::run_artifact_directory(&worktree)
            .expect("worktree exposes launcher run artifact directory");
        let dir_1 = runs_root.join(run_id_1);
        let dir_2 = runs_root.join(run_id_2);
        let dir_3 = prepare_ordinary_focused_run_dir(&worktree, run_id_3);

        dispatch_next_turn(&turn);
        let gen_b = activate_codex_turn(&turn, &runtime, "turn-r39-b");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-r39-b",
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": FOCUSED_FG_CMD },
                }
            }),
        );
        turn.wait_for_snapshots();
        let exec_b = find_obs_id_for_gen(&turn, ITEM, gen_b);
        let obs_b_started_at = {
            let inner = turn.state.inner.lock().unwrap();
            inner.test_run_observations[&exec_b]
                .summary
                .started_at
                .clone()
                .expect("R39 B observation started_at")
        };
        write_passed_ordinary_focused_run_at(
            &worktree,
            &turn.session_id,
            run_id_3,
            "cargo",
            &["test", "--lib"],
            "cargo-libtest",
            &obs_b_started_at,
        );

        if contradictory_stream {
            // Stream two conflicting RUN directories before completion so the
            // capture's observed stream status becomes Contradictory while the
            // observation stays unbound on disk.
            send_codex_msg(
                &turn,
                &runtime,
                &pending,
                &json!({
                    "method": "item/commandExecution/outputDelta",
                    "params": {
                        "threadId": THREAD,
                        "turnId": "turn-r39-b",
                        "itemId": ITEM,
                        "delta": format!("RUN {}\nRUN {}\n", dir_1.display(), dir_2.display()),
                    }
                }),
            );
        } else if confirmed_turnless_noise_delta {
            // Turnless non-locator delta arriving AFTER Turn 2 is confirmed
            // must neither auto-attribute nor mark the clean foreground capture
            // Contradictory.
            send_codex_msg(
                &turn,
                &runtime,
                &pending,
                &json!({
                    "method": "item/commandExecution/outputDelta",
                    "params": {
                        "threadId": THREAD,
                        "itemId": ITEM,
                        "delta": "compiling unit tests...\n",
                    }
                }),
            );
        }

        // Terminal aggregate supplies a single valid, previously unbound RUN + results.
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-r39-b",
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": FOCUSED_FG_CMD,
                        "status": "completed",
                        "exitCode": 0,
                        "aggregatedOutput": format!(
                            "RUN {}\nPASS {run_id_3} exit=0\nresults: {}\nfocused: passed exit=0 log={}\n",
                            dir_3.display(),
                            dir_3.join("results.json").display(),
                            dir_3.join("focused.log").display(),
                        ),
                    },
                }
            }),
        );
        turn.wait_for_snapshots();

        let (a_state, b_state, b_artifact) = {
            let inner = turn.state.inner.lock().unwrap();
            let obs_a = &inner.test_run_observations[&exec_a];
            let obs_b = &inner.test_run_observations[&exec_b];
            (
                obs_a.summary.state,
                obs_b.summary.state,
                obs_b.artifact.as_ref().map(|a| a.run_id.clone()),
            )
        };
        let (b_cards, open_checks, running_markers, collision_markers) = turn.record(|record| {
            let cards: Vec<CommandStatus> = record
                .session
                .messages
                .iter()
                .filter_map(|m| match m {
                    Message::Command {
                        command, status, ..
                    } if command == FOCUSED_FG_CMD => Some(*status),
                    _ => None,
                })
                .collect();
            let open_ch = record
                .engram
                .active_turn_checks
                .iter()
                .filter(|c| c.key == ITEM && c.end.is_none())
                .count();
            let markers = record.engram.running_codex_tests.len();
            let coll = record.engram.collision_retained_codex_executions.len();
            (cards, open_ch, markers, coll)
        });
        if contradictory_stream {
            if a_state != TestRunState::Passed
                || b_state != TestRunState::Unknown
                || b_artifact.is_some()
                || b_cards != vec![CommandStatus::Error]
                || open_checks != 0
                || running_markers != 0
                || collision_markers != 0
            {
                failures.push(format!(
                    "{variant}: a_state={a_state:?}, b_state={b_state:?} (expected Unknown), b_artifact={b_artifact:?} (expected None), b_cards={b_cards:?} (expected [Error]), open_checks={open_checks}, running_markers={running_markers}, collision_markers={collision_markers}"
                ));
            }
            // Codex R39 M2: after B settled Unknown without a collision marker,
            // advance to Turn 3 with NO owner on `ITEM` and a peer holding an
            // open carried gate in `worktree`. A locatorless unconfirmed
            // completion on `ITEM` must take the side-effect-free Ambiguous
            // drop: zero peer fence, zero Turn-3 card, zero Turn-3 observation,
            // and zero credit.
            turn.finish();
            mark_codex_turn_idle(&turn, &runtime, "turn-r39-b");
            dispatch_next_turn(&turn);
            let gen_c = activate_codex_turn(&turn, &runtime, "turn-r39-c");
            send_codex_msg(
                &turn,
                &runtime,
                &pending,
                &json!({
                    "method": "item/started",
                    "params": {
                        "threadId": THREAD,
                        "turnId": "turn-r39-c",
                        "item": { "type": "commandExecution", "id": "other-turn-3-item", "cwd": worktree_cwd, "command": SIZE_TEST },
                    }
                }),
            );
            turn.wait_for_snapshots();
            let peer_id = {
                let project_id = turn.record(|record| record.session.project_id.clone().unwrap());
                let peer =
                    create_test_project_session(&turn.state, Agent::Codex, &project_id, &worktree);
                let mut inner = turn.state.inner.lock().unwrap();
                let owner_idx = inner.find_session_index(&turn.session_id).unwrap();
                let seed_check = inner.sessions[owner_idx]
                    .engram
                    .active_turn_checks
                    .iter()
                    .find(|c| c.key == "other-turn-3-item")
                    .expect("Turn 3 check present")
                    .clone();
                let mut peer_carried = engram_new_carried_check(
                    &EngramControlWorkBinding {
                        root_execution_id: "exec-peer-r40-m2".to_owned(),
                        work_id: "work-peer-r40-m2".to_owned(),
                        run_id: "run-peer-r40-m2".to_owned(),
                        work_revision: 1,
                        claim_id: "claim-peer-r40-m2".to_owned(),
                        claim_fence: 1,
                    },
                    1,
                    seed_check,
                    None,
                );
                peer_carried.check.key = "peer-gate-r40-m2".to_owned();
                peer_carried.check.end = None;
                peer_carried.check.ended_at = None;
                peer_carried.terminal_at = None;
                peer_carried.fence = None;
                let peer_idx = inner.find_session_index(&peer).unwrap();
                inner.sessions[peer_idx]
                    .engram
                    .carried_checks
                    .push(peer_carried);
                peer
            };
            let cards_before_c = turn.record(|record| {
                record
                    .session
                    .messages
                    .iter()
                    .filter(|m| matches!(m, Message::Command { .. }))
                    .count()
            });
            send_codex_msg(
                &turn,
                &runtime,
                &pending,
                &json!({
                    "method": "item/completed",
                    "params": {
                        "threadId": THREAD,
                        "item": {
                            "type": "commandExecution",
                            "id": ITEM,
                            "cwd": worktree_cwd,
                            "command": SIZE_TEST,
                            "status": "completed",
                            "exitCode": 0,
                            "aggregatedOutput": PASSING,
                        },
                    }
                }),
            );
            turn.wait_for_snapshots();
            let cards_after_c = turn.record(|record| {
                record
                    .session
                    .messages
                    .iter()
                    .filter(|m| matches!(m, Message::Command { .. }))
                    .count()
            });
            let (obs_gen_c_for_item, peer_fence) = {
                let inner = turn.state.inner.lock().unwrap();
                let gen_c_count = inner
                    .test_run_observations
                    .values()
                    .filter(|row| {
                        row.tool_identity == sha256_hex(ITEM.as_bytes())
                            && row.turn_generation == gen_c
                    })
                    .count();
                let peer_idx = inner.find_session_index(&peer_id).unwrap();
                (
                    gen_c_count,
                    inner.sessions[peer_idx].engram.carried_checks[0]
                        .fence
                        .clone(),
                )
            };
            let c_check_still_open = turn.record(|record| {
                let current_turn_ref = record.engram.observed_turn_ref().unwrap().to_owned();
                let current_checks: Vec<_> = record
                    .engram
                    .active_turn_checks
                    .iter()
                    .filter(|c| c.host_turn_ref == current_turn_ref)
                    .collect();
                current_checks.len() == 1
                    && current_checks[0].key == "other-turn-3-item"
                    && current_checks[0].end.is_none()
            });
            if peer_fence.is_some()
                || cards_after_c != cards_before_c
                || obs_gen_c_for_item != 0
                || !c_check_still_open
            {
                failures.push(format!(
                    "r40_m2_unknown_history_no_peer_fence: peer_fence={peer_fence:?} (expected None), cards={cards_before_c}->{cards_after_c}, obs_gen_c_for_item={obs_gen_c_for_item}, c_check_still_open={c_check_still_open}"
                ));
            }
        } else if a_state != TestRunState::Passed
            || b_state != TestRunState::Passed
            || b_artifact.as_deref() != Some(run_id_3)
            || b_cards != vec![CommandStatus::Success]
            || open_checks != 0
            || running_markers != 0
            || collision_markers != 0
        {
            failures.push(format!(
                "{variant}: a_state={a_state:?}, b_state={b_state:?} (expected Passed), b_artifact={b_artifact:?} (expected Some({run_id_3})), b_cards={b_cards:?} (expected [Success]), open_checks={open_checks}, running_markers={running_markers}, collision_markers={collision_markers}"
            ));
        }
    }

    // 3. Competing open earlier A + contradictory stream on B: B's unbound
    //    aggregate RUN must settle both via Collision with retained overlap
    //    markers rather than misrouting to EarlierUnboundLocator(A).
    {
        let (turn, worktree) = two_turns("ordinary-reuse-r39-fg-open-earlier-collision");
        let worktree_cwd = cwd(&worktree);
        let runtime = shared_runtime(&turn);
        let pending: CodexPendingRequestMap = Arc::new(Mutex::new(HashMap::new()));

        let gen_a = activate_codex_turn(&turn, &runtime, "turn-r39-open-a");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-r39-open-a",
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": FOCUSED_FG_CMD },
                }
            }),
        );
        turn.wait_for_snapshots();
        let exec_a = find_obs_id_for_gen(&turn, ITEM, gen_a);
        // Close Turn 1 while A is still open so A is carried into Turn 2.
        turn.finish();
        mark_codex_turn_idle(&turn, &runtime, "turn-r39-open-a");

        let run_id_1 = "test-39dd1111-2222-4333-8444-111111111111";
        let run_id_2 = "test-39ee2222-2222-4333-8444-222222222222";
        let run_id_3 = "test-39ff3333-2222-4333-8444-333333333333";
        let runs_root = EngramHost::run_artifact_directory(&worktree)
            .expect("worktree exposes launcher run artifact directory");
        let dir_1 = runs_root.join(run_id_1);
        let dir_2 = runs_root.join(run_id_2);
        let dir_3 = prepare_ordinary_focused_run_dir(&worktree, run_id_3);

        dispatch_next_turn(&turn);
        let gen_b = activate_codex_turn(&turn, &runtime, "turn-r39-open-b");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-r39-open-b",
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": FOCUSED_FG_CMD },
                }
            }),
        );
        turn.wait_for_snapshots();
        let exec_b = find_obs_id_for_gen(&turn, ITEM, gen_b);
        let obs_b_started_at = {
            let inner = turn.state.inner.lock().unwrap();
            inner.test_run_observations[&exec_b]
                .summary
                .started_at
                .clone()
                .expect("R39 open B observation started_at")
        };
        write_passed_ordinary_focused_run_at(
            &worktree,
            &turn.session_id,
            run_id_3,
            "cargo",
            &["test", "--lib"],
            "cargo-libtest",
            &obs_b_started_at,
        );

        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/commandExecution/outputDelta",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-r39-open-b",
                    "itemId": ITEM,
                    "delta": format!("RUN {}\nRUN {}\n", dir_1.display(), dir_2.display()),
                }
            }),
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-r39-open-b",
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": FOCUSED_FG_CMD,
                        "status": "completed",
                        "exitCode": 0,
                        "aggregatedOutput": format!(
                            "RUN {}\nPASS {run_id_3} exit=0\nresults: {}\nfocused: passed exit=0 log={}\n",
                            dir_3.display(),
                            dir_3.join("results.json").display(),
                            dir_3.join("focused.log").display(),
                        ),
                    },
                }
            }),
        );
        turn.wait_for_snapshots();

        let (a_state, a_artifact, b_state, b_artifact) = {
            let inner = turn.state.inner.lock().unwrap();
            let obs_a = &inner.test_run_observations[&exec_a];
            let obs_b = &inner.test_run_observations[&exec_b];
            (
                obs_a.summary.state,
                obs_a.artifact.as_ref().map(|a| a.run_id.clone()),
                obs_b.summary.state,
                obs_b.artifact.as_ref().map(|a| a.run_id.clone()),
            )
        };
        let (open_checks, collision_markers) = turn.record(|record| {
            let open_ch = record
                .engram
                .active_turn_checks
                .iter()
                .filter(|c| c.key == ITEM && c.end.is_none())
                .count();
            let coll = record.engram.collision_retained_codex_executions.len();
            (open_ch, coll)
        });
        if a_state != TestRunState::Unknown
            || a_artifact.is_some()
            || b_state != TestRunState::Unknown
            || b_artifact.is_some()
            || open_checks != 0
            || collision_markers < 2
        {
            failures.push(format!(
                "open_earlier_collision: a_state={a_state:?} (expected Unknown), a_artifact={a_artifact:?}, b_state={b_state:?} (expected Unknown), b_artifact={b_artifact:?}, open_checks={open_checks}, collision_markers={collision_markers} (expected >= 2)"
            ));
        }
    }

    assert!(
        failures.is_empty(),
        "R39 foreground contradictory-stream assertions failed:\n{}",
        failures.join("\n")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ordinary_reused_item_r40_oversized_ordinary_replay_preserves_clean_capture() {
    const FOCUSED_FG_CMD: &str = "node scripts/test-launcher.mjs focused -- cargo test --lib";

    let mut failures: Vec<String> = Vec::new();
    for (variant, terminal_before_reply, contradictory_stream) in [
        ("pre_reply_clean_oversized", true, false),
        ("post_reply_clean_oversized", false, false),
        ("pre_reply_contradictory_oversized", true, true),
    ] {
        let (turn, worktree) = two_turns(&format!("ordinary-reuse-r40-oversized-{variant}"));
        let worktree_cwd = cwd(&worktree);
        let runtime = shared_runtime(&turn);
        let pending: CodexPendingRequestMap = Arc::new(Mutex::new(HashMap::new()));

        // Turn 1 (A): cleanly settled ordinary execution on ITEM so ITEM is reused.
        let gen_a = activate_codex_turn(&turn, &runtime, "turn-r40-a");
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/started",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-r40-a",
                    "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": SIZE_TEST },
                }
            }),
        );
        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({
                "method": "item/completed",
                "params": {
                    "threadId": THREAD,
                    "turnId": "turn-r40-a",
                    "item": {
                        "type": "commandExecution",
                        "id": ITEM,
                        "cwd": worktree_cwd,
                        "command": SIZE_TEST,
                        "status": "completed",
                        "exitCode": 0,
                        "aggregatedOutput": PASSING,
                    },
                }
            }),
        );
        turn.wait_for_snapshots();
        let exec_a = find_obs_id_for_gen(&turn, ITEM, gen_a);
        assert_eq!(
            turn.state.inner.lock().unwrap().test_run_observations[&exec_a]
                .summary
                .state,
            TestRunState::Passed
        );
        turn.finish();
        mark_codex_turn_idle(&turn, &runtime, "turn-r40-a");

        // Turn 2 (B): real handle_shared_codex_start_turn RPC -> ID-less
        // turn/started -> turnless foreground launcher start on reused ITEM.
        let run_id_1 = "test-40aa1111-2222-4333-8444-111111111111";
        let run_id_2 = "test-40bb2222-2222-4333-8444-222222222222";
        let run_id_3 = "test-40cc3333-2222-4333-8444-333333333333";
        let runs_root = EngramHost::run_artifact_directory(&worktree)
            .expect("worktree exposes launcher run artifact directory");
        let dir_1 = runs_root.join(run_id_1);
        let dir_2 = runs_root.join(run_id_2);
        let dir_3 = prepare_ordinary_focused_run_dir(&worktree, run_id_3);

        dispatch_next_turn(&turn);
        let gen_b = turn.record(|record| record.active_turn_generation);
        let mut writer = Vec::new();
        handle_shared_codex_start_turn(
            &mut writer,
            &pending,
            &turn.state,
            &runtime.runtime_id,
            &runtime.sessions,
            &runtime.thread_sessions,
            None,
            &turn.session_id,
            THREAD,
            None,
            CodexPromptCommand {
                active_turn_generation: gen_b,
                approval_policy: CodexApprovalPolicy::Never,
                attachments: Vec::new(),
                cwd: worktree_cwd.clone(),
                model: "gpt-5.4".to_owned(),
                prompt: "Turn B (R40 oversized replay)".to_owned(),
                reasoning_effort: CodexReasoningEffort::Medium,
                service_tier: None,
                resume_thread_id: None,
                sandbox_mode: CodexSandboxMode::WorkspaceWrite,
                delivery_receipt: None,
            },
        )
        .expect("start_turn should arm pending request");
        let (req_b, resp_b_tx) = take_pending_codex_request(&pending);
        let waiter_b_done = register_codex_reply_waiter_done(&req_b);

        send_codex_msg(
            &turn,
            &runtime,
            &pending,
            &json!({ "method": "turn/started", "params": { "threadId": THREAD, "turn": {} } }),
        );

        let start_frame = json!({
            "method": "item/started",
            "params": {
                "threadId": THREAD,
                "turnId": "turn-r40-b",
                "item": { "type": "commandExecution", "id": ITEM, "cwd": worktree_cwd, "command": FOCUSED_FG_CMD },
            }
        });

        // Minimally exceed the 256 KiB compaction threshold while supplying a
        // single valid unbound RUN + results.json.
        let tail = format!(
            "\nRUN {}\nPASS {run_id_3} exit=0\nresults: {}\nfocused: passed exit=0 log={}\n",
            dir_3.display(),
            dir_3.join("results.json").display(),
            dir_3.join("focused.log").display(),
        );
        let pad_len = (256 * 1024usize).saturating_sub(tail.len()) + 64;
        let oversized_output = format!("{}{}", "x".repeat(pad_len), tail);
        assert!(oversized_output.len() > 256 * 1024);

        let terminal_frame = json!({
            "method": "item/completed",
            "params": {
                "threadId": THREAD,
                "turnId": "turn-r40-b",
                "item": {
                    "type": "commandExecution",
                    "id": ITEM,
                    "cwd": worktree_cwd,
                    "command": FOCUSED_FG_CMD,
                    "status": "completed",
                    "exitCode": 0,
                    "aggregatedOutput": oversized_output,
                },
            }
        });

        let exec_b = if terminal_before_reply {
            // Defer the oversized tagged terminal BEFORE the Measured capture
            // exists for `Native("turn-r40-b")`, then create the Measured
            // capture before the `turn/start` RPC reply so replay sees both
            // the compacted `output_cut` terminal and the active Measured capture.
            send_codex_msg(&turn, &runtime, &pending, &terminal_frame);
            send_codex_msg(&turn, &runtime, &pending, &start_frame);
            turn.wait_for_snapshots();
            let exec_b = find_obs_id_for_gen(&turn, ITEM, gen_b);
            let obs_b_started_at = {
                let inner = turn.state.inner.lock().unwrap();
                inner.test_run_observations[&exec_b]
                    .summary
                    .started_at
                    .clone()
                    .expect("B observation started_at")
            };
            write_passed_ordinary_focused_run_at(
                &worktree,
                &turn.session_id,
                run_id_3,
                "cargo",
                &["test", "--lib"],
                "cargo-libtest",
                &obs_b_started_at,
            );
            if contradictory_stream {
                send_codex_msg(
                    &turn,
                    &runtime,
                    &pending,
                    &json!({
                        "method": "item/commandExecution/outputDelta",
                        "params": {
                            "threadId": THREAD,
                            "turnId": "turn-r40-b",
                            "itemId": ITEM,
                            "delta": format!("RUN {}\nRUN {}\n", dir_1.display(), dir_2.display()),
                        }
                    }),
                );
            }
            resp_b_tx
                .send(Ok(json!({ "turn": { "id": "turn-r40-b" } })))
                .expect("send B reply");
            recv_within_guard(&waiter_b_done, "R40 pre-reply B reply").expect("B waiter");
            exec_b
        } else {
            resp_b_tx
                .send(Ok(json!({ "turn": { "id": "turn-r40-b" } })))
                .expect("send B reply");
            recv_within_guard(&waiter_b_done, "R40 post-reply B reply").expect("B waiter");
            send_codex_msg(&turn, &runtime, &pending, &start_frame);
            turn.wait_for_snapshots();
            let exec_b = find_obs_id_for_gen(&turn, ITEM, gen_b);
            let obs_b_started_at = {
                let inner = turn.state.inner.lock().unwrap();
                inner.test_run_observations[&exec_b]
                    .summary
                    .started_at
                    .clone()
                    .expect("B observation started_at")
            };
            write_passed_ordinary_focused_run_at(
                &worktree,
                &turn.session_id,
                run_id_3,
                "cargo",
                &["test", "--lib"],
                "cargo-libtest",
                &obs_b_started_at,
            );
            send_codex_msg(&turn, &runtime, &pending, &terminal_frame);
            exec_b
        };
        wait_for_carried_snapshots(&turn);
        turn.wait_for_snapshots();

        let (a_state, b_state, b_artifact, b_obs_count) = {
            let inner = turn.state.inner.lock().unwrap();
            let obs_a = &inner.test_run_observations[&exec_a];
            let obs_b = &inner.test_run_observations[&exec_b];
            let b_count = inner
                .test_run_observations
                .values()
                .filter(|row| {
                    row.tool_identity == sha256_hex(ITEM.as_bytes()) && row.turn_generation == gen_b
                })
                .count();
            (
                obs_a.summary.state,
                obs_b.summary.state,
                obs_b.artifact.as_ref().map(|a| a.run_id.clone()),
                b_count,
            )
        };
        let (b_cards, open_checks, running_markers, collision_markers) = turn.record(|record| {
            let cards: Vec<CommandStatus> = record
                .session
                .messages
                .iter()
                .filter_map(|m| match m {
                    Message::Command {
                        command, status, ..
                    } if command == FOCUSED_FG_CMD => Some(*status),
                    _ => None,
                })
                .collect();
            let open_ch = record
                .engram
                .active_turn_checks
                .iter()
                .filter(|c| c.key == ITEM && c.end.is_none())
                .count();
            let markers = record.engram.running_codex_tests.len();
            let coll = record.engram.collision_retained_codex_executions.len();
            (cards, open_ch, markers, coll)
        });
        if contradictory_stream {
            if a_state != TestRunState::Passed
                || b_state != TestRunState::Unknown
                || b_artifact.is_some()
                || b_obs_count != 1
                || b_cards != vec![CommandStatus::Error]
                || open_checks != 0
                || running_markers != 0
                || collision_markers != 0
            {
                failures.push(format!(
                    "{variant}: a_state={a_state:?}, b_state={b_state:?} (expected Unknown), b_artifact={b_artifact:?} (expected None), b_obs_count={b_obs_count}, b_cards={b_cards:?} (expected [Error]), open_checks={open_checks}, running_markers={running_markers}, collision_markers={collision_markers}"
                ));
            }
        } else if a_state != TestRunState::Passed
            || b_state != TestRunState::Passed
            || b_artifact.as_deref() != Some(run_id_3)
            || b_obs_count != 1
            || b_cards != vec![CommandStatus::Success]
            || open_checks != 0
            || running_markers != 0
            || collision_markers != 0
        {
            failures.push(format!(
                "{variant}: a_state={a_state:?}, b_state={b_state:?} (expected Passed), b_artifact={b_artifact:?} (expected Some({run_id_3})), b_obs_count={b_obs_count}, b_cards={b_cards:?} (expected [Success]), open_checks={open_checks}, running_markers={running_markers}, collision_markers={collision_markers}"
            ));
        }
    }

    assert!(
        failures.is_empty(),
        "R40 oversized ordinary replay assertions failed:\n{}",
        failures.join("\n")
    );
}
