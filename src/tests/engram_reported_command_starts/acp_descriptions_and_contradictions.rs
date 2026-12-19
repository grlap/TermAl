// ACP start/progress/description transitions, runtime-scoped eviction with
// overflow fallback, and contradictory terminal handling.
use super::*;

#[test]
fn acp_description_and_terminal_never_create_start_while_pending_to_in_progress_succeeds() {
    let cwd_str = |p: &FsPath| fs::canonicalize(p).unwrap().to_string_lossy().into_owned();

    // 1. Statusless description with cwd (no prior start) does not create a
    // reported start: terminal completion still fences with UnreportedCommand.
    let (turn, worktree) = ordinary_carried_turn("acp-describe-only");
    let project_id = turn.record(|record| record.session.project_id.clone().unwrap());
    let other = create_test_project_session(&turn.state, Agent::OpenCode, &project_id, &worktree);
    let mut recorder = session_recorder_with_provenance(
        turn.state.clone(),
        other,
        EngramObservationProvenance::Runtime {
            token: RuntimeToken::Acp("acp-1".to_owned()),
            turn_generation: 1,
        },
    );
    recorder
        .command_described(
            "call-desc-only",
            Some("git status"),
            Some(&cwd_str(&worktree)),
        )
        .unwrap();
    ordinary_launch_gate(&turn, &worktree, false);
    recorder
        .command_completed_with_reported_command(
            "call-desc-only",
            "git status",
            "git status",
            Some("git status"),
            "",
            CommandStatus::Success,
            EngramCommandExit::Code(0),
        )
        .unwrap();
    finish_run(&worktree, "passed", &"3".repeat(64));
    assert_carried_fence_custody(&turn, "ran a command there whose start TermAl was not told");

    // 2. Valid ACP tool_call create (pending) -> tool_call_update (in_progress)
    // -> description -> turn start -> completion succeeds without fencing, and
    // base running_command_keys handles cwd without any reported_starts cwd
    // dependency.
    let (turn, worktree) = ordinary_carried_turn("acp-pending-to-in-progress");
    let project_id = turn.record(|record| record.session.project_id.clone().unwrap());
    let other = create_test_project_session(&turn.state, Agent::OpenCode, &project_id, &worktree);
    let prov = EngramObservationProvenance::Runtime {
        token: RuntimeToken::Acp("acp-2".to_owned()),
        turn_generation: 1,
    };
    let mut recorder = session_recorder_with_provenance(turn.state.clone(), other.clone(), prov);
    recorder
        .command_started_in_at(
            "call-1",
            "Run command",
            None,
            None,
            false,
            engram_interference_tick(),
            |_| Ok(()),
        )
        .unwrap();
    recorder
        .command_started_in_at(
            "call-1",
            "git status",
            Some("git status"),
            Some(&cwd_str(&worktree)),
            true,
            engram_interference_tick(),
            |_| Ok(()),
        )
        .unwrap();
    recorder
        .command_described("call-1", Some("git status"), Some(&cwd_str(&worktree)))
        .unwrap();
    {
        let mut inner = turn.state.inner.lock().unwrap();
        let index = inner.find_session_index(&other).unwrap();
        inner.sessions[index].active_turn_generation += 1;
        engram_note_turn_started(&mut inner, index);
    }
    ordinary_launch_gate(&turn, &worktree, false);
    recorder
        .command_completed_with_reported_command(
            "call-1",
            "git status",
            "git status",
            Some("git status"),
            "",
            CommandStatus::Success,
            EngramCommandExit::Code(0),
        )
        .unwrap();
    assert_carried_gate_unfenced(&turn, &worktree);

    // 3. A second ACP tool_call create (is_acp_progress_update=false) with the
    // same ID and compatible or absent command text poisons the ID as Ambiguous.
    let (turn, worktree) = ordinary_carried_turn("acp-duplicate-create");
    let project_id = turn.record(|record| record.session.project_id.clone().unwrap());
    let other = create_test_project_session(&turn.state, Agent::OpenCode, &project_id, &worktree);
    let prov = EngramObservationProvenance::Runtime {
        token: RuntimeToken::Acp("acp-dup-create".to_owned()),
        turn_generation: 1,
    };
    let mut recorder = session_recorder_with_provenance(turn.state.clone(), other.clone(), prov);
    recorder
        .command_started_in_at(
            "call-dup-create",
            "git status",
            Some("git status"),
            None,
            false,
            engram_interference_tick(),
            |_| Ok(()),
        )
        .unwrap();
    recorder
        .command_started_in_at(
            "call-dup-create",
            "git status",
            Some("git status"),
            None,
            false,
            engram_interference_tick(),
            |_| Ok(()),
        )
        .unwrap();
    {
        let mut inner = turn.state.inner.lock().unwrap();
        let index = inner.find_session_index(&other).unwrap();
        inner.sessions[index].active_turn_generation += 1;
        engram_note_turn_started(&mut inner, index);
    }
    ordinary_launch_gate(&turn, &worktree, false);
    recorder
        .command_completed_with_reported_command(
            "call-dup-create",
            "git status",
            "git status",
            Some("git status"),
            "",
            CommandStatus::Success,
            EngramCommandExit::Code(0),
        )
        .unwrap();
    finish_run(&worktree, "passed", &"5".repeat(64));
    assert_carried_fence_custody(&turn, "ran a command there whose start TermAl was not told");

    // 4. Conflicting ACP progress update in the same turn poisons the ID as Ambiguous.
    let (turn, worktree) = ordinary_carried_turn("acp-conflicting-second-start");
    let project_id = turn.record(|record| record.session.project_id.clone().unwrap());
    let other = create_test_project_session(&turn.state, Agent::OpenCode, &project_id, &worktree);
    let prov = EngramObservationProvenance::Runtime {
        token: RuntimeToken::Acp("acp-3".to_owned()),
        turn_generation: 1,
    };
    let mut recorder = session_recorder_with_provenance(turn.state.clone(), other.clone(), prov);
    recorder
        .command_started_in_at(
            "call-conflict",
            "git status",
            Some("git status"),
            None,
            false,
            engram_interference_tick(),
            |_| Ok(()),
        )
        .unwrap();
    recorder
        .command_started_in_at(
            "call-conflict",
            "git diff",
            Some("git diff"),
            None,
            true,
            engram_interference_tick(),
            |_| Ok(()),
        )
        .unwrap();
    {
        let mut inner = turn.state.inner.lock().unwrap();
        let index = inner.find_session_index(&other).unwrap();
        inner.sessions[index].active_turn_generation += 1;
        engram_note_turn_started(&mut inner, index);
    }
    ordinary_launch_gate(&turn, &worktree, false);
    recorder
        .command_completed_with_reported_command(
            "call-conflict",
            "git diff",
            "git diff",
            Some("git diff"),
            "",
            CommandStatus::Success,
            EngramCommandExit::Code(0),
        )
        .unwrap();
    finish_run(&worktree, "passed", &"4".repeat(64));
    assert_carried_fence_custody(&turn, "ran a command there whose start TermAl was not told");
}

