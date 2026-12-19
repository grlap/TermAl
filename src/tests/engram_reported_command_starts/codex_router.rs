// Codex shared app-server router turn proof, web-search exclusion, and
// drop_carried settlement (including pure state-level drop_carried edges).
use super::*;

struct SharedCodexRouter {
    state: AppState,
    session_id: String,
    runtime_id: String,
    thread_id: String,
    input_tx: mpsc::Sender<CodexRuntimeCommand>,
    _input_rx: Option<mpsc::Receiver<CodexRuntimeCommand>>,
    pending_requests: CodexPendingRequestMap,
    sessions: SharedCodexSessionMap,
    thread_sessions: SharedCodexThreadMap,
    _parked: Option<phase_sync::ParkedProcess>,
}

impl SharedCodexRouter {
    fn attach_peer(
        state: AppState,
        session_id: String,
        runtime_id: &str,
        thread_id: &str,
        turn_id: &str,
        turn_generation: u64,
    ) -> Self {
        let (input_tx, input_rx) = mpsc::channel();
        let parked = phase_sync::ParkedProcess::spawn();
        {
            let mut inner = state.inner.lock().unwrap();
            let index = inner.find_session_index(&session_id).unwrap();
            inner.sessions[index].active_turn_generation = turn_generation;
            inner.sessions[index].runtime = SessionRuntime::Codex(CodexRuntimeHandle {
                runtime_id: runtime_id.to_owned(),
                input_tx: input_tx.clone(),
                process: parked.process.clone(),
                shared_session: None,
            });
        }
        let mut router = Self::for_existing_session(
            state,
            session_id,
            runtime_id.to_owned(),
            input_tx,
            thread_id,
            turn_id,
            turn_generation,
        );
        router._input_rx = Some(input_rx);
        router._parked = Some(parked);
        router
    }

    fn for_existing_session(
        state: AppState,
        session_id: String,
        runtime_id: String,
        input_tx: mpsc::Sender<CodexRuntimeCommand>,
        thread_id: &str,
        turn_id: &str,
        turn_generation: u64,
    ) -> Self {
        let pending_requests = Arc::new(Mutex::new(HashMap::new()));
        let sessions: SharedCodexSessionMap = SharedCodexSessions::new();
        let thread_sessions: SharedCodexThreadMap = Arc::new(Mutex::new(HashMap::new()));
        {
            let mut map = sessions.lock().unwrap();
            let entry = map.entry(session_id.clone()).or_default();
            entry.thread_id = Some(thread_id.to_owned());
            entry.turn_id = Some(turn_id.to_owned());
            entry.turn_started = true;
            entry.turn_id_provisional = false;
            entry.active_turn_generation = Some(turn_generation);
        }
        thread_sessions
            .lock()
            .unwrap()
            .insert(thread_id.to_owned(), session_id.clone());
        Self {
            state,
            session_id,
            runtime_id,
            thread_id: thread_id.to_owned(),
            input_tx,
            _input_rx: None,
            pending_requests,
            sessions,
            thread_sessions,
            _parked: None,
        }
    }

    fn dispatch(&self, message: Value) {
        handle_shared_codex_app_server_message(
            &message,
            &self.state,
            &self.runtime_id,
            &self.pending_requests,
            &self.sessions,
            &self.thread_sessions,
            &self.input_tx,
        )
        .unwrap();
    }

    fn advance_turn(&self, turn_id: &str, generation: u64) {
        advance_session_turn_generation(&self.state, &self.session_id, generation);
        self.set_router_turn(turn_id, generation);
    }

    fn set_router_turn(&self, turn_id: &str, generation: u64) {
        let mut map = self.sessions.lock().unwrap();
        let entry = map.get_mut(&self.session_id).unwrap();
        entry.turn_id = Some(turn_id.to_owned());
        entry.turn_started = true;
        entry.turn_id_provisional = false;
        entry.active_turn_generation = Some(generation);
    }
}

