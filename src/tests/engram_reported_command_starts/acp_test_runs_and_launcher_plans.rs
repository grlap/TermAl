// Refused/ambiguous ACP test-run observations, ordinary trace/active-check
// overlap, and provisional/shared launcher-plan publication and flush guards.
use super::*;

const FOCUSED_LAUNCHER_CMD: &str = "node scripts/test-launcher.mjs focused --input commit --detach --notify coordinator -- cargo test --lib";
const FOCUSED_LIB_ARGV: [&str; 3] = ["cargo", "test", "--lib"];
const FOCUSED_BINS_ARGV: [&str; 3] = ["cargo", "test", "--bins"];

fn register_detached_plain_focused_run(
    state: &AppState,
    writer: &str,
    worktree: &FsPath,
    argv: &[&str],
) -> (String, PathBuf, String) {
    let run_id = format!("test-{}", Uuid::new_v4());
    let run_dir = EngramHost::run_artifact_directory(worktree)
        .unwrap()
        .join(&run_id);
    fs::create_dir_all(&run_dir).unwrap();
    let started = test_run_timestamp();
    fs::write(
        run_dir.join("request.json"),
        serde_json::to_vec(&json!({
            "runId": run_id,
            "root": worktree,
            "owner": writer,
            "creatorPid": std::process::id(),
            "started": started,
            "full": false,
            "detached": true,
            "stages": [{"name": "focused", "command": argv[0], "args": &argv[1..]}],
        }))
        .unwrap(),
    )
    .unwrap();
    let ack = state
        .register_test_run(
            writer,
            RegisterTestRunRequest {
                run_id: run_id.clone(),
                run_directory: test_run_display_path(&run_dir),
            },
        )
        .unwrap();
    assert!(ack.registered);
    (run_id, run_dir, started)
}

fn settle_detached_plain_focused_run(
    state: &AppState,
    run_id: &str,
    run_dir: &FsPath,
    started: &str,
) {
    fs::write(
        run_dir.join("results.json"),
        json!({
            "runId": run_id,
            "state": "passed",
            "started": started,
            "ended": test_run_timestamp(),
            "exitCode": 0,
            "stages": [{"name": "focused", "state": "passed", "code": 0, "cleanup": {"state": "reaped"}}],
        })
        .to_string(),
    )
    .unwrap();
    state.refresh_test_runs_with(&|_, _| true, &|_, _| {});
}

fn write_focused_launcher_request(
    base_dir: &FsPath,
    owner: &str,
    worktree: &FsPath,
    argv: &[&str],
) -> (String, PathBuf) {
    let run = format!("test-{}", Uuid::new_v4());
    let dir = base_dir.with_file_name(&run);
    fs::create_dir(&dir).unwrap();
    fs::write(
        dir.join("request.json"),
        json!({
            "runId": run,
            "owner": owner,
            "root": worktree,
            "creatorPid": std::process::id(),
            "started": test_run_timestamp(),
            "input": "commit",
            "full": false,
            "detached": true,
            "notifyTo": "coordinator",
            "stages": [{"name": "focused", "command": argv[0], "args": &argv[1..]}],
        })
        .to_string(),
    )
    .unwrap();
    (run, dir)
}

fn post_test_run_registration(
    app: &axum::Router,
    rt: &tokio::runtime::Runtime,
    session_id: &str,
    run_id: &str,
    run_dir: &FsPath,
) -> (StatusCode, Value) {
    let req = Request::builder()
        .method("POST")
        .uri(format!("/api/sessions/{session_id}/test-runs"))
        .header("content-type", "application/json")
        .body(Body::from(
            json!({
                "runId": run_id,
                "runDirectory": test_run_display_path(run_dir),
            })
            .to_string(),
        ))
        .unwrap();
    rt.block_on(request_json::<Value>(app, req))
}