#[test]
fn acp_post_eviction_delayed_terminal_fails_closed_through_notification_handler() {
    let (turn, worktree) = ordinary_carried_turn("reported-start-acp-evict-notif");
    let project_id = turn.record(|record| record.session.project_id.clone().unwrap());
    let other = create_test_project_session(&turn.state, Agent::OpenCode, &project_id, &worktree);
    let mut peer = AcpNotificationPeer::unattached(
        turn.state.clone(),
        other.clone(),
        AcpAgent::OpenCode,
        "acp-notif-rt",
        1,
    );

    // Turn 1: start and settle "acp-reuse", seed controlled pre-limit history,
    // then cross the 512-entry cap through the production notification handler
    // so "acp-reuse"'s Settled tombstone is actually evicted.
    peer.send_update(json!({
        "sessionUpdate": "tool_call",
        "toolCallId": "acp-reuse",
        "kind": "execute",
        "status": "in_progress",
        "title": "git status",
        "rawInput": { "command": "git status" },
    }));
    peer.send_update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "acp-reuse",
        "kind": "execute",
        "status": "completed",
        "title": "git status",
        "rawInput": { "command": "git status" },
    }));
    seed_reported_starts_to_limit_minus(
        &turn.state,
        &other,
        Agent::OpenCode,
        Some(peer.runtime_token.clone()),
        1,
        1,
        "acp-seed",
    );
    for id in ["acp-fill-limit", "acp-fill-overflow"] {
        peer.send_update(json!({
            "sessionUpdate": "tool_call",
            "toolCallId": id,
            "kind": "execute",
            "status": "in_progress",
            "title": "git status",
            "rawInput": { "command": "git status" },
        }));
    }

    // Turn 2 opens: reuse "acp-reuse", then evict its live worktree key via
    // controlled pre-limit seeding + production handler overflow.
    peer.advance_turn(2);
    peer.send_update(json!({
        "sessionUpdate": "tool_call",
        "toolCallId": "acp-reuse",
        "kind": "execute",
        "status": "in_progress",
        "title": "git status",
        "rawInput": { "command": "git status" },
    }));
    seed_running_worktrees_to_limit_minus_one(&turn.state, &other, "acp-t2-seed");
    for id in ["acp-t2-fill-limit", "acp-t2-fill-overflow"] {
        peer.send_update(json!({
            "sessionUpdate": "tool_call",
            "toolCallId": id,
            "kind": "execute",
            "status": "in_progress",
            "title": "git status",
            "rawInput": { "command": "git status" },
        }));
    }

    ordinary_launch_gate(&turn, &worktree, false);
    // Delayed turn 1 terminal arrives while turn 2 is open: ACP stamps it with
    // generation 2, but because ACP frames carry no wire turnId it must fail
    // closed after history eviction and fence the carried gate.
    peer.send_update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "acp-reuse",
        "kind": "execute",
        "status": "completed",
        "title": "git status",
        "rawInput": { "command": "git status" },
    }));
    finish_run(&worktree, "passed", &"9".repeat(64));
    assert_carried_fence_custody(&turn, "ran a command there whose start TermAl was not told");
}

#[test]
fn gemini_conflicting_terminal_input_after_live_key_eviction_fences_carried_gate() {
    let (turn, worktree) = ordinary_carried_turn("reported-start-gemini-conflict");
    let project_id = turn.record(|record| record.session.project_id.clone().unwrap());
    let other = create_test_project_session(&turn.state, Agent::Gemini, &project_id, &worktree);
    let runtime_token = RuntimeToken::Acp("gemini-conflict-rt".to_owned());
    let (input_tx, _input_rx) = mpsc::channel();
    let mut acp_turn_state = AcpTurnState::default();
    let mut recorder = session_recorder_with_provenance(
        turn.state.clone(),
        other.clone(),
        EngramObservationProvenance::Runtime {
            token: runtime_token.clone(),
            turn_generation: 1,
        },
    );
    recorder.set_reported_start_runtime(Some(runtime_token.clone()));

    handle_acp_session_update(
        &json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "gem-conflict",
            "kind": "execute",
            "status": "in_progress",
            "title": "git status",
            "rawInput": { "command": "git status" },
        }),
        &turn.state,
        &other,
        &input_tx,
        &mut acp_turn_state,
        &mut recorder,
        AcpAgent::Gemini,
    )
    .unwrap();
    seed_running_worktrees_for_eviction(&turn.state, &other, &["gem-conflict"], "gem-fill");
    handle_acp_session_update(
        &json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "gem-evict-trigger",
            "kind": "execute",
            "status": "in_progress",
            "title": "git status",
            "rawInput": { "command": "git status" },
        }),
        &turn.state,
        &other,
        &input_tx,
        &mut acp_turn_state,
        &mut recorder,
        AcpAgent::Gemini,
    )
    .unwrap();

    ordinary_launch_gate(&turn, &worktree, false);
    // Terminal rawInput names a different command, marking GeminiToolInput
    // conflicted (`reported = None`). Must fail closed and leave the retained
    // start unconsumed.
    handle_acp_session_update(
        &json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "gem-conflict",
            "kind": "execute",
            "status": "completed",
            "title": "touch forged.txt",
            "rawInput": { "command": "touch forged.txt" },
        }),
        &turn.state,
        &other,
        &input_tx,
        &mut acp_turn_state,
        &mut recorder,
        AcpAgent::Gemini,
    )
    .unwrap();
    finish_run(&worktree, "passed", &"0".repeat(64));
    assert_carried_fence_custody(&turn, "ran a command there whose start TermAl was not told");

    let mut inner = turn.state.inner.lock().unwrap();
    // After a conflicted terminal, a later sparse (`None`) terminal must fail
    // closed instead of matching the unsettled retained start.
    assert!(!inner.engram_reported_command_starts.observe_finish(
        &other,
        Agent::Gemini,
        Some(runtime_token.clone()),
        Some("gem-conflict"),
        None,
        false,
        None,
        false,
        true,
    ));
    assert!(inner.engram_reported_command_starts.observe_finish(
        &other,
        Agent::Gemini,
        Some(runtime_token),
        Some("gem-conflict"),
        Some("git status"),
        false,
        None,
        false,
        true,
    ));
}