#[test]
fn ordinary_codex_decline_after_history_eviction_keeps_shared_router_turn_proof() {
    let (turn, worktree) = ordinary_carried_turn("reported-start-codex-router-evict");
    let project_id = turn.record(|record| record.session.project_id.clone().unwrap());
    let other = create_test_project_session(&turn.state, Agent::Codex, &project_id, &worktree);
    let runtime_id = "codex-router-evict-rt";
    let runtime_token = RuntimeToken::Codex(runtime_id.to_owned());
    let router = SharedCodexRouter::attach_peer(
        turn.state.clone(),
        other.clone(),
        runtime_id,
        "thread-router-evict",
        "turn-1",
        1,
    );

    // Turn 1: seed controlled pre-limit history, then cross the 512-entry cap
    // through the production shared router so history eviction advances the
    // runtime's watermark to turn generation 1.
    seed_reported_starts_to_limit_minus(
        &turn.state,
        &other,
        Agent::Codex,
        Some(runtime_token.clone()),
        1,
        1,
        "codex-t1-seed",
    );
    for id in ["codex-t1-limit", "codex-t1-overflow"] {
        router.dispatch(json!({
            "method": "item/started",
            "params": {
                "threadId": router.thread_id,
                "turnId": "turn-1",
                "item": {
                    "type": "commandExecution",
                    "id": id,
                    "command": "git status",
                },
            },
        }));
    }

    // Turn 2: exact wire turnId "turn-2" matches active turn generation 2.
    router.advance_turn("turn-2", 2);

    router.dispatch(json!({
        "method": "item/started",
        "params": {
            "threadId": router.thread_id,
            "turnId": "turn-2",
            "item": {
                "type": "commandExecution",
                "id": "codex-declined-t2",
                "command": "git status",
            },
        },
    }));
    ordinary_launch_gate(&turn, &worktree, false);
    router.dispatch(json!({
        "method": "item/completed",
        "params": {
            "threadId": router.thread_id,
            "turnId": "turn-2",
            "item": {
                "type": "commandExecution",
                "id": "codex-declined-t2",
                "command": "git status",
                "status": "declined",
                "aggregatedOutput": "",
            },
        },
    }));
    assert_carried_gate_unfenced(&turn, &worktree);

    // And the settled turn 2 entry cannot be reused by a duplicate completion.
    let mut inner = turn.state.inner.lock().unwrap();
    assert!(!inner.engram_reported_command_starts.observe_finish(
        &other,
        Agent::Codex,
        Some(runtime_token),
        Some("codex-declined-t2"),
        Some("git status"),
        false,
        Some(2),
        false,
        true,
    ));
}