#[test]
fn refused_ambiguous_acp_test_command_never_creates_enriches_or_passes_test_run_observation() {
    let (turn_a, worktree_a) = ordinary_carried_turn("reported-start-tr-refused-a");
    let project_id = turn_a.record(|record| record.session.project_id.clone().unwrap());
    let other =
        create_test_project_session(&turn_a.state, Agent::OpenCode, &project_id, &worktree_a);
    let mut peer = AcpNotificationPeer::attached(
        turn_a.state.clone(),
        other.clone(),
        AcpAgent::OpenCode,
        "opencode-tr-refused-rt",
        1,
    )
    .with_conv_session("oc-tr-refused-conv");

    // Case 1: Non-test start -> slot eviction -> Ambiguous -> refused in_progress
    // carrying a recognized foreground test + completed exit 0 must create ZERO
    // Test Runs observations.
    peer.send_update(json!({
        "sessionUpdate": "tool_call",
        "toolCallId": "oc-tr-1",
        "kind": "execute",
        "status": "in_progress",
        "rawInput": { "command": "echo harmless" },
    }));
    seed_running_worktrees_for_eviction(&turn_a.state, &other, &["oc-tr-1"], "oc-tr-pad1");
    peer.send_update(json!({
        "sessionUpdate": "tool_call",
        "toolCallId": "oc-tr-evict1",
        "kind": "execute",
        "status": "in_progress",
        "rawInput": { "command": "git status" },
    }));
    peer.send_update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "oc-tr-1",
        "kind": "execute",
        "status": "in_progress",
        "rawInput": { "command": "cargo test --lib" },
    }));
    peer.send_update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "oc-tr-1",
        "kind": "execute",
        "status": "completed",
        "rawInput": { "command": "cargo test --lib" },
        "rawOutput": { "exitCode": 0, "output": "test result: ok. 1 passed; 0 failed" },
    }));
    {
        let inner = turn_a.state.inner.lock().unwrap();
        let tool_id = sha256_hex(b"oc-tr-1");
        let rows: Vec<_> = inner
            .test_run_observations
            .values()
            .filter(|row| row.tool_identity == tool_id)
            .collect();
        assert!(
            rows.is_empty(),
            "refused ambiguous ACP start/end must never create a Test Runs row, got: {rows:?}"
        );
    }

    // Case 2: Unclassified pending start -> slot eviction -> Ambiguous ->
    // terminal supplying a recognized test must NOT enrich the unclassified
    // placeholder into a Passed Test Runs row.
    peer.send_update(json!({
        "sessionUpdate": "tool_call",
        "toolCallId": "oc-tr-2",
        "kind": "execute",
        "status": "pending",
        "title": "shell",
    }));
    seed_running_worktrees_for_eviction(&turn_a.state, &other, &["oc-tr-2"], "oc-tr-pad2");
    peer.send_update(json!({
        "sessionUpdate": "tool_call",
        "toolCallId": "oc-tr-evict2",
        "kind": "execute",
        "status": "in_progress",
        "rawInput": { "command": "git status" },
    }));
    // Duplicate `tool_call` (create) on evicted `oc-tr-2` is refused and marks it Ambiguous.
    peer.send_update(json!({
        "sessionUpdate": "tool_call",
        "toolCallId": "oc-tr-2",
        "kind": "execute",
        "status": "in_progress",
        "rawInput": { "command": "cargo test --lib" },
    }));
    peer.send_update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "oc-tr-2",
        "kind": "execute",
        "status": "completed",
        "rawInput": { "command": "cargo test --lib" },
        "rawOutput": { "exitCode": 0, "output": "test result: ok. 1 passed; 0 failed" },
    }));
    {
        let inner = turn_a.state.inner.lock().unwrap();
        let tool_id = sha256_hex(b"oc-tr-2");
        let rows: Vec<_> = inner
            .test_run_observations
            .values()
            .filter(|row| row.tool_identity == tool_id)
            .collect();
        assert!(
            rows.is_empty(),
            "ambiguous ACP terminal must never enrich an unclassified placeholder into a Test Runs row, got: {rows:?}"
        );
    }

    // Case 3: Legitimate recognized test start -> slot eviction -> Ambiguous ->
    // ambiguous terminal exit 0 must NOT mark the original owner's row Passed.
    peer.send_update(json!({
        "sessionUpdate": "tool_call",
        "toolCallId": "oc-tr-3",
        "kind": "execute",
        "status": "in_progress",
        "rawInput": { "command": "cargo test --lib" },
    }));
    seed_running_worktrees_for_eviction(&turn_a.state, &other, &["oc-tr-3"], "oc-tr-pad3");
    peer.send_update(json!({
        "sessionUpdate": "tool_call",
        "toolCallId": "oc-tr-evict3",
        "kind": "execute",
        "status": "in_progress",
        "rawInput": { "command": "git status" },
    }));
    peer.send_update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "oc-tr-3",
        "kind": "execute",
        "status": "in_progress",
        "rawInput": { "command": "echo contradictory" },
    }));
    peer.send_update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "oc-tr-3",
        "kind": "execute",
        "status": "completed",
        "rawInput": { "command": "cargo test --lib" },
        "rawOutput": { "exitCode": 0, "output": "test result: ok. 1 passed; 0 failed" },
    }));
    {
        let inner = turn_a.state.inner.lock().unwrap();
        let tool_id = sha256_hex(b"oc-tr-3");
        let row = inner
            .test_run_observations
            .values()
            .find(|row| row.tool_identity == tool_id)
            .expect("original legitimate start should still have its Test Runs row");
        assert_ne!(
            row.summary.state,
            TestRunState::Passed,
            "ambiguous ACP terminal must never mark the original owner's Test Runs row Passed"
        );
        assert!(
            row.summary.ended_at.is_none(),
            "ambiguous ACP terminal must not settle the original owner's Test Runs row"
        );
    }

    // Case 4: Interleaved state mutation right before the final lock via
    // `TEST_ENGRAM_AFTER_START_RESOLUTION` evicts `oc-tr-4` after initial read;
    // the mutation-point refusal must block Test Runs row creation too.
    peer.send_update(json!({
        "sessionUpdate": "tool_call",
        "toolCallId": "oc-tr-4",
        "kind": "execute",
        "status": "in_progress",
        "rawInput": { "command": "echo before-interleave" },
    }));
    {
        let state_for_hook = turn_a.state.clone();
        let other_for_hook = other;
        TEST_ENGRAM_AFTER_START_RESOLUTION.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move || {
                let mut inner = state_for_hook.inner.lock().unwrap();
                let index = inner.find_session_index(&other_for_hook).unwrap();
                inner.sessions[index]
                    .engram
                    .running_command_worktrees
                    .retain(|(key, _)| key != "oc-tr-4");
                inner
                    .engram_reported_command_starts
                    .note_worktree_evicted(&other_for_hook, "oc-tr-4");
            }));
        });
    }
    peer.send_update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "oc-tr-4",
        "kind": "execute",
        "status": "in_progress",
        "rawInput": { "command": "cargo test --lib" },
    }));
    {
        let inner = turn_a.state.inner.lock().unwrap();
        let tool_id = sha256_hex(b"oc-tr-4");
        let rows: Vec<_> = inner
            .test_run_observations
            .values()
            .filter(|row| row.tool_identity == tool_id)
            .collect();
        assert!(
            rows.is_empty(),
            "interleaved eviction before final start lock must refuse BOTH start and Test Runs row, got: {rows:?}"
        );
    }

    // Case 5: Live-slot contradictory `in_progress` carrying a recognized test
    // marks the entry Ambiguous at `note_start` and must NOT create a Test Runs row.
    peer.send_update(json!({
        "sessionUpdate": "tool_call",
        "toolCallId": "oc-tr-5",
        "kind": "execute",
        "status": "in_progress",
        "rawInput": { "command": "echo live-original" },
    }));
    peer.send_update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "oc-tr-5",
        "kind": "execute",
        "status": "in_progress",
        "rawInput": { "command": "cargo test --lib" },
    }));
    peer.send_update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "oc-tr-5",
        "kind": "execute",
        "status": "completed",
        "rawInput": { "command": "cargo test --lib" },
        "rawOutput": { "exitCode": 0, "output": "test result: ok. 1 passed; 0 failed" },
    }));
    {
        let inner = turn_a.state.inner.lock().unwrap();
        let tool_id = sha256_hex(b"oc-tr-5");
        let rows: Vec<_> = inner
            .test_run_observations
            .values()
            .filter(|row| row.tool_identity == tool_id)
            .collect();
        assert!(
            rows.is_empty(),
            "live-slot contradictory ACP in_progress marked Ambiguous must never create a Test Runs row, got: {rows:?}"
        );
    }
}