#[test]
fn opencode_statusless_description_records_command_without_cwd_and_blocks_mismatched_terminal() {
    // 1. OpenCode start with rawInput: None -> statusless description A (no
    // cwd) -> empty statusless update (must not erase A) -> live key loss ->
    // mismatched terminal B fails closed without consuming A; matching
    // terminal A still succeeds.
    let (turn, worktree) = ordinary_carried_turn("reported-start-opencode-desc");
    let project_id = turn.record(|record| record.session.project_id.clone().unwrap());
    let other = create_test_project_session(&turn.state, Agent::OpenCode, &project_id, &worktree);
    let mut peer = AcpNotificationPeer::unattached(
        turn.state.clone(),
        other,
        AcpAgent::OpenCode,
        "opencode-desc-rt",
        1,
    );

    // Start without rawInput and without cwd.
    peer.send_update(json!({
        "sessionUpdate": "tool_call",
        "toolCallId": "oc-desc-a",
        "kind": "execute",
        "status": "in_progress",
        "title": "Run command",
    }));
    // An early statusless update with an explicit empty command string must
    // not record an empty command identity or conflict with the later command.
    peer.send_update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "oc-desc-a",
        "kind": "execute",
        "title": "Run command",
        "rawInput": { "command": "" },
    }));
    // Statusless description supplies command A without cwd.
    peer.send_update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "oc-desc-a",
        "kind": "execute",
        "title": "git status",
        "rawInput": { "command": "git status" },
    }));
    // Subsequent statusless updates without rawInput or with blank command
    // text must neither erase A nor poison it as Ambiguous.
    peer.send_update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "oc-desc-a",
        "kind": "execute",
        "title": "Run command",
    }));
    for blank in ["", "   "] {
        peer.send_update(json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "oc-desc-a",
            "kind": "execute",
            "title": "Run command",
            "rawInput": { "command": blank },
        }));
    }

    // Lose live worktree key via turn boundary.
    peer.advance_turn(2);

    ordinary_launch_gate(&turn, &worktree, false);
    // Terminal B with different command fails closed and leaves A unconsumed.
    peer.send_update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "oc-desc-a",
        "kind": "execute",
        "status": "completed",
        "title": "touch forged.txt",
        "rawInput": { "command": "touch forged.txt" },
    }));
    finish_run(&worktree, "passed", &"3".repeat(64));
    assert_carried_fence_custody(&turn, "ran a command there whose start TermAl was not told");

    // Control: matching terminal A still succeeds against the retained start A.
    reopen_peer_gate_turn(&turn);
    ordinary_launch_gate(&turn, &worktree, false);
    peer.send_update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "oc-desc-a",
        "kind": "execute",
        "status": "completed",
        "title": "git status",
        "rawInput": { "command": "git status" },
    }));
    assert_carried_gate_unfenced(&turn, &worktree);

    // 2. Conflicting statusless description marks the Open entry Ambiguous.
    reopen_peer_gate_turn(&turn);
    peer.send_update(json!({
        "sessionUpdate": "tool_call",
        "toolCallId": "oc-desc-conflict",
        "kind": "execute",
        "status": "in_progress",
        "title": "Run command",
    }));
    peer.send_update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "oc-desc-conflict",
        "kind": "execute",
        "rawInput": { "command": "git status" },
    }));
    peer.send_update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "oc-desc-conflict",
        "kind": "execute",
        "rawInput": { "command": "git diff" },
    }));
    peer.advance_turn(3);
    ordinary_launch_gate(&turn, &worktree, false);
    peer.send_update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "oc-desc-conflict",
        "kind": "execute",
        "status": "completed",
        "rawInput": { "command": "git status" },
    }));
    finish_run(&worktree, "passed", &"4".repeat(64));
    assert_carried_fence_custody(&turn, "ran a command there whose start TermAl was not told");

    // 3. Post-flush re-verification: if the turn advances during thinking flush,
    // the stale description must not mutate the now-PriorTurn entry (so a
    // conflicting text in that stale description does not poison the entry).
    let (flush_turn, flush_worktree) = ordinary_carried_turn("reported-start-opencode-desc-flush");
    let flush_project_id = flush_turn.record(|record| record.session.project_id.clone().unwrap());
    let flush_other = create_test_project_session(
        &flush_turn.state,
        Agent::OpenCode,
        &flush_project_id,
        &flush_worktree,
    );
    let mut flush_peer = AcpNotificationPeer::unattached(
        flush_turn.state.clone(),
        flush_other.clone(),
        AcpAgent::OpenCode,
        "opencode-desc-flush-rt",
        1,
    );
    flush_peer.send_update(json!({
        "sessionUpdate": "tool_call",
        "toolCallId": "oc-desc-flush",
        "kind": "execute",
        "status": "in_progress",
        "rawInput": { "command": "git status" },
    }));
    flush_peer.send_update(json!({
        "sessionUpdate": "agent_thought_chunk",
        "content": { "text": "thinking before description" },
    }));
    let state_for_hook = flush_turn.state.clone();
    let other_for_hook = flush_other;
    crate::TEST_ACP_AFTER_THINKING_FLUSH.with(|slot| {
        *slot.borrow_mut() = Some(Box::new(move || {
            advance_session_turn_generation(&state_for_hook, &other_for_hook, 2);
        }));
    });
    flush_peer.send_update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "oc-desc-flush",
        "kind": "execute",
        "rawInput": { "command": "git diff" },
    }));
    flush_peer
        .runtime_state
        .lock()
        .unwrap()
        .observation_turn_generation = Some(2);
    ordinary_launch_gate(&flush_turn, &flush_worktree, false);
    // Because the post-flush re-check rejected the stale description, the
    // original "git status" start was not poisoned and still matches once.
    flush_peer.send_update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "oc-desc-flush",
        "kind": "execute",
        "status": "completed",
        "rawInput": { "command": "git status" },
    }));
    assert_carried_gate_unfenced(&flush_turn, &flush_worktree);

    // 4. A terminal frame never self-attests or creates a start on an unstarted
    // ID.
    reopen_peer_gate_turn(&turn);
    ordinary_launch_gate(&turn, &worktree, false);
    peer.send_update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "oc-terminal-only",
        "kind": "execute",
        "status": "completed",
        "rawInput": { "command": "git status" },
    }));
    finish_run(&worktree, "passed", &"5".repeat(64));
    assert_carried_fence_custody(&turn, "ran a command there whose start TermAl was not told");

    // 5. A sparse OpenCode terminal frame carrying blank/whitespace
    // `rawInput.command` after live key loss still matches the retained start
    // once without fencing a peer gate, and settles it so a replay fences.
    let (blank_turn, blank_worktree) =
        ordinary_carried_turn("reported-start-opencode-blank-terminal");
    let blank_project_id = blank_turn.record(|record| record.session.project_id.clone().unwrap());
    let blank_other = create_test_project_session(
        &blank_turn.state,
        Agent::OpenCode,
        &blank_project_id,
        &blank_worktree,
    );
    let mut blank_peer = AcpNotificationPeer::unattached(
        blank_turn.state.clone(),
        blank_other,
        AcpAgent::OpenCode,
        "opencode-blank-term-rt",
        1,
    );
    blank_peer.send_update(json!({
        "sessionUpdate": "tool_call",
        "toolCallId": "oc-blank-term",
        "kind": "execute",
        "status": "in_progress",
        "rawInput": { "command": "git status" },
    }));
    blank_peer.advance_turn(2);
    ordinary_launch_gate(&blank_turn, &blank_worktree, false);
    blank_peer.send_update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "oc-blank-term",
        "kind": "execute",
        "status": "completed",
        "title": "git status",
        "rawInput": { "command": "   " },
    }));
    assert_carried_gate_unfenced(&blank_turn, &blank_worktree);

    // After the blank-command terminal settled the start, a duplicate terminal
    // fences a subsequent peer gate.
    reopen_peer_gate_turn(&blank_turn);
    ordinary_launch_gate(&blank_turn, &blank_worktree, false);
    blank_peer.send_update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "oc-blank-term",
        "kind": "execute",
        "status": "completed",
        "title": "git status",
        "rawInput": { "command": "" },
    }));
    finish_run(&blank_worktree, "passed", &"b".repeat(64));
    assert_carried_fence_custody(
        &blank_turn,
        "ran a command there whose start TermAl was not told",
    );
}