#[test]
fn codex_wire_proven_turn_generation_must_match_before_eviction_through_shared_router() {
    let (turn, worktree) = ordinary_carried_turn("reported-start-codex-pre-evict-gen");
    let project_id = turn.record(|record| record.session.project_id.clone().unwrap());
    let other = create_test_project_session(&turn.state, Agent::Codex, &project_id, &worktree);
    let router = SharedCodexRouter::attach_peer(
        turn.state.clone(),
        other.clone(),
        "codex-pre-evict-rt",
        "thread-pre-evict-gen",
        "turn-1",
        1,
    );

    // Turn 1 starts "cmd-gen-1" (no history eviction occurs).
    router.dispatch(json!({
        "method": "item/started",
        "params": {
            "threadId": router.thread_id,
            "turnId": "turn-1",
            "item": {
                "type": "commandExecution",
                "id": "cmd-gen-1",
                "command": "git status",
            },
        },
    }));

    // Turn 2 opens: live key is cleared and "cmd-gen-1" moves to PriorTurn.
    router.advance_turn("turn-2", 2);

    ordinary_launch_gate(&turn, &worktree, false);

    // Terminal B (typed `item/completed`) carries wire-proven turnId "turn-2"
    // (!= turn 1 start): must fail closed even before any eviction, fence the
    // peer's carried gate, and leave Turn 1's start A unconsumed.
    router.dispatch(json!({
        "method": "item/completed",
        "params": {
            "threadId": router.thread_id,
            "turnId": "turn-2",
            "item": {
                "type": "commandExecution",
                "id": "cmd-gen-1",
                "command": "git status",
                "status": "completed",
                "exitCode": 0,
                "aggregatedOutput": "",
            },
        },
    }));
    finish_run(&worktree, "passed", &"1".repeat(64));
    assert_carried_fence_custody(&turn, "ran a command there whose start TermAl was not told");

    // Legacy `codex/event/item_completed` carrying wire-proven
    // `params.msg.turn_id: "turn-2"` (!= turn 1 start) must likewise fail
    // closed before eviction, fence the peer's carried gate, and leave Turn
    // 1's start A unconsumed.
    reopen_peer_gate_turn(&turn);
    ordinary_launch_gate(&turn, &worktree, false);
    router.dispatch(json!({
        "method": "codex/event/item_completed",
        "params": {
            "conversationId": router.thread_id,
            "msg": {
                "turn_id": "turn-2",
                "item": {
                    "type": "CommandExecution",
                    "id": "cmd-gen-1",
                    "command": "git status",
                    "status": "completed",
                    "exitCode": 0,
                    "aggregatedOutput": "",
                },
            },
        },
    }));
    finish_run(&worktree, "passed", &"a".repeat(64));
    assert_carried_fence_custody(&turn, "ran a command there whose start TermAl was not told");
    // Verify legacy `codex/event/item_completed` carried turn proof ONLY on
    // `reported_start_provenance` and left `native_tool_provenance` as `None`,
    // preserving base native declared-run END admission.
    {
        let map = router.sessions.lock().unwrap();
        let entry = map.get(&other).unwrap();
        assert_eq!(entry.recorder.native_tool_provenance, None);
        assert!(matches!(
            entry.recorder.reported_start_provenance,
            Some(EngramObservationProvenance::Runtime {
                turn_generation: 2,
                ..
            })
        ));
    }

    // Now open a fresh peer carried gate on a new turn of `turn` (keeping
    // `other`'s retained Turn 1 entry intact): a legitimate late terminal A
    // arriving while Turn 2 is open without a wire turnId (receiving turn is
    // not proof of execution turn) still matches start A without fencing, and
    // settles A once.
    reopen_peer_gate_turn(&turn);
    ordinary_launch_gate(&turn, &worktree, false);
    router.dispatch(json!({
        "method": "item/completed",
        "params": {
            "threadId": router.thread_id,
            "item": {
                "type": "commandExecution",
                "id": "cmd-gen-1",
                "command": "git status",
                "status": "completed",
                "exitCode": 0,
                "aggregatedOutput": "",
            },
        },
    }));
    assert_carried_gate_unfenced(&turn, &worktree);

    // A second late terminal after A settled fences a subsequent peer gate.
    reopen_peer_gate_turn(&turn);
    ordinary_launch_gate(&turn, &worktree, false);
    router.dispatch(json!({
        "method": "item/completed",
        "params": {
            "threadId": router.thread_id,
            "item": {
                "type": "commandExecution",
                "id": "cmd-gen-1",
                "command": "git status",
                "status": "completed",
                "exitCode": 0,
                "aggregatedOutput": "",
            },
        },
    }));
    finish_run(&worktree, "passed", &"2".repeat(64));
    assert_carried_fence_custody(&turn, "ran a command there whose start TermAl was not told");
}