#[test]
fn refused_acp_start_still_marks_same_session_open_turn_check_overlapped() {
    let _placement = TestTempRootDirectoryScope::repository_local();
    let turn = EOCheckedTurn::start_named_for("reported-start-own-check-overlap", Agent::Kimi);
    let worktree_a = PathBuf::from(
        turn.record(|record| record.engram.observed_source_root().unwrap().root.clone()),
    );
    let recorder = turn.recorder();
    let mut peer = AcpNotificationPeer::attached_with_recorder(
        turn.state.clone(),
        turn.session_id.clone(),
        AcpAgent::Kimi,
        "kimi-own-overlap-rt",
        1,
        recorder,
    )
    .with_conv_session("kimi-own-overlap-conv");

    // 1. Start a genuine recognized test check in worktree A.
    peer.send_update(json!({
        "sessionUpdate": "tool_call",
        "toolCallId": "own-check-1",
        "title": "Bash",
        "kind": "execute",
        "status": "pending",
    }));
    peer.send_update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "own-check-1",
        "kind": "execute",
        "status": "in_progress",
        "rawInput": {
            "command": "cargo test --lib",
            "cwd": worktree_a.to_string_lossy(),
        },
    }));
    turn.record(|record| {
        let check = record
            .engram
            .active_turn_checks
            .iter()
            .find(|check| check.key == "own-check-1")
            .expect("recognized Kimi test should open an active turn check");
        assert!(
            !check.overlapped,
            "own check starts clean before concurrent write"
        );
    });

    // 2. Deliver a refused unannounced `tool_call_update` writing in worktree A.
    //    It must NOT install a slot or running key, yet MUST still mark the
    //    session's own open turn check overlapped.
    peer.send_update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "refused-writer-1",
        "kind": "execute",
        "status": "in_progress",
        "rawInput": {
            "command": "touch dirty.txt",
            "cwd": worktree_a.to_string_lossy(),
        },
    }));
    turn.record(|record| {
        assert!(
            !record
                .engram
                .running_command_worktrees
                .iter()
                .any(|(key, _)| key == "refused-writer-1"),
            "refused ACP start must not install a worktree slot"
        );
        assert!(
            !record
                .engram
                .running_command_keys
                .contains_key("refused-writer-1"),
            "refused ACP start must not insert into running_command_keys"
        );
        let check = record
            .engram
            .active_turn_checks
            .iter()
            .find(|check| check.key == "own-check-1")
            .expect("own check should remain tracked");
        assert!(
            check.overlapped,
            "refused ACP writing start in the same worktree must still mark the session's own open turn check overlapped"
        );
    });
}

#[test]
fn ambiguous_acp_completion_never_reports_passed_in_ordinary_trace_or_active_check() {
    let (turn_a, worktree_a) = ordinary_carried_turn("reported-start-ambig-ordinary-a");
    let project_id = turn_a.record(|record| record.session.project_id.clone().unwrap());
    let other =
        create_test_project_session(&turn_a.state, Agent::OpenCode, &project_id, &worktree_a);
    let mut peer = AcpNotificationPeer::attached(
        turn_a.state.clone(),
        other.clone(),
        AcpAgent::OpenCode,
        "opencode-ambig-ordinary-rt",
        1,
    )
    .with_conv_session("oc-ambig-ordinary-conv");
    bind_peer_session_trace(
        &turn_a,
        &other,
        "bound-oc-ambig-ordinary-turn",
        Some(&worktree_a),
    );

    // 1. Start OpenCode `cargo test --lib`, evict its worktree slot, mark it
    //    Ambiguous via contradictory progress, then deliver exitCode 0 + passing stdout.
    peer.send_update(json!({
        "sessionUpdate": "tool_call",
        "toolCallId": "oc-ambig-pass",
        "kind": "execute",
        "status": "in_progress",
        "rawInput": {
            "command": "cargo test --lib",
            "cwd": worktree_a.to_string_lossy(),
        },
    }));
    seed_running_worktrees_for_eviction(
        &turn_a.state,
        &other,
        &["oc-ambig-pass"],
        "oc-ambig-pass-pad",
    );
    peer.send_update(json!({
        "sessionUpdate": "tool_call",
        "toolCallId": "oc-ambig-pass-evict",
        "kind": "execute",
        "status": "in_progress",
        "rawInput": { "command": "git status" },
    }));
    peer.send_update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "oc-ambig-pass",
        "kind": "execute",
        "status": "in_progress",
        "rawInput": { "command": "echo contradictory" },
    }));
    peer.send_update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "oc-ambig-pass",
        "kind": "execute",
        "status": "completed",
        "rawInput": { "command": "cargo test --lib" },
        "rawOutput": {
            "exitCode": 0,
            "output": "running 1 test\ntest result: ok. 1 passed; 0 failed\n",
        },
    }));
    {
        let inner = turn_a.state.inner.lock().unwrap();
        let index = inner.find_session_index(&other).unwrap();
        let trace_entry = inner.sessions[index]
            .engram
            .unadmitted_active_turn
            .as_ref()
            .and_then(|trace| {
                trace
                    .commands
                    .iter()
                    .find(|entry| entry.tool_key == "oc-ambig-pass")
            })
            .expect("original recognized command should remain in ordinary turn trace");
        assert_ne!(
            trace_entry.check.observed_result,
            EngramObservedCheckResult::Passed,
            "ambiguous ACP completion must never mark ordinary turn trace Passed"
        );
        if let Some(check) = inner.sessions[index]
            .engram
            .active_turn_checks
            .iter()
            .find(|check| check.key == "oc-ambig-pass")
        {
            assert!(
                check
                    .end
                    .as_ref()
                    .is_none_or(|end| end.exit != EngramCommandExit::Code(0)),
                "ambiguous ACP completion must never settle active_turn_checks with exit Code(0)"
            );
        }
    }

    // 2. Positive control: a clean unambiguous OpenCode completion still settles
    //    as Succeeded in ordinary trace and Code(0) in active_turn_checks.
    peer.send_update(json!({
        "sessionUpdate": "tool_call",
        "toolCallId": "oc-clean-pass",
        "kind": "execute",
        "status": "in_progress",
        "rawInput": {
            "command": "cargo test --lib",
            "cwd": worktree_a.to_string_lossy(),
        },
    }));
    peer.send_update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "oc-clean-pass",
        "kind": "execute",
        "status": "completed",
        "rawOutput": {
            "exitCode": 0,
            "output": "running 1 test\ntest result: ok. 1 passed; 0 failed\n",
        },
    }));
    {
        let inner = turn_a.state.inner.lock().unwrap();
        let index = inner.find_session_index(&other).unwrap();
        let trace_entry = inner.sessions[index]
            .engram
            .unadmitted_active_turn
            .as_ref()
            .and_then(|trace| {
                trace
                    .commands
                    .iter()
                    .find(|entry| entry.tool_key == "oc-clean-pass")
            })
            .expect("clean OpenCode check should be in ordinary turn trace");
        assert_eq!(
            trace_entry.check.observed_result,
            EngramObservedCheckResult::Passed,
            "clean unambiguous OpenCode completion must still settle Passed"
        );
        let check = inner.sessions[index]
            .engram
            .active_turn_checks
            .iter()
            .find(|check| check.key == "oc-clean-pass")
            .expect("clean OpenCode check should be in active_turn_checks");
        assert_eq!(
            check.end.as_ref().map(|end| end.exit),
            Some(EngramCommandExit::Code(0)),
            "clean unambiguous OpenCode completion must still record exit Code(0)"
        );
    }
}