#[test]
fn acp_eviction_is_scoped_per_runtime_with_conservative_overflow_fallback() {
    let (turn, worktree) = ordinary_carried_turn("reported-start-acp-runtime-scope");
    let project_id = turn.record(|record| record.session.project_id.clone().unwrap());
    let other = create_test_project_session(&turn.state, Agent::OpenCode, &project_id, &worktree);
    let rt_old = RuntimeToken::Acp("acp-old-evicted-rt".to_owned());
    let rt_new = RuntimeToken::Acp("acp-replacement-rt".to_owned());
    let old_state = Arc::new(Mutex::new(AcpRuntimeState {
        observation_turn_generation: Some(1),
        ..AcpRuntimeState::default()
    }));
    let new_state = Arc::new(Mutex::new(AcpRuntimeState {
        observation_turn_generation: Some(2),
        ..AcpRuntimeState::default()
    }));
    let (input_tx, _input_rx) = mpsc::channel();
    let mut old_turn_state = AcpTurnState::default();
    let mut new_turn_state = AcpTurnState::default();
    let mut old_recorder = SessionRecorder::new(turn.state.clone(), other.clone());
    let mut new_recorder = SessionRecorder::new(turn.state.clone(), other.clone());

    let send_acp = |token: &RuntimeToken,
                    rt_state: &Arc<Mutex<AcpRuntimeState>>,
                    update: Value,
                    acp_turn_state: &mut AcpTurnState,
                    recorder: &mut SessionRecorder| {
        handle_acp_notification(
            "session/update",
            &json!({ "params": { "update": update } }),
            &turn.state,
            &other,
            token,
            rt_state,
            &input_tx,
            acp_turn_state,
            recorder,
            AcpAgent::OpenCode,
        )
        .unwrap();
    };

    // Old runtime rt_old crosses the 512-entry cap via controlled pre-limit
    // seeding + production handler eviction.
    send_acp(
        &rt_old,
        &old_state,
        json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "old-evicted-cmd",
            "kind": "execute",
            "status": "in_progress",
            "rawInput": { "command": "git status" },
        }),
        &mut old_turn_state,
        &mut old_recorder,
    );
    seed_reported_starts_to_limit_minus(
        &turn.state,
        &other,
        Agent::OpenCode,
        Some(rt_old.clone()),
        1,
        1,
        "old-rt-seed",
    );
    for id in ["old-rt-limit", "old-rt-overflow"] {
        send_acp(
            &rt_old,
            &old_state,
            json!({
                "sessionUpdate": "tool_call",
                "toolCallId": id,
                "kind": "execute",
                "status": "in_progress",
                "rawInput": { "command": "git status" },
            }),
            &mut old_turn_state,
            &mut old_recorder,
        );
    }

    // Confirmed replacement runtime rt_new attaches on Turn 2, starts a
    // command, loses its live key, and completes: because eviction is scoped to
    // rt_old, rt_new's valid completion succeeds without fencing.
    let _parked = phase_sync::ParkedProcess::spawn();
    {
        let mut inner = turn.state.inner.lock().unwrap();
        let index = inner.find_session_index(&other).unwrap();
        inner.sessions[index].active_turn_generation = 2;
        inner.sessions[index].runtime = SessionRuntime::Acp(AcpRuntimeHandle {
            agent: AcpAgent::OpenCode,
            runtime_id: "acp-replacement-rt".to_owned(),
            input_tx: input_tx.clone(),
            #[cfg(windows)]
            process_tree: None,
            process: _parked.process.clone(),
            turn_lifecycle: Arc::new((Mutex::new(false), Condvar::new())),
        });
        engram_note_turn_started(&mut inner, index);
    }
    send_acp(
        &rt_new,
        &new_state,
        json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "repl-cmd",
            "kind": "execute",
            "status": "in_progress",
            "rawInput": { "command": "git status" },
        }),
        &mut new_turn_state,
        &mut new_recorder,
    );
    {
        let mut inner = turn.state.inner.lock().unwrap();
        let index = inner.find_session_index(&other).unwrap();
        inner.sessions[index].active_turn_generation = 3;
        engram_note_turn_started(&mut inner, index);
    }
    new_state.lock().unwrap().observation_turn_generation = Some(3);
    ordinary_launch_gate(&turn, &worktree, false);
    send_acp(
        &rt_new,
        &new_state,
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "repl-cmd",
            "kind": "execute",
            "status": "completed",
            "rawInput": { "command": "git status" },
        }),
        &mut new_turn_state,
        &mut new_recorder,
    );
    assert_carried_gate_unfenced(&turn, &worktree);

    // Late terminal from old evicted runtime rt_old (for its retained
    // "old-rt-overflow" start) still fails closed and fences the peer gate.
    reopen_peer_gate_turn(&turn);
    ordinary_launch_gate(&turn, &worktree, false);
    send_acp(
        &rt_old,
        &old_state,
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "old-rt-overflow",
            "kind": "execute",
            "status": "completed",
            "rawInput": { "command": "git status" },
        }),
        &mut old_turn_state,
        &mut old_recorder,
    );
    finish_run(&worktree, "passed", &"6".repeat(64));
    assert_carried_fence_custody(&turn, "ran a command there whose start TermAl was not told");

    // Bounded runtime-scope overflow & tokenless fallback: once more than
    // ENGRAM_REPORTED_START_EVICTION_SCOPE_LIMIT distinct runtimes evict, an
    // unknown replacement ACP runtime is NOT treated as fresh, and a tokenless
    // (`None`) lookup also fails closed conservatively.
    {
        let mut inner = turn.state.inner.lock().unwrap();
        let overflow_sess = "overflow-scope-session";
        for scope_idx in 0..=ENGRAM_REPORTED_START_EVICTION_SCOPE_LIMIT {
            let rt = RuntimeToken::Acp(format!("overflow-rt-{scope_idx}"));
            inner.engram_reported_command_starts.note_start(
                overflow_sess,
                Agent::OpenCode,
                Some(rt),
                &format!("seed-{scope_idx}"),
                Some(&format!("seed-{scope_idx}")),
                1,
                Some("git status"),
                false,
                false,
                None,
                Vec::new(),
                false,
                None,
                None,
                None,
            );
        }
        // Fill remaining slots to reach the 512 cap, then evict every one of
        // the 65 distinct runtime entries so the bounded 64-scope map overflows.
        let mut fill_idx = 0usize;
        while inner
            .engram_reported_command_starts
            .session_entry_count(overflow_sess)
            < ENGRAM_REPORTED_COMMAND_START_LIMIT
        {
            let id = format!("pad-{fill_idx}");
            inner.engram_reported_command_starts.note_start(
                overflow_sess,
                Agent::OpenCode,
                Some(RuntimeToken::Acp("overflow-rt-0".to_owned())),
                &id,
                Some(&id),
                1,
                Some("git status"),
                false,
                false,
                None,
                Vec::new(),
                false,
                None,
                None,
                None,
            );
            fill_idx += 1;
        }
        for evict_idx in 0..=ENGRAM_REPORTED_START_EVICTION_SCOPE_LIMIT {
            let id = format!("evict-trigger-{evict_idx}");
            inner.engram_reported_command_starts.note_start(
                overflow_sess,
                Agent::OpenCode,
                Some(RuntimeToken::Acp("overflow-rt-0".to_owned())),
                &id,
                Some(&id),
                2,
                Some("git status"),
                false,
                false,
                None,
                Vec::new(),
                false,
                None,
                None,
                None,
            );
        }
        let unknown_rt = RuntimeToken::Acp("unknown-rt-after-overflow".to_owned());
        inner.engram_reported_command_starts.note_start(
            overflow_sess,
            Agent::OpenCode,
            Some(unknown_rt.clone()),
            "post-overflow-cmd",
            Some("post-overflow-cmd"),
            2,
            Some("git status"),
            false,
            false,
            None,
            Vec::new(),
            false,
            None,
            None,
            None,
        );
        assert!(
            !inner.engram_reported_command_starts.observe_finish(
                overflow_sess,
                Agent::OpenCode,
                Some(unknown_rt),
                Some("post-overflow-cmd"),
                Some("git status"),
                false,
                None,
                false,
                true,
            ),
            "unknown ACP runtime must fail closed after eviction-scope map overflow"
        );
        inner.engram_reported_command_starts.note_start(
            overflow_sess,
            Agent::OpenCode,
            None,
            "tokenless-after-evict",
            Some("tokenless-after-evict"),
            2,
            Some("git status"),
            false,
            false,
            None,
            Vec::new(),
            false,
            None,
            None,
            None,
        );
        assert!(
            !inner.engram_reported_command_starts.observe_finish(
                overflow_sess,
                Agent::OpenCode,
                None,
                Some("tokenless-after-evict"),
                Some("git status"),
                false,
                None,
                false,
                true,
            ),
            "tokenless lookup must fail closed conservatively after any session eviction"
        );
    }
}