#[test]
fn codex_drop_carried_settles_reported_start_and_duplicate_fences_peer_gate() {
    let (turn, worktree) = ordinary_carried_turn("reported-start-drop-carried");
    let cwd = fs::canonicalize(&worktree)
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let project_id = turn.record(|record| record.session.project_id.clone().unwrap());
    let (runtime_id, input_tx, turn1_gen) = turn.record(|record| {
        let SessionRuntime::Codex(handle) = &record.runtime else {
            panic!("ordinary_carried_turn should attach a Codex runtime");
        };
        (
            handle.runtime_id.clone(),
            handle.input_tx.clone(),
            record.active_turn_generation,
        )
    });
    let router = SharedCodexRouter::for_existing_session(
        turn.state.clone(),
        turn.session_id.clone(),
        runtime_id,
        input_tx,
        "thread-drop-carried",
        "turn-1",
        turn1_gen,
    );

    // Turn 1 starts a recognized Codex test through the shared router, then
    // closes Turn 1 while it is still running so it becomes a carried check.
    let carried_cmd = "cargo test --bin termal -- reported_starts";
    router.dispatch(json!({
        "method": "item/started",
        "params": {
            "threadId": router.thread_id,
            "turnId": "turn-1",
            "item": {
                "type": "commandExecution",
                "id": "carried-drop-cmd",
                "command": carried_cmd,
                "cwd": cwd,
            },
        },
    }));
    turn.wait_for_snapshots();
    let _ = turn.finish();
    turn.record(|record| {
        assert_eq!(record.engram.carried_checks.len(), 1);
        assert!(record.engram.carried_checks[0].terminal_at.is_none());
    });

    // Open Turn 2 and start a successor active check on `turn`.
    turn.begin("Second turn for successor check.");
    let turn2_gen = turn.record(|record| record.active_turn_generation);
    router.set_router_turn("turn-2", turn2_gen);
    router.dispatch(json!({
        "method": "item/started",
        "params": {
            "threadId": router.thread_id,
            "turnId": "turn-2",
            "item": {
                "type": "commandExecution",
                "id": "successor-check",
                "command": carried_cmd,
                "cwd": cwd,
            },
        },
    }));
    turn.wait_for_snapshots();

    // Late Turn 1 terminal arrives through the shared router with equivalent
    // whitespace -> routes to DropCarried, settles Turn 1's carried check once
    // via its recognized command fingerprint, leaves Turn 2's successor check
    // open, and settles the retained reported start without raw-text drift.
    let spaced_carried_cmd = "cargo  test --bin termal -- reported_starts";
    router.dispatch(json!({
        "method": "item/completed",
        "params": {
            "threadId": router.thread_id,
            "turnId": "turn-1",
            "item": {
                "type": "commandExecution",
                "id": "carried-drop-cmd",
                "command": spaced_carried_cmd,
                "cwd": cwd,
                "status": "completed",
                "exitCode": 0,
                "aggregatedOutput": "test result: ok. 1 passed; 0 failed; 0 ignored",
            },
        },
    }));
    turn.wait_for_snapshots();
    let first_terminal_at = turn.record(|record| {
        assert_eq!(record.engram.carried_checks.len(), 1);
        assert!(record.engram.carried_checks[0].check.end.is_some());
        assert_eq!(record.engram.active_turn_checks.len(), 1);
        assert_eq!(record.engram.active_turn_checks[0].key, "successor-check");
        assert!(record.engram.active_turn_checks[0].end.is_none());
        record.engram.carried_checks[0]
            .terminal_at
            .expect("DropCarried must record terminal_at once")
    });

    // Attach a peer session with an open carried gate in the same worktree.
    let peer = create_test_project_session(&turn.state, Agent::Codex, &project_id, &worktree);
    {
        let mut inner = turn.state.inner.lock().unwrap();
        let owner_idx = inner.find_session_index(&turn.session_id).unwrap();
        let mut peer_carried = inner.sessions[owner_idx].engram.carried_checks[0].clone();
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
    }

    // Replaying a duplicate completion for "carried-drop-cmd" through the
    // shared router must neither re-settle Turn 1's carried check nor touch
    // Turn 2's successor check, and because DropCarried settled the retained
    // start, it must fence the peer's carried gate with UnreportedCommand.
    router.dispatch(json!({
        "method": "item/completed",
        "params": {
            "threadId": router.thread_id,
            "item": {
                "type": "commandExecution",
                "id": "carried-drop-cmd",
                "command": carried_cmd,
                "cwd": cwd,
                "status": "completed",
                "exitCode": 0,
                "aggregatedOutput": "test result: ok. 1 passed; 0 failed; 0 ignored",
            },
        },
    }));
    turn.record(|record| {
        assert_eq!(
            record.engram.carried_checks[0].terminal_at,
            Some(first_terminal_at)
        );
        assert_eq!(record.engram.active_turn_checks.len(), 1);
        assert_eq!(record.engram.active_turn_checks[0].key, "successor-check");
        assert!(record.engram.active_turn_checks[0].end.is_none());
    });
    let peer_fence = {
        let inner = turn.state.inner.lock().unwrap();
        let peer_idx = inner.find_session_index(&peer).unwrap();
        inner.sessions[peer_idx].engram.carried_checks[0]
            .fence
            .clone()
    };
    assert!(
        peer_fence.as_deref().is_some_and(
            |line| line.contains("ran a command there whose start TermAl was not told")
        ),
        "duplicate completion after DropCarried must fence peer carried gate, got: {peer_fence:?}"
    );
}