#[test]
fn refused_duplicate_launcher_start_never_publishes_shared_launcher_plan() {
    let _placement = TestTempRootDirectoryScope::repository_local();
    let turn = EOCheckedTurn::start_named_for("reported-start-launcher-plan", Agent::OpenCode);
    let worktree_a = PathBuf::from(
        turn.record(|record| record.engram.observed_source_root().unwrap().root.clone()),
    );
    let project_id = turn.record(|record| record.session.project_id.clone().unwrap());
    let writer = create_test_project_session(&turn.state, Agent::Codex, &project_id, &worktree_a);
    let recorder = turn.recorder();
    let mut peer = AcpNotificationPeer::attached_with_recorder(
        turn.state.clone(),
        turn.session_id.clone(),
        AcpAgent::OpenCode,
        "opencode-launcher-plan-rt",
        1,
        recorder,
    )
    .with_conv_session("oc-launcher-plan-conv");

    // Register a detached plain worker in the same worktree while the pending
    // unclassified start is open, then settle it before the real launcher starts.
    let (plain_run, plain_dir, plain_started) =
        register_detached_plain_focused_run(&turn.state, &writer, &worktree_a, &FOCUSED_LIB_ARGV);

    // 1. Start an unclassified pending OpenCode call while the plain worker is
    //    active, settle the plain worker, evict the pending call's worktree slot,
    //    then send a refused duplicate `tool_call` (create) carrying `FOCUSED_LAUNCHER_CMD`
    //    AND a refused statusless `tool_call_update` carrying `FOCUSED_LAUNCHER_CMD`.
    peer.send_update(json!({
        "sessionUpdate": "tool_call",
        "toolCallId": "oc-launch-pending",
        "kind": "execute",
        "status": "pending",
        "title": "shell",
    }));
    settle_detached_plain_focused_run(&turn.state, &plain_run, &plain_dir, &plain_started);

    seed_running_worktrees_for_eviction(
        &turn.state,
        &turn.session_id,
        &["oc-launch-pending"],
        "oc-launch-pad",
    );
    peer.send_update(json!({
        "sessionUpdate": "tool_call",
        "toolCallId": "oc-launch-evict",
        "kind": "execute",
        "status": "in_progress",
        "rawInput": { "command": "git status" },
    }));
    peer.send_update(json!({
        "sessionUpdate": "tool_call",
        "toolCallId": "oc-launch-pending",
        "kind": "execute",
        "status": "in_progress",
        "rawInput": { "command": FOCUSED_LAUNCHER_CMD },
    }));
    peer.send_update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "oc-launch-pending",
        "kind": "execute",
        "rawInput": { "command": FOCUSED_LAUNCHER_CMD },
    }));

    // 2. Now start a genuine launcher call AFTER the plain worker settled and
    //    POST its registration. If either refused frame polluted the earlier
    //    unclassified start's shared LauncherPlan, admission sees two possible
    //    matching launches (one overlapped by the earlier plain worker) and
    //    rejects this genuine POST with 409 "ambiguous launcher identity".
    peer.send_update(json!({
        "sessionUpdate": "tool_call",
        "toolCallId": "oc-launch-real",
        "kind": "execute",
        "status": "in_progress",
        "rawInput": {
            "command": FOCUSED_LAUNCHER_CMD,
            "cwd": test_run_display_path(&worktree_a),
        },
    }));
    let (real_run, real_dir) = write_focused_launcher_request(
        &plain_dir,
        &turn.session_id,
        &worktree_a,
        &FOCUSED_LIB_ARGV,
    );
    let app = app_router(turn.state.clone());
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let (status, body) =
        post_test_run_registration(&app, &rt, &turn.session_id, &real_run, &real_dir);
    assert_eq!(
        status,
        StatusCode::CREATED,
        "subsequent genuine launcher POST must succeed (not 409 ambiguous from refused duplicate's polluted LauncherPlan): {body}"
    );
}