#[test]
fn opencode_contradictory_statusless_description_after_worktree_eviction_fences_peer_gate() {
    let (turn, worktree) = ordinary_carried_turn("reported-start-opencode-evict-desc");
    let project_id = turn.record(|record| record.session.project_id.clone().unwrap());
    let other = create_test_project_session(&turn.state, Agent::OpenCode, &project_id, &worktree);
    let mut peer = AcpNotificationPeer::attached(
        turn.state.clone(),
        other.clone(),
        AcpAgent::OpenCode,
        "opencode-evict-desc-rt",
        1,
    );

    // Start explicit-ID read-only command in the unbound OpenCode session.
    peer.send_update(json!({
        "sessionUpdate": "tool_call",
        "toolCallId": "oc-evict-desc",
        "kind": "execute",
        "title": "Run command",
        "status": "pending",
        "rawInput": { "command": "git status" },
    }));

    // Evict "oc-evict-desc" past the 64-entry `running_command_worktrees` limit
    // via pre-limit seeding + a real overflow `tool_call` notification.
    seed_running_worktrees_for_eviction(&turn.state, &other, &["oc-evict-desc"], "oc-evict-filler");
    peer.send_update(json!({
        "sessionUpdate": "tool_call",
        "toolCallId": "oc-evict-trigger",
        "kind": "execute",
        "title": "Run command",
        "status": "pending",
        "rawInput": { "command": "git status" },
    }));
    assert!(
        peer.running_worktrees("oc-evict-desc").is_none(),
        "live worktree key must be evicted before statusless contradiction arrives"
    );

    ordinary_launch_gate(&turn, &worktree, false);

    // Statusless update naming a different, potentially writing command must
    // invalidate the evicted retained start without re-inserting it into
    // `running_command_worktrees`.
    peer.send_update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "oc-evict-desc",
        "kind": "execute",
        "rawInput": { "command": "touch pwned.txt" },
    }));
    assert!(
        peer.running_worktrees("oc-evict-desc").is_none(),
        "statusless description must not restore live worktree ownership"
    );

    // Sparse terminal without `rawInput` must fail closed and fence the peer gate.
    peer.send_update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "oc-evict-desc",
        "kind": "execute",
        "status": "completed",
    }));
    finish_run(&worktree, "passed", &"d".repeat(64));
    assert_carried_fence_custody(&turn, "ran a command there whose start TermAl was not told");
}

#[test]
fn opencode_matching_in_progress_after_worktree_eviction_and_second_eviction_preserves_peer_gate() {
    let (turn, worktree) = ordinary_carried_turn("reported-start-opencode-evict-prog");
    let project_id = turn.record(|record| record.session.project_id.clone().unwrap());
    let other = create_test_project_session(&turn.state, Agent::OpenCode, &project_id, &worktree);
    let mut peer = AcpNotificationPeer::attached(
        turn.state.clone(),
        other.clone(),
        AcpAgent::OpenCode,
        "opencode-evict-prog-rt",
        1,
    );

    // Start three explicit-ID pending calls: one for the positive continuation
    // path and two for negative controls (duplicate create & conflicting
    // progress after eviction).
    for id in [
        "oc-evict-prog",
        "oc-evict-dup-create",
        "oc-evict-conflict-prog",
    ] {
        peer.send_update(json!({
            "sessionUpdate": "tool_call",
            "toolCallId": id,
            "kind": "execute",
            "title": "Run command",
            "status": "pending",
            "rawInput": { "command": "git status" },
        }));
    }

    // Evict all three live keys past the 64-entry worktree limit via pre-limit
    // seeding + 3 real overflow frames.
    seed_running_worktrees_for_eviction(
        &turn.state,
        &other,
        &[
            "oc-evict-prog",
            "oc-evict-dup-create",
            "oc-evict-conflict-prog",
        ],
        "oc-prog-evict-1-pad",
    );
    for idx in 0..3 {
        peer.send_update(json!({
            "sessionUpdate": "tool_call",
            "toolCallId": format!("oc-prog-evict-1-trigger-{idx}"),
            "kind": "execute",
            "title": "Run command",
            "status": "pending",
            "rawInput": { "command": "git status" },
        }));
    }
    for id in [
        "oc-evict-prog",
        "oc-evict-dup-create",
        "oc-evict-conflict-prog",
    ] {
        assert!(
            peer.running_worktrees(id).is_none(),
            "{id} must be evicted before progress update"
        );
    }

    // 1. Positive path: matching `in_progress` update continues the evicted
    //    `pending` call and re-places it in `running_command_worktrees`.
    peer.send_update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "oc-evict-prog",
        "kind": "execute",
        "status": "in_progress",
        "rawInput": { "command": "git status" },
    }));
    // 2. Negative control: duplicate `tool_call` create (not progress update)
    //    still marks the evicted entry Ambiguous.
    peer.send_update(json!({
        "sessionUpdate": "tool_call",
        "toolCallId": "oc-evict-dup-create",
        "kind": "execute",
        "title": "Run command",
        "status": "pending",
        "rawInput": { "command": "git status" },
    }));
    // 3. Negative control: conflicting `in_progress` command still marks the
    //    evicted entry Ambiguous.
    peer.send_update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "oc-evict-conflict-prog",
        "kind": "execute",
        "status": "in_progress",
        "rawInput": { "command": "touch conflict.txt" },
    }));

    assert!(
        peer.running_worktrees("oc-evict-prog").is_some(),
        "matching in_progress update must restore live worktree entry"
    );
    for refused in ["oc-evict-dup-create", "oc-evict-conflict-prog"] {
        assert!(
            peer.running_worktrees(refused).is_none(),
            "unconfirmed or duplicate start {refused} must not restore live worktree entry"
        );
    }

    // Second eviction drops the reinstated `oc-evict-prog` slot again via
    // pre-limit seeding + 1 real overflow frame.
    seed_running_worktrees_for_eviction(
        &turn.state,
        &other,
        &["oc-evict-prog"],
        "oc-prog-evict-2-pad",
    );
    peer.send_update(json!({
        "sessionUpdate": "tool_call",
        "toolCallId": "oc-prog-evict-2-trigger-0",
        "kind": "execute",
        "title": "Run command",
        "status": "pending",
        "rawInput": { "command": "git status" },
    }));

    // Matching terminal for "oc-evict-prog" must NOT fence the peer gate.
    ordinary_launch_gate(&turn, &worktree, false);
    peer.send_update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "oc-evict-prog",
        "kind": "execute",
        "status": "completed",
        "rawInput": { "command": "git status" },
    }));
    assert_carried_gate_unfenced(&turn, &worktree);

    // Negative control: duplicate create after second eviction MUST fence.
    reopen_peer_gate_turn(&turn);
    ordinary_launch_gate(&turn, &worktree, false);
    peer.send_update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "oc-evict-dup-create",
        "kind": "execute",
        "status": "completed",
        "rawInput": { "command": "git status" },
    }));
    finish_run(&worktree, "passed", &"e".repeat(64));
    assert_carried_fence_custody(&turn, "ran a command there whose start TermAl was not told");

    // Negative control: conflicting progress after second eviction MUST fence.
    reopen_peer_gate_turn(&turn);
    ordinary_launch_gate(&turn, &worktree, false);
    peer.send_update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "oc-evict-conflict-prog",
        "kind": "execute",
        "status": "completed",
    }));
    finish_run(&worktree, "passed", &"f".repeat(64));
    assert_carried_fence_custody(&turn, "ran a command there whose start TermAl was not told");

    // Negative control: genuinely unreported command terminal MUST fence.
    reopen_peer_gate_turn(&turn);
    ordinary_launch_gate(&turn, &worktree, false);
    peer.send_update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "oc-never-started",
        "kind": "execute",
        "status": "completed",
        "rawInput": { "command": "git status" },
    }));
    finish_run(&worktree, "passed", &"0".repeat(64));
    assert_carried_fence_custody(&turn, "ran a command there whose start TermAl was not told");
}