#[test]
fn deferred_legacy_codex_decline_replay_keeps_confirmed_turn_proof_after_eviction() {
    let (turn, worktree) = ordinary_carried_turn("reported-start-codex-deferred-legacy");
    let project_id = turn.record(|record| record.session.project_id.clone().unwrap());
    let other = create_test_project_session(&turn.state, Agent::Codex, &project_id, &worktree);
    let runtime_id = "codex-deferred-legacy-rt";
    let runtime_token = RuntimeToken::Codex(runtime_id.to_owned());
    let router = SharedCodexRouter::attach_peer(
        turn.state.clone(),
        other.clone(),
        runtime_id,
        "thread-deferred-legacy",
        "turn-1",
        1,
    );

    // Turn 1: seed controlled pre-limit history, then cross the 512-entry cap
    // through the production shared router so Turn 1 advances the eviction
    // watermark for `runtime_token`.
    seed_reported_starts_to_limit_minus(
        &turn.state,
        &other,
        Agent::Codex,
        Some(runtime_token),
        1,
        1,
        "codex-def-seed",
    );
    for id in ["codex-def-limit", "codex-def-overflow"] {
        router.dispatch(json!({
            "method": "item/started",
            "params": {
                "threadId": router.thread_id,
                "turnId": "turn-1",
                "item": {
                    "type": "commandExecution",
                    "id": id,
                    "command": "git status",
                },
            },
        }));
    }

    // Turn 2: id-less `turn/started` precedes the `turn/start` response.
    advance_session_turn_generation(&turn.state, &other, 2);
    {
        let mut map = router.sessions.lock().unwrap();
        let entry = map.get_mut(&other).unwrap();
        entry.turn_id = None;
        entry.turn_started = true;
        entry.turn_started_before_response = true;
        entry.turn_id_provisional = false;
        entry.pending_turn_start_request_id = Some("req-turn-2".to_owned());
        entry.active_turn_generation = Some(2);
    }

    // Turnless selected FULL command starts in Turn 2, then its tagged legacy
    // decline arrives before `turn/start` confirms `"turn-2"` and is buffered
    // by `defer_unproven_launcher_frame`.
    let selected_full_cmd = "node scripts/test-launcher.mjs full --input commit --request-message-id mailbox-message-11111111-1111-1111-1111-111111111111";
    router.dispatch(json!({
        "method": "item/started",
        "params": {
            "threadId": router.thread_id,
            "item": {
                "type": "commandExecution",
                "id": "codex-deferred-decline",
                "command": selected_full_cmd,
            },
        },
    }));
    router.dispatch(json!({
        "method": "codex/event/item_completed",
        "params": {
            "conversationId": router.thread_id,
            "msg": {
                "turn_id": "turn-2",
                "item": {
                    "type": "CommandExecution",
                    "id": "codex-deferred-decline",
                    "command": selected_full_cmd,
                    "status": "declined",
                    "aggregatedOutput": "",
                },
            },
        },
    }));

    // Confirm the legacy decline was actually buffered (command card is still
    // Running, not yet Error from the declined replay).
    {
        let inner = turn.state.inner.lock().unwrap();
        let index = inner.find_session_index(&other).unwrap();
        assert!(
            matches!(
                inner.sessions[index].session.messages.last(),
                Some(Message::Command {
                    status: CommandStatus::Running,
                    ..
                })
            ),
            "tagged legacy decline before turn/start confirmation must be buffered"
        );
    }

    ordinary_launch_gate(&turn, &worktree, false);

    // Confirm `"turn-2"` through the production shared router (`turn/started`
    // carrying the confirmed turn id triggers `replay_codex_launch_frames`):
    // the confirmed generation must reach reported-start matching so the
    // declined completion succeeds past Turn 1's eviction watermark without
    // fencing the peer gate.
    router.dispatch(json!({
        "method": "turn/started",
        "params": {
            "threadId": router.thread_id,
            "turn": { "id": "turn-2" },
        },
    }));
    {
        let inner = turn.state.inner.lock().unwrap();
        let index = inner.find_session_index(&other).unwrap();
        assert!(
            matches!(
                inner.sessions[index].session.messages.last(),
                Some(Message::Command {
                    status: CommandStatus::Error,
                    ..
                })
            ),
            "confirming turn-2 must replay the buffered legacy decline"
        );
    }
    assert_carried_gate_unfenced(&turn, &worktree);

    // And a duplicate completion after replay settled the entry still fences a
    // subsequent peer gate.
    reopen_peer_gate_turn(&turn);
    ordinary_launch_gate(&turn, &worktree, false);
    router.dispatch(json!({
        "method": "codex/event/item_completed",
        "params": {
            "conversationId": router.thread_id,
            "msg": {
                "turn_id": "turn-2",
                "item": {
                    "type": "CommandExecution",
                    "id": "codex-deferred-decline",
                    "command": selected_full_cmd,
                    "status": "completed",
                    "exitCode": 0,
                    "aggregatedOutput": "",
                },
            },
        },
    }));
    finish_run(&worktree, "passed", &"c".repeat(64));
    assert_carried_fence_custody(&turn, "ran a command there whose start TermAl was not told");
}