#[test]
fn fresh_acp_launcher_start_after_history_eviction_keeps_plain_worker_flush_protection() {
    let _placement = TestTempRootDirectoryScope::repository_local();
    let turn = std::rc::Rc::new(EOCheckedTurn::start_named_for(
        "reported-start-evict-fresh-launcher",
        Agent::Gemini,
    ));
    let worktree_a = PathBuf::from(
        turn.record(|record| record.engram.observed_source_root().unwrap().root.clone()),
    );
    let project_id = turn.record(|record| record.session.project_id.clone().unwrap());
    let writer = create_test_project_session(&turn.state, Agent::Codex, &project_id, &worktree_a);
    let recorder = turn.recorder();
    let mut peer = AcpNotificationPeer::attached_with_recorder(
        turn.state.clone(),
        turn.session_id.clone(),
        AcpAgent::Gemini,
        "gemini-evict-fresh-rt",
        1,
        recorder,
    )
    .with_conv_session("gem-evict-fresh-conv")
    .with_gemini_prompt_active();

    // Cross the reported-start history cap for this runtime so the eviction
    // watermark is populated for unrelated earlier IDs.
    seed_reported_starts_to_limit_minus(
        &turn.state,
        &turn.session_id,
        Agent::Gemini,
        Some(peer.runtime_token.clone()),
        1,
        1,
        "gem-evict-seed",
    );
    let cwd = test_run_display_path(&worktree_a);
    for id in ["gem-evict-limit", "gem-evict-overflow"] {
        peer.send_update(json!({
            "sessionUpdate": "tool_call",
            "toolCallId": id,
            "title": "Run command",
            "kind": "execute",
            "status": "in_progress",
            "rawInput": { "cwd": cwd, "CommandLine": "git status" },
        }));
        peer.send_update(json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": id,
            "title": "Run command",
            "kind": "execute",
            "status": "completed",
            "rawOutput": { "exit_code": 0, "stdout": "ok\n" },
        }));
    }

    let (plain_run, plain_dir, plain_started) =
        register_detached_plain_focused_run(&turn.state, &writer, &worktree_a, &FOCUSED_LIB_ARGV);
    let app = app_router(turn.state.clone());
    let rt = std::rc::Rc::new(
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap(),
    );
    let (flush_run, flush_dir) = write_focused_launcher_request(
        &plain_dir,
        &turn.session_id,
        &worktree_a,
        &FOCUSED_LIB_ARGV,
    );

    peer.send_update(
        json!({ "sessionUpdate": "agent_thought_chunk", "content": { "text": "Preparing" } }),
    );
    {
        let turn = turn.clone();
        let app = app.clone();
        let rt = rt.clone();
        let plain_dir = plain_dir.clone();
        let plain_run = plain_run.clone();
        let plain_started = plain_started.clone();
        let flush_run = flush_run.clone();
        let flush_dir = flush_dir.clone();
        TEST_ACP_AFTER_THINKING_FLUSH.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move || {
                // Plain worker finishes during the thinking flush of a brand-new
                // fresh ACP launcher after history eviction.
                settle_detached_plain_focused_run(
                    &turn.state,
                    &plain_run,
                    &plain_dir,
                    &plain_started,
                );
                let (status, body) =
                    post_test_run_registration(&app, &rt, &turn.session_id, &flush_run, &flush_dir);
                assert_eq!(
                    status,
                    StatusCode::CONFLICT,
                    "fresh ACP launcher after history eviction must still reject POST when plain worker settles during flush: {body}"
                );
                let error = body["error"].as_str().unwrap_or("");
                assert!(
                    error.contains("detached plain worker") && !error.contains("ambiguous"),
                    "expected detached plain worker conflict without ambiguity: {body}"
                );
            }));
        });
    }

    peer.send_update(json!({
        "sessionUpdate": "tool_call",
        "toolCallId": "fresh-after-evict",
        "title": "Run command",
        "kind": "execute",
        "status": "in_progress",
        "rawInput": { "cwd": cwd, "CommandLine": FOCUSED_LAUNCHER_CMD },
    }));
    assert!(TEST_ACP_AFTER_THINKING_FLUSH.with(|slot| slot.borrow_mut().take().is_none()));

    // Positive control: cancel the overlapped launch and start a clean fresh
    // launcher after the plain worker has already settled -> POST succeeds.
    peer.send_update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "fresh-after-evict",
        "status": "cancelled",
    }));
    peer.send_update(json!({
        "sessionUpdate": "tool_call",
        "toolCallId": "fresh-clean-after-evict",
        "title": "Run command",
        "kind": "execute",
        "status": "in_progress",
        "rawInput": { "cwd": cwd, "CommandLine": FOCUSED_LAUNCHER_CMD },
    }));
    let (clean_run, clean_dir) = write_focused_launcher_request(
        &plain_dir,
        &turn.session_id,
        &worktree_a,
        &FOCUSED_LIB_ARGV,
    );
    let (status, body) =
        post_test_run_registration(&app, &rt, &turn.session_id, &clean_run, &clean_dir);
    assert_eq!(
        status,
        StatusCode::CREATED,
        "clean fresh ACP launcher after history eviction and settled worker must succeed: {body}"
    );
}