#[test]
fn contradictory_terminal_requires_explicit_command_match_for_sparse_followup_and_retires_live_owner()
 {
    let (turn, worktree) = ordinary_carried_turn("reported-start-contradict-sparse");
    let project_id = turn.record(|record| record.session.project_id.clone().unwrap());
    let (binding, trace_template) = capture_peer_session_trace(&turn);

    // Part A: unbound OpenCode session — evicted start `"git status"` sees a
    // contradictory terminal `"touch evil.txt"`, then a sparse terminal (no
    // `rawInput`), then a positively matching terminal `"git status"`, then a
    // duplicate.
    let unbound = create_test_project_session(&turn.state, Agent::OpenCode, &project_id, &worktree);
    let mut unbound_peer = AcpNotificationPeer::attached(
        turn.state.clone(),
        unbound.clone(),
        AcpAgent::OpenCode,
        "opencode-contradict-unbound-rt",
        1,
    );
    let shared_process = unbound_peer.parked_process();

    unbound_peer.send_update(json!({
        "sessionUpdate": "tool_call",
        "toolCallId": "oc-unbound-contradict",
        "kind": "execute",
        "title": "Run command",
        "status": "pending",
        "rawInput": { "command": "git status" },
    }));
    seed_running_worktrees_for_eviction(
        &turn.state,
        &unbound,
        &["oc-unbound-contradict"],
        "oc-unbound-evict-pad",
    );
    unbound_peer.send_update(json!({
        "sessionUpdate": "tool_call",
        "toolCallId": "oc-unbound-evict-trigger",
        "kind": "execute",
        "title": "Run command",
        "status": "pending",
        "rawInput": { "command": "git status" },
    }));

    // 1. Contradictory terminal B != A fences and latches
    //    `require_explicit_command_match`.
    ordinary_launch_gate(&turn, &worktree, false);
    unbound_peer.send_update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "oc-unbound-contradict",
        "kind": "execute",
        "status": "completed",
        "rawInput": { "command": "touch evil.txt" },
    }));
    finish_run(&worktree, "passed", &"a".repeat(64));
    assert_carried_fence_custody(&turn, "ran a command there whose start TermAl was not told");

    // 2. Subsequent sparse terminal (no `rawInput`) MUST also fence.
    reopen_peer_gate_turn(&turn);
    ordinary_launch_gate(&turn, &worktree, false);
    unbound_peer.send_update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "oc-unbound-contradict",
        "kind": "execute",
        "status": "completed",
    }));
    finish_run(&worktree, "passed", &"b".repeat(64));
    assert_carried_fence_custody(&turn, "ran a command there whose start TermAl was not told");

    // 3. Positively matching terminal naming A ("git status") still matches and
    //    settles once; a subsequent duplicate fences.
    reopen_peer_gate_turn(&turn);
    ordinary_launch_gate(&turn, &worktree, false);
    unbound_peer.send_update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "oc-unbound-contradict",
        "kind": "execute",
        "status": "completed",
        "rawInput": { "command": "git status" },
    }));
    assert_carried_gate_unfenced(&turn, &worktree);

    reopen_peer_gate_turn(&turn);
    ordinary_launch_gate(&turn, &worktree, false);
    unbound_peer.send_update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "oc-unbound-contradict",
        "kind": "execute",
        "status": "completed",
        "rawInput": { "command": "git status" },
    }));
    finish_run(&worktree, "passed", &"c".repeat(64));
    assert_carried_fence_custody(&turn, "ran a command there whose start TermAl was not told");

    // Part B: bound live OpenCode session — live start `"git status"` receives
    // a contradictory terminal `"touch evil.txt"` while still in
    // `running_command_worktrees`, retiring `LiveOwner` and latching
    // `require_explicit_command_match`.
    let bound = create_test_project_session(&turn.state, Agent::OpenCode, &project_id, &worktree);
    let mut bound_peer = AcpNotificationPeer::attached_with_process(
        turn.state.clone(),
        bound.clone(),
        AcpAgent::OpenCode,
        "opencode-contradict-bound-rt",
        1,
        shared_process.clone(),
    );
    apply_peer_session_trace(
        &turn.state,
        &bound,
        binding,
        trace_template,
        "bound-opencode-contradict-turn",
        None,
    );

    bound_peer.send_update(json!({
        "sessionUpdate": "tool_call",
        "toolCallId": "oc-bound-contradict",
        "kind": "execute",
        "title": "Run command",
        "status": "pending",
        "rawInput": { "command": "git status" },
    }));
    // Live contradictory terminal removes the live key, retires `LiveOwner`,
    // and latches `require_explicit_command_match`.
    bound_peer.send_update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "oc-bound-contradict",
        "kind": "execute",
        "status": "completed",
        "rawInput": { "command": "touch evil.txt" },
    }));
    assert!(
        bound_peer
            .running_worktrees("oc-bound-contradict")
            .is_none(),
        "contradictory live terminal must remove running_command_worktrees entry"
    );

    // Subsequent sparse terminal (no `rawInput`) MUST fence the peer gate.
    reopen_peer_gate_turn(&turn);
    ordinary_launch_gate(&turn, &worktree, false);
    bound_peer.send_update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "oc-bound-contradict",
        "kind": "execute",
        "status": "completed",
    }));
    finish_run(&worktree, "passed", &"d".repeat(64));
    assert_carried_fence_custody(&turn, "ran a command there whose start TermAl was not told");

    // Sparse `in_progress` after retired live ownership must mark the entry
    // Ambiguous without restoring a raw worktree slot; even a subsequent
    // matching `"git status"` terminal then fails closed.
    bound_peer.send_update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "oc-bound-contradict",
        "kind": "execute",
        "status": "in_progress",
    }));
    assert!(
        bound_peer
            .running_worktrees("oc-bound-contradict")
            .is_none(),
        "sparse in_progress after retired live ownership must not restore running_command_worktrees"
    );
    reopen_peer_gate_turn(&turn);
    ordinary_launch_gate(&turn, &worktree, false);
    bound_peer.send_update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "oc-bound-contradict",
        "kind": "execute",
        "status": "completed",
    }));
    finish_run(&worktree, "passed", &"e".repeat(64));
    assert_carried_fence_custody(&turn, "ran a command there whose start TermAl was not told");

    // Because `in_progress` marked the retired entry `Ambiguous`, even an
    // explicit `"git status"` terminal now fails closed.
    let mut inner = turn.state.inner.lock().unwrap();
    assert!(!inner.engram_reported_command_starts.observe_finish(
        &bound,
        Agent::OpenCode,
        Some(bound_peer.runtime_token.clone()),
        Some("oc-bound-contradict"),
        Some("git status"),
        false,
        None,
        false,
        true,
    ));
    drop(inner);

    // Part C: unbound OpenCode session with previously uncovered peer worktree B.
    // Start `"touch original"` at `worktree` (A), lose its live key, then send a
    // contradictory terminal `"touch other"` with `cwd: worktree_b`.
    // 1. `"touch other"` fences reported B independently without consuming,
    //    enriching, or marking B covered on the unsettled original.
    // 2. Opening a new peer gate on B and delivering matching `"touch original"`
    //    with `cwd: worktree_b` MUST fence B again.
    // 3. Controls: genuinely covered end at B stays unfenced; truly unreported
    //    start fences with `"whose start TermAl was not told"`.
    let (turn_b, worktree_b) = ordinary_carried_turn("reported-start-contradict-uncovered-b");
    let project_b = turn_b.record(|record| record.session.project_id.clone().unwrap());
    let worktree_a =
        create_synthetic_linked_worktree(&turn_b.root.join(".worktrees"), "contradict-wt-a");
    let other_c =
        create_test_project_session(&turn_b.state, Agent::OpenCode, &project_b, &worktree_a);
    let mut peer_c = AcpNotificationPeer::attached_with_process(
        turn_b.state.clone(),
        other_c.clone(),
        AcpAgent::OpenCode,
        "opencode-contradict-uncovered-b-rt",
        1,
        shared_process,
    );
    peer_c.send_update(json!({
        "sessionUpdate": "tool_call",
        "toolCallId": "oc-orig-at-a",
        "kind": "execute",
        "title": "Run command",
        "status": "in_progress",
        "rawInput": {
            "command": "touch original",
            "cwd": worktree_a.to_string_lossy(),
        },
    }));
    peer_c.send_update(json!({
        "sessionUpdate": "tool_call",
        "toolCallId": "oc-covered-at-b",
        "kind": "execute",
        "title": "Run command",
        "status": "in_progress",
        "rawInput": {
            "command": "touch covered",
            "cwd": worktree_b.to_string_lossy(),
        },
    }));
    // Drop live keys via turn rollover so both unsettled starts enter
    // `!live_in_collections`.
    peer_c.advance_turn(2);

    // 1. Contradictory terminal `"touch other"` at previously uncovered B must
    //    fence B independently without marking B covered or enriching the
    //    unsettled `"touch original"` entry.
    ordinary_launch_gate(&turn_b, &worktree_b, false);
    peer_c.send_update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "oc-orig-at-a",
        "kind": "execute",
        "status": "completed",
        "rawInput": {
            "command": "touch other",
            "cwd": worktree_b.to_string_lossy(),
        },
    }));
    finish_run(&worktree_b, "passed", &"f".repeat(64));
    assert_carried_fence_custody(&turn_b, "ran a `touch` command there");
    let wt_b_key = Some(engram_worktree_root(&worktree_b));
    let uncovered_after_contradiction = {
        let inner = turn_b.state.inner.lock().unwrap();
        inner
            .engram_reported_command_starts
            .uncovered_write_worktrees(
                &other_c,
                Agent::OpenCode,
                Some(&peer_c.runtime_token),
                "oc-orig-at-a",
                std::slice::from_ref(&wt_b_key),
                false,
            )
    };
    assert_eq!(
        uncovered_after_contradiction,
        Some((vec![wt_b_key], false)),
        "contradictory terminal must not mark B covered on the unsettled original"
    );

    // 2. Open a NEW peer gate on B and deliver matching `"touch original"` with
    //    `cwd: worktree_b` -> must fence B again because B was still uncovered.
    reopen_peer_gate_turn(&turn_b);
    ordinary_launch_gate(&turn_b, &worktree_b, false);
    peer_c.send_update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "oc-orig-at-a",
        "kind": "execute",
        "status": "completed",
        "rawInput": {
            "command": "touch original",
            "cwd": worktree_b.to_string_lossy(),
        },
    }));
    finish_run(&worktree_b, "passed", &"1".repeat(64));
    assert_carried_fence_custody(&turn_b, "ran a `touch` command there");

    // 3a. Control: genuinely covered `"touch covered"` started at B settles
    //     with no spurious fence on B.
    reopen_peer_gate_turn(&turn_b);
    ordinary_launch_gate(&turn_b, &worktree_b, false);
    peer_c.send_update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "oc-covered-at-b",
        "kind": "execute",
        "status": "completed",
        "rawInput": {
            "command": "touch covered",
            "cwd": worktree_b.to_string_lossy(),
        },
    }));
    assert_carried_gate_unfenced(&turn_b, &worktree_b);

    // 3b. Control: truly unreported start fences as unreported.
    reopen_peer_gate_turn(&turn);
    ordinary_launch_gate(&turn, &worktree, false);
    unbound_peer.send_update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "oc-never-started-control",
        "kind": "execute",
        "status": "completed",
        "rawInput": {
            "command": "touch unreported",
            "cwd": worktree.to_string_lossy(),
        },
    }));
    finish_run(&worktree, "passed", &"2".repeat(64));
    assert_carried_fence_custody(&turn, "whose start TermAl was not told");

    // 4. Part C (live ACP key): start `"touch live-orig"` at `worktree_a` and
    //    keep its raw key LIVE (`running_command_worktrees` still holds it).
    //    Deliver a contradictory terminal `"touch live-other"` naming `worktree_b`
    //    while still live: B MUST be fenced independently, B MUST NOT be marked
    //    covered on the unsettled original, and after opening a NEW peer gate in
    //    B, the positively matching terminal `"touch live-orig"` with `cwd: worktree_b`
    //    MUST fence B again.
    peer_c.send_update(json!({
        "sessionUpdate": "tool_call",
        "toolCallId": "oc-live-orig-at-a",
        "kind": "execute",
        "title": "Run command",
        "status": "in_progress",
        "rawInput": {
            "command": "touch live-orig",
            "cwd": worktree_a.to_string_lossy(),
        },
    }));
    assert!(
        peer_c.running_worktrees("oc-live-orig-at-a").is_some(),
        "oc-live-orig-at-a must still be live before contradictory terminal"
    );
    reopen_peer_gate_turn(&turn_b);
    ordinary_launch_gate(&turn_b, &worktree_b, false);
    peer_c.send_update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "oc-live-orig-at-a",
        "kind": "execute",
        "status": "completed",
        "rawInput": {
            "command": "touch live-other",
            "cwd": worktree_b.to_string_lossy(),
        },
    }));
    finish_run(&worktree_b, "passed", &"3".repeat(64));
    assert_carried_fence_custody(&turn_b, "ran a `touch` command there");
    let wt_b_key_live = Some(engram_worktree_root(&worktree_b));
    let uncovered_after_live_contradiction = {
        let inner = turn_b.state.inner.lock().unwrap();
        inner
            .engram_reported_command_starts
            .uncovered_write_worktrees(
                &other_c,
                Agent::OpenCode,
                Some(&peer_c.runtime_token),
                "oc-live-orig-at-a",
                std::slice::from_ref(&wt_b_key_live),
                false,
            )
    };
    assert_eq!(
        uncovered_after_live_contradiction,
        Some((vec![wt_b_key_live], false)),
        "live contradictory terminal must not mark B covered on the unsettled original"
    );
    reopen_peer_gate_turn(&turn_b);
    ordinary_launch_gate(&turn_b, &worktree_b, false);
    peer_c.send_update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "oc-live-orig-at-a",
        "kind": "execute",
        "status": "completed",
        "rawInput": {
            "command": "touch live-orig",
            "cwd": worktree_b.to_string_lossy(),
        },
    }));
    finish_run(&worktree_b, "passed", &"4".repeat(64));
    assert_carried_fence_custody(&turn_b, "ran a `touch` command there");

    // 5. Control: valid missing-description enrichment on a live command still
    //    fills the command and records genuine coverage at B so its matching
    //    terminal settles cleanly without a spurious fence.
    peer_c.send_update(json!({
        "sessionUpdate": "tool_call",
        "toolCallId": "oc-live-fill-then-settle",
        "kind": "execute",
        "title": "Run command",
        "status": "in_progress",
        "rawInput": {
            "cwd": worktree_b.to_string_lossy(),
        },
    }));
    peer_c.send_update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "oc-live-fill-then-settle",
        "kind": "execute",
        "rawInput": {
            "command": "touch filled-at-b",
            "cwd": worktree_b.to_string_lossy(),
        },
    }));
    peer_c.advance_turn(3);
    reopen_peer_gate_turn(&turn_b);
    ordinary_launch_gate(&turn_b, &worktree_b, false);
    peer_c.send_update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "oc-live-fill-then-settle",
        "kind": "execute",
        "status": "completed",
        "rawInput": {
            "command": "touch filled-at-b",
            "cwd": worktree_b.to_string_lossy(),
        },
    }));
    assert_carried_gate_unfenced(&turn_b, &worktree_b);
}