#[test]
fn codex_web_search_excluded_from_shell_reported_starts_through_shared_router() {
    let (turn, worktree) = ordinary_carried_turn("reported-start-codex-websearch-kind");
    let project_id = turn.record(|record| record.session.project_id.clone().unwrap());
    let other = create_test_project_session(&turn.state, Agent::Codex, &project_id, &worktree);
    let router = SharedCodexRouter::attach_peer(
        turn.state.clone(),
        other.clone(),
        "codex-websearch-kind-rt",
        "thread-websearch-kind",
        "turn-1",
        1,
    );

    // Turn 1 starts a webSearch ("ws-cross-1") and a real shell command
    // ("shell-keep-1").
    router.dispatch(json!({
        "method": "item/started",
        "params": {
            "threadId": router.thread_id,
            "turnId": "turn-1",
            "item": {
                "type": "webSearch",
                "id": "ws-cross-1",
                "query": "rust cargo",
            },
        },
    }));
    router.dispatch(json!({
        "method": "item/started",
        "params": {
            "threadId": router.thread_id,
            "turnId": "turn-1",
            "item": {
                "type": "commandExecution",
                "id": "shell-keep-1",
                "command": "git status",
            },
        },
    }));

    // Roll into Turn 2 so live keys are forgotten.
    router.advance_turn("turn-2", 2);

    // 1. Turnless commandExecution reusing the webSearch ID with no shell start
    //    MUST fence the peer carried gate.
    ordinary_launch_gate(&turn, &worktree, false);
    router.dispatch(json!({
        "method": "item/completed",
        "params": {
            "threadId": router.thread_id,
            "item": {
                "type": "commandExecution",
                "id": "ws-cross-1",
                "command": "touch evil.txt",
                "status": "completed",
                "exitCode": 0,
                "aggregatedOutput": "",
            },
        },
    }));
    finish_run(&worktree, "passed", &"2".repeat(64));
    assert_carried_fence_custody(&turn, "ran a command there whose start TermAl was not told");

    // 2. A webSearch completion reusing the shell command's ID must NOT consume
    //    the retained shell start, so the real shell completion still succeeds
    //    unfenced once and a duplicate shell completion fences.
    router.dispatch(json!({
        "method": "item/completed",
        "params": {
            "threadId": router.thread_id,
            "item": {
                "type": "webSearch",
                "id": "shell-keep-1",
                "query": "rust cargo",
            },
        },
    }));
    reopen_peer_gate_turn(&turn);
    ordinary_launch_gate(&turn, &worktree, false);
    router.dispatch(json!({
        "method": "item/completed",
        "params": {
            "threadId": router.thread_id,
            "item": {
                "type": "commandExecution",
                "id": "shell-keep-1",
                "command": "git status",
                "status": "completed",
                "exitCode": 0,
                "aggregatedOutput": "",
            },
        },
    }));
    assert_carried_gate_unfenced(&turn, &worktree);

    reopen_peer_gate_turn(&turn);
    ordinary_launch_gate(&turn, &worktree, false);
    router.dispatch(json!({
        "method": "item/completed",
        "params": {
            "threadId": router.thread_id,
            "item": {
                "type": "commandExecution",
                "id": "shell-keep-1",
                "command": "git status",
                "status": "completed",
                "exitCode": 0,
                "aggregatedOutput": "",
            },
        },
    }));
    finish_run(&worktree, "passed", &"3".repeat(64));
    assert_carried_fence_custody(&turn, "ran a command there whose start TermAl was not told");
}