#[test]
fn provisional_acp_launcher_plan_guards_overlap_without_ambiguous_409_and_reverts_on_flush_error_or_rollover()
 {
    let _placement = TestTempRootDirectoryScope::repository_local();
    let turn = std::rc::Rc::new(EOCheckedTurn::start_named_for(
        "reported-start-provisional-plan",
        Agent::Gemini,
    ));
    let worktree_a = PathBuf::from(
        turn.record(|record| record.engram.observed_source_root().unwrap().root.clone()),
    );
    let project_id = turn.record(|record| record.session.project_id.clone().unwrap());
    let writer = create_test_project_session(&turn.state, Agent::Codex, &project_id, &worktree_a);
    let recorder = turn.recorder();
    let mut peer = AcpNotificationPeer::attached_with_recorder(
        turn.state.clone(),
        turn.session_id.clone(),
        AcpAgent::Gemini,
        "gemini-provisional-plan-rt",
        1,
        recorder,
    )
    .with_conv_session("gem-provisional-conv")
    .with_gemini_prompt_active();

    let cwd = test_run_display_path(&worktree_a);

    let register_and_settle_plain_worker =
        |pending_call_id: &str, peer: &mut AcpNotificationPeer| {
            let (plain_run, plain_dir, plain_started) = register_detached_plain_focused_run(
                &turn.state,
                &writer,
                &worktree_a,
                &FOCUSED_LIB_ARGV,
            );
            peer.send_update(json!({
                "sessionUpdate": "tool_call",
                "toolCallId": pending_call_id,
                "title": "Run command",
                "kind": "execute",
                "status": "pending",
                "rawInput": { "cwd": cwd },
            }));
            settle_detached_plain_focused_run(&turn.state, &plain_run, &plain_dir, &plain_started);
            plain_dir
        };

    let app = app_router(turn.state.clone());
    let rt = std::rc::Rc::new(
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap(),
    );

    // Subcase A: A genuine launcher ("real-launcher-1") already runs cleanly
    // (no plain-worker overlap) while a separate overlapped pending start
    // ("tentative-pending") enters a thinking flush with the same LAUNCH text.
    // During flush, the genuine launcher's POST must NOT receive a synthetic
    // 409 "ambiguous launcher identity" from the provisional second frame.
    // Then a turn rollover invalidates the provisional frame (even while a
    // lingering CheckStartExposure Arc survives), and a next-turn genuine
    // launcher POST also succeeds cleanly.
    let base_dir = register_and_settle_plain_worker("tentative-pending", &mut peer);
    let lingering_arc = {
        let inner = turn.state.inner.lock().unwrap();
        let tool_id = sha256_hex(b"tentative-pending");
        inner
            .test_runs
            .unclassified_commands
            .values()
            .find(|pending| pending.origin.tool_identity == tool_id)
            .and_then(|pending| pending.origin.check_start_exposure())
            .expect("pending unclassified start should carry an exposure")
    };
    peer.send_update(json!({
        "sessionUpdate": "tool_call",
        "toolCallId": "real-launcher-1",
        "title": "Run command",
        "kind": "execute",
        "status": "in_progress",
        "rawInput": { "cwd": cwd, "CommandLine": FOCUSED_LAUNCHER_CMD },
    }));
    let (real_run_1, real_dir_1) =
        write_focused_launcher_request(&base_dir, &turn.session_id, &worktree_a, &FOCUSED_LIB_ARGV);
    peer.send_update(
        json!({ "sessionUpdate": "agent_thought_chunk", "content": { "text": "Flushing" } }),
    );
    {
        let turn = turn.clone();
        let app = app.clone();
        let rt = rt.clone();
        let runtime_state = peer.runtime_state.clone();
        let real_run_1 = real_run_1.clone();
        let real_dir_1 = real_dir_1.clone();
        TEST_ACP_AFTER_THINKING_FLUSH.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move || {
                let (status, body) = post_test_run_registration(
                    &app,
                    &rt,
                    &turn.session_id,
                    &real_run_1,
                    &real_dir_1,
                );
                assert_eq!(
                    status,
                    StatusCode::CREATED,
                    "genuine launcher POST during another frame's provisional flush must not hit synthetic 409 ambiguous: {body}"
                );

                // Simulate a turn rollover mid-flush while `lingering_arc` keeps
                // the old DeferredStart alive.
                let mut inner = turn.state.inner.lock().unwrap();
                let index = inner.find_session_index(&turn.session_id).unwrap();
                inner.sessions[index].engram.running_command_worktrees.clear();
                inner.sessions[index].engram.running_command_keys.clear();
                inner.sessions[index].active_turn_generation = 2;
                clear_finished_unclassified_test_commands_locked(&mut inner, &turn.session_id, 1, true);
                runtime_state.lock().unwrap().observation_turn_generation = Some(2);
            }));
        });
    }
    peer.send_update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "tentative-pending",
        "title": "Run command",
        "kind": "execute",
        "status": "in_progress",
        "rawInput": { "cwd": cwd, "CommandLine": FOCUSED_LAUNCHER_CMD },
    }));
    assert!(TEST_ACP_AFTER_THINKING_FLUSH.with(|slot| slot.borrow_mut().take().is_none()));
    // Finish Turn 1's `real-launcher-1` before starting Turn 2's genuine launcher
    // while keeping `lingering_arc` alive across the rollover and POST.
    let turn1_provenance = EngramObservationProvenance::Runtime {
        token: peer.runtime_token.clone(),
        turn_generation: 1,
    };
    turn.state.engram_host().command_finished_reported(
        &turn.session_id,
        &turn1_provenance,
        Some(&turn1_provenance),
        Some(&peer.runtime_token),
        "real-launcher-1",
        Some("real-launcher-1"),
        FOCUSED_LAUNCHER_CMD,
        Some(FOCUSED_LAUNCHER_CMD),
        false,
        "",
        Some(EngramCommandExit::Unknown),
        false,
    );
    peer.send_update(json!({
        "sessionUpdate": "tool_call",
        "toolCallId": "real-launcher-2",
        "title": "Run command",
        "kind": "execute",
        "status": "in_progress",
        "rawInput": { "cwd": cwd, "CommandLine": FOCUSED_LAUNCHER_CMD },
    }));
    let (real_run_2, real_dir_2) =
        write_focused_launcher_request(&base_dir, &turn.session_id, &worktree_a, &FOCUSED_LIB_ARGV);
    let (status, body) =
        post_test_run_registration(&app, &rt, &turn.session_id, &real_run_2, &real_dir_2);
    assert_eq!(
        status,
        StatusCode::CREATED,
        "next-turn genuine launcher POST must succeed after provisional frame rollover even with lingering Arc: {body}"
    );
    drop(lingering_arc);
    peer.send_update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "real-launcher-2",
        "status": "cancelled",
    }));
    turn.record(|record| {
        assert!(
            record.pending_launcher_outputs.is_empty(),
            "Subcase B precondition: no other matching launcher may remain open"
        );
    });

    // Subcase B: With NO other matching launcher running (exact=0, possible=0),
    // a provisional statusless description during flush MUST protect its
    // overlapped root with 409 "detached plain worker" (not "ambiguous"), MUST
    // allow a different argv (201 CREATED), and if flush returns Err, MUST
    // revert the provisional guard so a subsequent genuine launcher POST succeeds.
    let base_dir_b = register_and_settle_plain_worker("flush-err-pending", &mut peer);
    let (blocked_run, blocked_dir) = write_focused_launcher_request(
        &base_dir_b,
        &turn.session_id,
        &worktree_a,
        &FOCUSED_LIB_ARGV,
    );
    let (other_run, other_dir) = write_focused_launcher_request(
        &base_dir_b,
        &turn.session_id,
        &worktree_a,
        &FOCUSED_BINS_ARGV,
    );
    let obs_provenance = EngramObservationProvenance::Runtime {
        token: peer.runtime_token.clone(),
        turn_generation: 2,
    };
    let flush_result = turn.state.engram_host().command_described_with_flush(
        &turn.session_id,
        &obs_provenance,
        Some(&obs_provenance),
        Some(&peer.runtime_token),
        "flush-err-pending",
        Some("flush-err-pending"),
        false,
        Some(FOCUSED_LAUNCHER_CMD),
        Some(&cwd),
        || {
            let (status, body) = post_test_run_registration(
                &app,
                &rt,
                &turn.session_id,
                &blocked_run,
                &blocked_dir,
            );
            assert_eq!(
                status,
                StatusCode::CONFLICT,
                "provisional description with real overlap and no other candidate must protect root during flush: {body}"
            );
            let error = body["error"].as_str().unwrap_or("");
            assert!(
                error.contains("detached plain worker") && !error.contains("ambiguous"),
                "required flush protection must report detached plain worker without ambiguity: {body}"
            );
            let (other_status, other_body) =
                post_test_run_registration(&app, &rt, &turn.session_id, &other_run, &other_dir);
            assert_eq!(
                other_status,
                StatusCode::CREATED,
                "provisional description must not block a different argv during flush: {other_body}"
            );
            Err(anyhow::anyhow!("simulated flush failure"))
        },
    );
    assert!(
        flush_result.is_err(),
        "simulated flush failure must propagate"
    );
    // Retry the exact same blocked POST immediately after flush error while no
    // other launcher candidate exists (`exact == 0 && possible == 0`): proves
    // `Drop` actually removed the provisional guard instead of relying on a
    // committed candidate to shadow a leaked provisional entry.
    turn.record(|record| {
        assert!(
            record.pending_launcher_outputs.is_empty(),
            "no committed launcher may exist before retrying blocked POST after flush error"
        );
    });
    let (retry_status, retry_body) =
        post_test_run_registration(&app, &rt, &turn.session_id, &blocked_run, &blocked_dir);
    assert_eq!(
        retry_status,
        StatusCode::CREATED,
        "retrying the same blocked POST immediately after flush error with zero candidates must succeed once Drop removes the provisional guard: {retry_body}"
    );

    peer.send_update(json!({
        "sessionUpdate": "tool_call",
        "toolCallId": "real-after-flush-err",
        "title": "Run command",
        "kind": "execute",
        "status": "in_progress",
        "rawInput": { "cwd": cwd, "CommandLine": FOCUSED_LAUNCHER_CMD },
    }));
    let (after_err_run, after_err_dir) = write_focused_launcher_request(
        &base_dir_b,
        &turn.session_id,
        &worktree_a,
        &FOCUSED_LIB_ARGV,
    );
    let (status, body) =
        post_test_run_registration(&app, &rt, &turn.session_id, &after_err_run, &after_err_dir);
    assert_eq!(
        status,
        StatusCode::CREATED,
        "subsequent genuine launcher POST with a distinct runId must also succeed after failed flush reverted provisional plan: {body}"
    );
}