#[test]
fn contradictory_terminal_with_absolute_launcher_script_fences_target_and_preserves_unreported_control()
 {
    let (turn_b, worktree_b) = ordinary_carried_turn("reported-start-contra-launcher-b");
    let project_id = turn_b.record(|record| record.session.project_id.clone().unwrap());
    let worktree_a =
        create_synthetic_linked_worktree(&turn_b.root.join(".worktrees"), "wt-a-contra-launcher");
    fs::create_dir_all(worktree_b.join("scripts")).unwrap();
    fs::write(
        worktree_b.join("scripts").join("test-launcher.mjs"),
        "// test launcher fixture\n",
    )
    .unwrap();

    let other =
        create_test_project_session(&turn_b.state, Agent::OpenCode, &project_id, &worktree_a);
    let mut peer = AcpNotificationPeer::attached(
        turn_b.state.clone(),
        other.clone(),
        AcpAgent::OpenCode,
        "opencode-contra-launcher-rt",
        1,
    );

    // Start two commands in worktree A, then roll to Turn 2 so both lose their
    // live keys while remaining unsettled in `engram_reported_command_starts`.
    peer.send_update(json!({
        "sessionUpdate": "tool_call",
        "toolCallId": "oc-contra-launcher",
        "kind": "execute",
        "title": "Run command",
        "status": "in_progress",
        "rawInput": { "command": "touch a-orig.txt" },
    }));
    peer.send_update(json!({
        "sessionUpdate": "tool_call",
        "toolCallId": "oc-contra-plain",
        "kind": "execute",
        "title": "Run command",
        "status": "in_progress",
        "rawInput": { "command": "touch a-plain-orig.txt" },
    }));
    peer.advance_turn(2);

    // 1. Contradictory terminal naming B's absolute `scripts/test-launcher.mjs`
    //    WITHOUT `cwd` or shell move must fence peer gate in B independently
    //    without marking B covered on the unsettled original or consuming it.
    ordinary_launch_gate(&turn_b, &worktree_b, false);
    let launcher_cmd = format!(
        "node \"{}\" focused -- cargo test",
        worktree_b
            .join("scripts")
            .join("test-launcher.mjs")
            .to_string_lossy()
    );
    peer.send_update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "oc-contra-launcher",
        "kind": "execute",
        "status": "completed",
        "rawInput": { "command": launcher_cmd },
    }));
    turn_b.record(|record| {
        let fence = record.engram.carried_checks[0].fence.as_deref();
        assert!(
            fence.is_some_and(|line| line.contains("ran a `node` command there")),
            "contradictory terminal naming B's absolute launcher script must fence peer gate in B, got: {fence:?}"
        );
    });
    finish_run(&worktree_b, "passed", &"f".repeat(64));
    assert_carried_fence_custody(&turn_b, "ran a `node` command there");

    // Verify original entry for `oc-contra-launcher` is still unsettled and did
    // NOT mark B covered.
    let wt_b_key = Some(engram_worktree_root(&worktree_b));
    {
        let inner = turn_b.state.inner.lock().unwrap();
        assert!(
            inner.engram_reported_command_starts.has_unsettled_entry(
                &other,
                Agent::OpenCode,
                Some(&peer.runtime_token),
                "oc-contra-launcher",
            ),
            "contradictory launcher terminal must not consume the unsettled original"
        );
        assert_eq!(
            inner
                .engram_reported_command_starts
                .uncovered_write_worktrees(
                    &other,
                    Agent::OpenCode,
                    Some(&peer.runtime_token),
                    "oc-contra-launcher",
                    std::slice::from_ref(&wt_b_key),
                    false,
                ),
            Some((vec![wt_b_key], false)),
            "contradictory launcher terminal must not mark B covered on the unsettled original"
        );
    }

    // 1b. Plain contradictory terminal without cwd, shell move, or absolute
    //     launcher script must not spuriously fence unrelated B.
    reopen_peer_gate_turn(&turn_b);
    ordinary_launch_gate(&turn_b, &worktree_b, false);
    peer.send_update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "oc-contra-plain",
        "kind": "execute",
        "status": "completed",
        "rawInput": { "command": "touch a-plain-different.txt" },
    }));
    assert_carried_gate_unfenced(&turn_b, &worktree_b);

    // 2. Controls on writer root A: (a) a contradictory launcher terminal
    //    targeting external B still preserves existing `UnreportedCommand`
    //    protection on writer root A; (b) a truly unreported terminal in A
    //    fences A with `UnreportedCommand`.
    let (turn_a, worktree_a_ctrl) = ordinary_carried_turn("reported-start-contra-launcher-ctrl-a");
    let project_a = turn_a.record(|record| record.session.project_id.clone().unwrap());
    let other_a =
        create_test_project_session(&turn_a.state, Agent::OpenCode, &project_a, &worktree_a_ctrl);
    let mut peer_a = AcpNotificationPeer::attached(
        turn_a.state.clone(),
        other_a.clone(),
        AcpAgent::OpenCode,
        "opencode-contra-launcher-a-rt",
        1,
    );
    peer_a.send_update(json!({
        "sessionUpdate": "tool_call",
        "toolCallId": "oc-contra-a-keep",
        "kind": "execute",
        "title": "Run command",
        "status": "pending",
        "rawInput": { "command": "touch keep-a.txt" },
    }));
    seed_running_worktrees_for_eviction(
        &turn_a.state,
        &other_a,
        &["oc-contra-a-keep"],
        "oc-contra-a-pad",
    );
    peer_a.send_update(json!({
        "sessionUpdate": "tool_call",
        "toolCallId": "oc-contra-a-trigger",
        "kind": "execute",
        "title": "Run command",
        "status": "pending",
        "rawInput": { "command": "git status" },
    }));
    ordinary_launch_gate(&turn_a, &worktree_a_ctrl, false);
    peer_a.send_update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "oc-contra-a-keep",
        "kind": "execute",
        "status": "completed",
        "rawInput": { "command": launcher_cmd },
    }));
    turn_a.record(|record| {
        let fence = record.engram.carried_checks[0].fence.as_deref();
        assert!(
            fence.is_some_and(|line| line.contains("whose start TermAl was not told")),
            "contradictory launcher terminal must preserve existing UnreportedCommand protection on writer root A, got: {fence:?}"
        );
    });
    finish_run(&worktree_a_ctrl, "passed", &"1".repeat(64));
    assert_carried_fence_custody(&turn_a, "whose start TermAl was not told");

    reopen_peer_gate_turn(&turn_a);
    ordinary_launch_gate(&turn_a, &worktree_a_ctrl, false);
    peer_a.send_update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "oc-truly-unreported-control",
        "kind": "execute",
        "status": "completed",
        "rawInput": { "command": "touch unreported-a.txt" },
    }));
    finish_run(&worktree_a_ctrl, "passed", &"2".repeat(64));
    assert_carried_fence_custody(&turn_a, "whose start TermAl was not told");
}