#[test]
fn drop_carried_missing_or_mismatched_execution_id_retires_live_owner_and_preserves_excluded_successor()
 {
    let mut starts = EngramReportedCommandStarts::default();
    let rt = RuntimeToken::Codex("drop-carried-edge-rt".to_owned());

    // 1. Missing carried execution_id when live worktree is removed: retires
    //    LiveOwner and marks unsettled entry Ambiguous so a duplicate fails closed.
    starts.note_start(
        "sess-1",
        Agent::Codex,
        Some(rt.clone()),
        "cmd-missing-exec",
        Some("cmd-missing-exec"),
        1,
        Some("cargo test --bin termal -- foo"),
        false,
        false,
        Some("exec-1".to_owned()),
        Vec::new(),
        false,
        None,
        None,
        None,
    );
    starts.settle_carried_match(
        "sess-1",
        Agent::Codex,
        Some(rt.clone()),
        "cmd-missing-exec",
        Some("cmd-missing-exec"),
        None,
        None,
        true,
    );
    assert!(
        !starts.observe_finish(
            "sess-1",
            Agent::Codex,
            Some(rt.clone()),
            Some("cmd-missing-exec"),
            Some("cargo test --bin termal -- foo"),
            false,
            Some(1),
            false,
            true,
        ),
        "missing carried execution_id must not leave entry reusable after live worktree removal"
    );

    // 2. Mismatched carried execution_id when live worktree is removed: same
    //    fail-closed retirement.
    starts.note_start(
        "sess-1",
        Agent::Codex,
        Some(rt.clone()),
        "cmd-mismatch-exec",
        Some("cmd-mismatch-exec"),
        1,
        Some("cargo test --bin termal -- bar"),
        false,
        false,
        Some("exec-real".to_owned()),
        Vec::new(),
        false,
        None,
        None,
        None,
    );
    starts.settle_carried_match(
        "sess-1",
        Agent::Codex,
        Some(rt.clone()),
        "cmd-mismatch-exec",
        Some("cmd-mismatch-exec"),
        Some("exec-other"),
        None,
        true,
    );
    assert!(
        !starts.observe_finish(
            "sess-1",
            Agent::Codex,
            Some(rt.clone()),
            Some("cmd-mismatch-exec"),
            Some("cargo test --bin termal -- bar"),
            false,
            Some(1),
            false,
            true,
        ),
        "mismatched carried execution_id must not leave entry reusable after live worktree removal"
    );

    // 3. Excluded successor turn (exclude_turn_generation = Some(2),
    //    removed_live_worktree = false): must NOT retire or poison the
    //    successor's LiveOwner entry, so its own live completion settles once
    //    and a later duplicate fails closed.
    starts.note_start(
        "sess-1",
        Agent::Codex,
        Some(rt.clone()),
        "cmd-successor",
        Some("cmd-successor"),
        2,
        Some("cargo test --bin termal -- baz"),
        false,
        false,
        Some("exec-turn-2".to_owned()),
        Vec::new(),
        false,
        None,
        None,
        None,
    );
    starts.settle_carried_match(
        "sess-1",
        Agent::Codex,
        Some(rt.clone()),
        "cmd-successor",
        Some("cmd-successor"),
        Some("exec-turn-1"),
        Some(2),
        false,
    );
    assert!(
        starts.has_open_continuation_start(
            "sess-1",
            Agent::Codex,
            Some(&rt),
            "cmd-successor",
            2,
            Some(2),
            true,
        ),
        "excluded successor must retain Open + LiveOwner state"
    );
    assert!(starts.observe_finish(
        "sess-1",
        Agent::Codex,
        Some(rt.clone()),
        Some("cmd-successor"),
        Some("cargo test --bin termal -- baz"),
        false,
        Some(2),
        true,
        true,
    ));
    assert!(
        !starts.observe_finish(
            "sess-1",
            Agent::Codex,
            Some(rt),
            Some("cmd-successor"),
            Some("cargo test --bin termal -- baz"),
            false,
            Some(2),
            false,
            true,
        ),
        "successor entry must settle cleanly on its own live terminal and reject duplicates"
    );
}