#[test]
fn worktree_evicted_acp_continuation_protects_overlapped_post_during_flush() {
    let _placement = TestTempRootDirectoryScope::repository_local();
    let turn = std::rc::Rc::new(EOCheckedTurn::start_named_for(
        "reported-start-evicted-provisional",
        Agent::Gemini,
    ));
    let worktree_a = PathBuf::from(
        turn.record(|record| record.engram.observed_source_root().unwrap().root.clone()),
    );
    let project_id = turn.record(|record| record.session.project_id.clone().unwrap());
    let writer = create_test_project_session(&turn.state, Agent::Codex, &project_id, &worktree_a);
    let recorder = turn.recorder();
    let mut peer = AcpNotificationPeer::attached_with_recorder(
        turn.state.clone(),
        turn.session_id.clone(),
        AcpAgent::Gemini,
        "gemini-evicted-provisional-rt",
        1,
        recorder,
    )
    .with_conv_session("gem-evicted-provisional-conv")
    .with_gemini_prompt_active();

    let cwd = test_run_display_path(&worktree_a);
    let app = app_router(turn.state.clone());
    let rt = std::rc::Rc::new(
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap(),
    );

    // Path A: Gemini `pending` -> ordinary 64-slot worktree eviction (history
    // preserved) -> matching `in_progress` carrying `FOCUSED_LAUNCHER_CMD`. When the plain
    // worker settles during the thinking flush, a matching POST MUST receive
    // 409 "detached plain worker" (not 201 and not ambiguous), while a
    // different argv still gets 201.
    let (plain_run_a, plain_dir_a, plain_started_a) =
        register_detached_plain_focused_run(&turn.state, &writer, &worktree_a, &FOCUSED_LIB_ARGV);
    peer.send_update(json!({
        "sessionUpdate": "tool_call",
        "toolCallId": "evicted-prog-1",
        "title": "Run command",
        "kind": "execute",
        "status": "pending",
        "rawInput": { "cwd": cwd },
    }));
    seed_running_worktrees_for_eviction(
        &turn.state,
        &turn.session_id,
        &["evicted-prog-1"],
        "evict-prog-pad",
    );
    peer.send_update(json!({
        "sessionUpdate": "tool_call",
        "toolCallId": "evict-prog-push",
        "title": "Run command",
        "kind": "execute",
        "status": "in_progress",
        "rawInput": { "cwd": cwd, "CommandLine": "git status" },
    }));
    assert!(
        peer.running_worktrees("evicted-prog-1").is_none(),
        "evicted-prog-1 must be evicted from running_command_worktrees before in_progress"
    );
    let (prog_run, prog_dir) = write_focused_launcher_request(
        &plain_dir_a,
        &turn.session_id,
        &worktree_a,
        &FOCUSED_LIB_ARGV,
    );
    let (prog_other_run, prog_other_dir) = write_focused_launcher_request(
        &plain_dir_a,
        &turn.session_id,
        &worktree_a,
        &FOCUSED_BINS_ARGV,
    );
    peer.send_update(
        json!({ "sessionUpdate": "agent_thought_chunk", "content": { "text": "Flushing A" } }),
    );
    {
        let turn = turn.clone();
        let app = app.clone();
        let rt = rt.clone();
        let plain_run_a = plain_run_a.clone();
        let plain_dir_a = plain_dir_a.clone();
        let plain_started_a = plain_started_a.clone();
        let prog_run = prog_run.clone();
        let prog_dir = prog_dir.clone();
        let prog_other_run = prog_other_run.clone();
        let prog_other_dir = prog_other_dir.clone();
        TEST_ACP_AFTER_THINKING_FLUSH.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move || {
                settle_detached_plain_focused_run(
                    &turn.state,
                    &plain_run_a,
                    &plain_dir_a,
                    &plain_started_a,
                );
                let (status, body) =
                    post_test_run_registration(&app, &rt, &turn.session_id, &prog_run, &prog_dir);
                assert_eq!(
                    status,
                    StatusCode::CONFLICT,
                    "WorktreeEvicted ACP in_progress continuation must still block matching overlapped POST during flush: {body}"
                );
                let error = body["error"].as_str().unwrap_or("");
                assert!(
                    error.contains("detached plain worker") && !error.contains("ambiguous"),
                    "WorktreeEvicted in_progress flush protection must report detached plain worker without ambiguity: {body}"
                );

                let (other_status, other_body) = post_test_run_registration(
                    &app,
                    &rt,
                    &turn.session_id,
                    &prog_other_run,
                    &prog_other_dir,
                );
                assert_eq!(
                    other_status,
                    StatusCode::CREATED,
                    "WorktreeEvicted in_progress provisional guard must not block a different argv: {other_body}"
                );
            }));
        });
    }
    peer.send_update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "evicted-prog-1",
        "title": "Run command",
        "kind": "execute",
        "status": "in_progress",
        "rawInput": { "cwd": cwd, "CommandLine": FOCUSED_LAUNCHER_CMD },
    }));
    assert!(TEST_ACP_AFTER_THINKING_FLUSH.with(|slot| slot.borrow_mut().take().is_none()));
    // Clean up Path A before Path B so `pending_launcher_outputs` is empty.
    peer.send_update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "evicted-prog-1",
        "status": "cancelled",
    }));
    turn.record(|record| {
        assert!(
            record.pending_launcher_outputs.is_empty(),
            "Path B precondition: no open launcher may remain after Path A cancellation"
        );
    });

    // Path B: Gemini `pending` -> ordinary 64-slot worktree eviction (history
    // preserved) -> statusless description (`tool_call_update` without status)
    // carrying `FOCUSED_LAUNCHER_CMD`. Matching POST during flush MUST receive 409
    // "detached plain worker" (not 201 and not ambiguous), while a different
    // argv receives 201.
    let (plain_run_b, plain_dir_b, plain_started_b) =
        register_detached_plain_focused_run(&turn.state, &writer, &worktree_a, &FOCUSED_LIB_ARGV);
    peer.send_update(json!({
        "sessionUpdate": "tool_call",
        "toolCallId": "evicted-desc-1",
        "title": "Run command",
        "kind": "execute",
        "status": "pending",
        "rawInput": { "cwd": cwd },
    }));
    settle_detached_plain_focused_run(&turn.state, &plain_run_b, &plain_dir_b, &plain_started_b);
    seed_running_worktrees_for_eviction(
        &turn.state,
        &turn.session_id,
        &["evicted-desc-1"],
        "evict-desc-pad",
    );
    peer.send_update(json!({
        "sessionUpdate": "tool_call",
        "toolCallId": "evict-desc-push",
        "title": "Run command",
        "kind": "execute",
        "status": "in_progress",
        "rawInput": { "cwd": cwd, "CommandLine": "git status" },
    }));
    assert!(
        peer.running_worktrees("evicted-desc-1").is_none(),
        "evicted-desc-1 must be evicted from running_command_worktrees before statusless description"
    );
    let (desc_run, desc_dir) = write_focused_launcher_request(
        &plain_dir_b,
        &turn.session_id,
        &worktree_a,
        &FOCUSED_LIB_ARGV,
    );
    let (desc_other_run, desc_other_dir) = write_focused_launcher_request(
        &plain_dir_b,
        &turn.session_id,
        &worktree_a,
        &FOCUSED_BINS_ARGV,
    );
    peer.send_update(
        json!({ "sessionUpdate": "agent_thought_chunk", "content": { "text": "Flushing B" } }),
    );
    {
        let turn = turn.clone();
        let app = app.clone();
        let rt = rt.clone();
        let desc_run = desc_run.clone();
        let desc_dir = desc_dir.clone();
        let desc_other_run = desc_other_run.clone();
        let desc_other_dir = desc_other_dir.clone();
        TEST_ACP_AFTER_THINKING_FLUSH.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move || {
                let (status, body) =
                    post_test_run_registration(&app, &rt, &turn.session_id, &desc_run, &desc_dir);
                assert_eq!(
                    status,
                    StatusCode::CONFLICT,
                    "WorktreeEvicted ACP statusless description must still block matching overlapped POST during flush: {body}"
                );
                let error = body["error"].as_str().unwrap_or("");
                assert!(
                    error.contains("detached plain worker") && !error.contains("ambiguous"),
                    "WorktreeEvicted description flush protection must report detached plain worker without ambiguity: {body}"
                );

                let (other_status, other_body) = post_test_run_registration(
                    &app,
                    &rt,
                    &turn.session_id,
                    &desc_other_run,
                    &desc_other_dir,
                );
                assert_eq!(
                    other_status,
                    StatusCode::CREATED,
                    "WorktreeEvicted description provisional guard must not block a different argv: {other_body}"
                );
            }));
        });
    }
    peer.send_update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "evicted-desc-1",
        "title": "Run command",
        "kind": "execute",
        "rawInput": { "cwd": cwd, "CommandLine": FOCUSED_LAUNCHER_CMD },
    }));
    assert!(TEST_ACP_AFTER_THINKING_FLUSH.with(|slot| slot.borrow_mut().take().is_none()));
}
