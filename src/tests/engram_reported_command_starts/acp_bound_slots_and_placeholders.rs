// Bound-session ACP slot reinstatement/refusal, live-slot conflicts,
// Kimi pending placeholders, and Gemini shell-move pending-dir preservation.
use super::*;

fn attach_peer_carried_gate(turn: &EOCheckedTurn, peer_session_id: &str, target_worktree: &FsPath) {
    let mut inner = turn.state.inner.lock().unwrap();
    let source_index = inner.find_session_index(&turn.session_id).unwrap();
    let mut gate = inner.sessions[source_index].engram.carried_checks[0].clone();
    gate.check.target.root = PathBuf::from(engram_worktree_root(target_worktree));
    let peer_index = inner.find_session_index(peer_session_id).unwrap();
    inner.sessions[peer_index].engram.carried_checks.push(gate);
}

#[test]
fn bound_opencode_cwd_only_and_terminal_worktree_reinstatement_preserve_ownership_and_settlement() {
    let (turn, worktree) = ordinary_carried_turn("reported-start-opencode-bound-reinst");
    let project_id = turn.record(|record| record.session.project_id.clone().unwrap());
    let other = create_test_project_session(&turn.state, Agent::OpenCode, &project_id, &worktree);
    let mut peer = AcpNotificationPeer::attached(
        turn.state.clone(),
        other.clone(),
        AcpAgent::OpenCode,
        "opencode-bound-reinst-rt",
        1,
    );
    bind_peer_session_trace(&turn, &other, "bound-opencode-reinst-turn", None);

    // Start two explicit-ID pending calls in the bound OpenCode session so both
    // occupy `running_command_keys` and `running_command_worktrees`.
    for id in ["oc-bound-cwd", "oc-bound-term"] {
        peer.send_update(json!({
            "sessionUpdate": "tool_call",
            "toolCallId": id,
            "kind": "execute",
            "title": "Run command",
            "status": "pending",
            "rawInput": { "command": "git status" },
        }));
    }

    // Evict both live keys past the 64-entry `running_command_worktrees` cap
    // while `running_command_keys` retains both bound calls.
    seed_running_worktrees_for_eviction(
        &turn.state,
        &other,
        &["oc-bound-cwd", "oc-bound-term"],
        "oc-bound-evict-1-pad",
    );
    for idx in 0..2 {
        peer.send_update(json!({
            "sessionUpdate": "tool_call",
            "toolCallId": format!("oc-bound-evict-1-trigger-{idx}"),
            "kind": "execute",
            "title": "Run command",
            "status": "pending",
            "rawInput": { "command": "git status" },
        }));
    }
    {
        let inner = turn.state.inner.lock().unwrap();
        let index = inner.find_session_index(&other).unwrap();
        for id in ["oc-bound-cwd", "oc-bound-term"] {
            assert!(
                inner.sessions[index]
                    .engram
                    .running_command_keys
                    .contains_key(id),
                "bound session must retain {id} in running_command_keys"
            );
            assert!(
                !inner.sessions[index]
                    .engram
                    .running_command_worktrees
                    .iter()
                    .any(|(key, _)| key == id),
                "{id} must be evicted from running_command_worktrees"
            );
        }
    }

    // Sequence 1: statusless `cwd`-only update re-inserts "oc-bound-cwd" into
    // `running_command_worktrees` while preserving its `LiveOwner` ownership so
    // a subsequent matching `in_progress` update stays valid across a second
    // eviction and does not falsely fence a peer carried gate.
    peer.send_update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "oc-bound-cwd",
        "kind": "execute",
        "rawInput": { "cwd": worktree.to_string_lossy() },
    }));
    assert!(
        peer.running_worktrees("oc-bound-cwd").is_some(),
        "cwd-only update on bound key must re-insert running_command_worktrees"
    );
    peer.send_update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "oc-bound-cwd",
        "kind": "execute",
        "status": "in_progress",
        "rawInput": { "command": "git status" },
    }));
    seed_running_worktrees_for_eviction(
        &turn.state,
        &other,
        &["oc-bound-cwd"],
        "oc-bound-evict-2-pad",
    );
    peer.send_update(json!({
        "sessionUpdate": "tool_call",
        "toolCallId": "oc-bound-evict-2-trigger",
        "kind": "execute",
        "title": "Run command",
        "status": "pending",
        "rawInput": { "command": "git status" },
    }));
    // Deliver the matching sparse terminal after the second worktree eviction:
    // if the earlier cwd-only update had cleared `LiveOwner`, the `in_progress`
    // update would have marked the entry `Ambiguous`, causing this completion
    // to fence the peer gate as `UnreportedCommand`.
    ordinary_launch_gate(&turn, &worktree, false);
    peer.send_update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "oc-bound-cwd",
        "kind": "execute",
        "status": "completed",
    }));
    assert_carried_gate_unfenced(&turn, &worktree);

    // Sequence 2: matching terminal carrying `rawInput.command` for the
    // still-evicted bound call "oc-bound-term" runs ACP's terminal description
    // (which passes `explicit_id: None`) and then completes it; the terminal
    // must reinstate live ownership only for the verified pre-existing start
    // and settle it so a subsequent duplicate sparse terminal fences the peer
    // carried gate.
    peer.send_update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "oc-bound-term",
        "kind": "execute",
        "status": "completed",
        "rawInput": { "command": "git status" },
    }));
    {
        let inner = turn.state.inner.lock().unwrap();
        let index = inner.find_session_index(&other).unwrap();
        assert!(
            !inner.sessions[index]
                .engram
                .running_command_keys
                .contains_key("oc-bound-term"),
            "completed bound call must be cleaned from running_command_keys"
        );
        assert!(
            !inner.sessions[index]
                .engram
                .running_command_worktrees
                .iter()
                .any(|(key, _)| key == "oc-bound-term"),
            "completed bound call must be cleaned from running_command_worktrees"
        );
    }

    reopen_peer_gate_turn(&turn);
    ordinary_launch_gate(&turn, &worktree, false);
    peer.send_update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "oc-bound-term",
        "kind": "execute",
        "status": "completed",
    }));
    finish_run(&worktree, "passed", &"1".repeat(64));
    assert_carried_fence_custody(&turn, "ran a command there whose start TermAl was not told");
}

#[test]
fn bound_opencode_ambiguous_evicted_cwd_only_terminal_fences_writer_root_a() {
    let (turn_a, worktree_a) = ordinary_carried_turn("reported-start-bound-ambig-term-a");
    let project_id = turn_a.record(|record| record.session.project_id.clone().unwrap());
    let worktree_b =
        create_synthetic_linked_worktree(&turn_a.root.join(".worktrees"), "wt-b-ambig-term");
    let other =
        create_test_project_session(&turn_a.state, Agent::OpenCode, &project_id, &worktree_a);
    let mut peer = AcpNotificationPeer::attached(
        turn_a.state.clone(),
        other.clone(),
        AcpAgent::OpenCode,
        "opencode-bound-ambig-term-rt",
        1,
    );
    bind_peer_session_trace(
        &turn_a,
        &other,
        "bound-opencode-ambig-term-turn",
        Some(&worktree_a),
    );

    // Start call in A, evict its worktree slot while bound key stays in
    // `running_command_keys`, then send a contradictory statusless update in B
    // which marks the retained start Ambiguous.
    peer.send_update(json!({
        "sessionUpdate": "tool_call",
        "toolCallId": "oc-ambig-cwd-term",
        "kind": "execute",
        "title": "Run command",
        "status": "pending",
        "rawInput": {
            "command": "touch ambig-orig.txt",
            "cwd": worktree_a.to_string_lossy(),
        },
    }));
    seed_running_worktrees_for_eviction(
        &turn_a.state,
        &other,
        &["oc-ambig-cwd-term"],
        "oc-ambig-pad",
    );
    peer.send_update(json!({
        "sessionUpdate": "tool_call",
        "toolCallId": "oc-ambig-trigger",
        "kind": "execute",
        "title": "Run command",
        "status": "pending",
        "rawInput": { "command": "git status" },
    }));
    peer.send_update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "oc-ambig-cwd-term",
        "kind": "execute",
        "rawInput": {
            "command": "touch ambig-contradiction.txt",
            "cwd": worktree_b.to_string_lossy(),
        },
    }));
    {
        let inner = turn_a.state.inner.lock().unwrap();
        let index = inner.find_session_index(&other).unwrap();
        assert!(
            inner.sessions[index]
                .engram
                .running_command_keys
                .contains_key("oc-ambig-cwd-term"),
            "bound key must remain in running_command_keys after Ambiguous transition"
        );
        assert!(
            !inner.sessions[index]
                .engram
                .running_command_worktrees
                .iter()
                .any(|(key, _)| key == "oc-ambig-cwd-term"),
            "contradictory statusless update must not restore running_command_worktrees"
        );
        assert!(
            !inner.engram_reported_command_starts.has_unsettled_entry(
                &other,
                Agent::OpenCode,
                Some(&peer.runtime_token),
                "oc-ambig-cwd-term",
            ),
            "contradictory statusless update must mark entry Ambiguous (not unsettled)"
        );
    }

    // Open peer carried gate on writer's session root A, then send a cwd-only
    // terminal pointing to B. The description must NOT recreate a raw worktree
    // slot or bypass UnreportedCommand on A.
    ordinary_launch_gate(&turn_a, &worktree_a, false);
    peer.send_update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "oc-ambig-cwd-term",
        "kind": "execute",
        "status": "completed",
        "rawInput": {
            "cwd": worktree_b.to_string_lossy(),
        },
    }));
    turn_a.record(|record| {
        let fence = record.engram.carried_checks[0].fence.as_deref();
        assert!(
            fence.is_some_and(|line| line.contains("whose start TermAl was not told")),
            "cwd-only terminal after WorktreeEvicted -> Ambiguous must still fence peer gate in A via UnreportedCommand, got: {fence:?}"
        );
    });
    finish_run(&worktree_a, "passed", &"3".repeat(64));
    assert_carried_fence_custody(&turn_a, "whose start TermAl was not told");
}

#[test]
fn bound_opencode_post_eviction_delayed_terminal_refuses_slot_reinstatement_and_fences_a() {
    let (turn_a, worktree_a) = ordinary_carried_turn("reported-start-bound-evict-water-a");
    let project_id = turn_a.record(|record| record.session.project_id.clone().unwrap());
    let worktree_b =
        create_synthetic_linked_worktree(&turn_a.root.join(".worktrees"), "wt-b-evict-water");
    let other =
        create_test_project_session(&turn_a.state, Agent::OpenCode, &project_id, &worktree_a);
    let mut peer = AcpNotificationPeer::attached(
        turn_a.state.clone(),
        other.clone(),
        AcpAgent::OpenCode,
        "opencode-bound-evict-water-rt",
        1,
    );
    bind_peer_session_trace(
        &turn_a,
        &other,
        "bound-opencode-evict-water-turn-1",
        Some(&worktree_a),
    );

    // Turn 1: start and settle "oc-water-reuse", then overflow the 512-entry
    // reported-start history cap so its tombstone is evicted (setting
    // max_evicted = Some(1)).
    peer.send_update(json!({
        "sessionUpdate": "tool_call",
        "toolCallId": "oc-water-reuse",
        "kind": "execute",
        "status": "in_progress",
        "title": "Run command",
        "rawInput": { "command": "touch water-reuse.txt" },
    }));
    peer.send_update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "oc-water-reuse",
        "kind": "execute",
        "status": "completed",
        "title": "Run command",
        "rawInput": { "command": "touch water-reuse.txt" },
    }));
    seed_reported_starts_to_limit_minus(
        &turn_a.state,
        &other,
        Agent::OpenCode,
        Some(peer.runtime_token.clone()),
        1,
        1,
        "oc-water-seed",
    );
    for id in ["oc-water-fill-1", "oc-water-fill-2"] {
        peer.send_update(json!({
            "sessionUpdate": "tool_call",
            "toolCallId": id,
            "kind": "execute",
            "status": "in_progress",
            "title": "Run command",
            "rawInput": { "command": "git status" },
        }));
    }

    // Turn 2: advance bound turn generation to 2, reuse "oc-water-reuse" with
    // the same command in A, then evict its live worktree slot while keeping
    // the bound key in `running_command_keys`.
    {
        let mut inner = turn_a.state.inner.lock().unwrap();
        let index = inner.find_session_index(&other).unwrap();
        inner.sessions[index].active_turn_generation = 2;
        if let Some(trace) = inner.sessions[index].engram.unadmitted_active_turn.as_mut() {
            trace.generation = 2;
            trace.host_turn_ref = "bound-opencode-evict-water-turn-2".to_owned();
        }
        inner.sessions[index].engram.running_command_keys.clear();
        inner.sessions[index]
            .engram
            .running_command_worktrees
            .clear();
        inner
            .engram_reported_command_starts
            .note_turn_started(&other, |_| false);
    }
    peer.runtime_state
        .lock()
        .unwrap()
        .observation_turn_generation = Some(2);
    peer.send_update(json!({
        "sessionUpdate": "tool_call",
        "toolCallId": "oc-water-reuse",
        "kind": "execute",
        "status": "pending",
        "title": "Run command",
        "rawInput": {
            "command": "touch water-reuse.txt",
            "cwd": worktree_a.to_string_lossy(),
        },
    }));
    seed_running_worktrees_for_eviction(&turn_a.state, &other, &["oc-water-reuse"], "oc-water-pad");
    peer.send_update(json!({
        "sessionUpdate": "tool_call",
        "toolCallId": "oc-water-trigger",
        "kind": "execute",
        "status": "pending",
        "title": "Run command",
        "rawInput": { "command": "git status" },
    }));

    // Delayed progress update under active eviction watermark must NOT restore
    // `running_command_worktrees` or mutate successor protection.
    peer.send_update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "oc-water-reuse",
        "kind": "execute",
        "status": "in_progress",
        "rawInput": {
            "command": "touch water-reuse.txt",
            "cwd": worktree_b.to_string_lossy(),
        },
    }));
    assert!(
        peer.running_worktrees("oc-water-reuse").is_none(),
        "delayed in_progress after history eviction must not reinstate raw worktree slot"
    );

    // Open peer carried gate on writer's session root A, then deliver a delayed
    // terminal repeating the command with `cwd = worktree_b`. Because history
    // eviction requires post-eviction execution proof that ACP lacks, the
    // terminal description must NOT reinstate a raw slot or consume/enrich the
    // Turn-2 successor, and END must fence A via `UnreportedCommand`.
    ordinary_launch_gate(&turn_a, &worktree_a, false);
    peer.send_update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "oc-water-reuse",
        "kind": "execute",
        "status": "completed",
        "rawInput": {
            "command": "touch water-reuse.txt",
            "cwd": worktree_b.to_string_lossy(),
        },
    }));
    turn_a.record(|record| {
        let fence = record.engram.carried_checks[0].fence.as_deref();
        assert!(
            fence.is_some_and(|line| line.contains("whose start TermAl was not told")),
            "post-eviction delayed ACP terminal must not bypass execution proof via raw-slot reinstatement; expected UnreportedCommand fence in A, got: {fence:?}"
        );
    });
    finish_run(&worktree_a, "passed", &"4".repeat(64));
    assert_carried_fence_custody(&turn_a, "whose start TermAl was not told");

    // Verify Turn-2 successor entry was neither consumed nor enriched with B.
    let wt_b_key = Some(engram_worktree_root(&worktree_b));
    {
        let inner = turn_a.state.inner.lock().unwrap();
        assert!(
            inner.engram_reported_command_starts.has_unsettled_entry(
                &other,
                Agent::OpenCode,
                Some(&peer.runtime_token),
                "oc-water-reuse",
            ),
            "post-eviction delayed terminal must not consume Turn-2 successor entry"
        );
        assert_eq!(
            inner
                .engram_reported_command_starts
                .uncovered_write_worktrees(
                    &other,
                    Agent::OpenCode,
                    Some(&peer.runtime_token),
                    "oc-water-reuse",
                    std::slice::from_ref(&wt_b_key),
                    false,
                ),
            Some((vec![wt_b_key], false)),
            "post-eviction delayed terminal must not mark B covered on Turn-2 successor"
        );
    }
}

#[test]
fn bound_opencode_ambiguous_evicted_in_progress_refuses_slot_and_fences_a_and_b() {
    let (turn_a, worktree_a) = ordinary_carried_turn("reported-start-bound-ambig-prog-a");
    let project_id = turn_a.record(|record| record.session.project_id.clone().unwrap());
    let worktree_b =
        create_synthetic_linked_worktree(&turn_a.root.join(".worktrees"), "wt-b-ambig-prog");
    let other =
        create_test_project_session(&turn_a.state, Agent::OpenCode, &project_id, &worktree_a);
    let peer_b = create_test_project_session(&turn_a.state, Agent::Codex, &project_id, &worktree_b);
    let mut peer = AcpNotificationPeer::attached(
        turn_a.state.clone(),
        other.clone(),
        AcpAgent::OpenCode,
        "opencode-bound-ambig-prog-rt",
        1,
    );
    bind_peer_session_trace(
        &turn_a,
        &other,
        "bound-opencode-ambig-prog-turn",
        Some(&worktree_a),
    );

    // 1. Start call in A, evict its raw worktree slot while bound key stays in
    //    `running_command_keys`, then send a contradictory statusless update in
    //    B which transitions the retained start from `WorktreeEvicted` to `Ambiguous`.
    peer.send_update(json!({
        "sessionUpdate": "tool_call",
        "toolCallId": "oc-ambig-prog",
        "kind": "execute",
        "title": "Run command",
        "status": "pending",
        "rawInput": {
            "command": "touch ambig-prog-orig.txt",
            "cwd": worktree_a.to_string_lossy(),
        },
    }));
    seed_running_worktrees_for_eviction(
        &turn_a.state,
        &other,
        &["oc-ambig-prog"],
        "oc-ambig-prog-pad",
    );
    peer.send_update(json!({
        "sessionUpdate": "tool_call",
        "toolCallId": "oc-ambig-prog-trigger",
        "kind": "execute",
        "title": "Run command",
        "status": "pending",
        "rawInput": { "command": "git status" },
    }));
    peer.send_update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "oc-ambig-prog",
        "kind": "execute",
        "rawInput": {
            "command": "touch ambig-prog-contradict.txt",
            "cwd": worktree_b.to_string_lossy(),
        },
    }));

    // 2. Open peer carried gate on writer's session root A (`turn_a`) AND an
    //    independent peer carried gate on B (`peer_b`).
    ordinary_launch_gate(&turn_a, &worktree_a, false);
    attach_peer_carried_gate(&turn_a, &peer_b, &worktree_b);

    // 3. Deliver a status-bearing `cwd`-only `in_progress` update in B between
    //    the contradiction and the terminal. It must NOT restore a raw slot for
    //    `oc-ambig-prog`, while still fencing `peer_b` in B independently.
    peer.send_update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "oc-ambig-prog",
        "kind": "execute",
        "status": "in_progress",
        "rawInput": {
            "cwd": worktree_b.to_string_lossy(),
        },
    }));
    assert!(
        peer.running_worktrees("oc-ambig-prog").is_none(),
        "cwd-only in_progress after WorktreeEvicted -> Ambiguous must not restore raw worktree slot"
    );
    {
        let inner = turn_a.state.inner.lock().unwrap();
        let peer_b_index = inner.find_session_index(&peer_b).unwrap();
        assert!(
            inner.sessions[peer_b_index].engram.carried_checks[0]
                .fence
                .is_some(),
            "refused in_progress update in B must still fence peer carried gate in B independently"
        );
    }

    // 4. Deliver the `cwd`-only terminal in B: END must fence `turn_a` on
    //    writer root A via `UnreportedCommand` (not suppress it via `Presence`).
    peer.send_update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "oc-ambig-prog",
        "kind": "execute",
        "status": "completed",
        "rawInput": {
            "cwd": worktree_b.to_string_lossy(),
        },
    }));
    turn_a.record(|record| {
        let fence = record.engram.carried_checks[0].fence.as_deref();
        assert!(
            fence.is_some_and(|line| line.contains("whose start TermAl was not told")),
            "terminal after Ambiguous + cwd-only in_progress must fence peer gate in A via UnreportedCommand, got: {fence:?}"
        );
    });
    finish_run(&worktree_a, "passed", &"5".repeat(64));
    assert_carried_fence_custody(&turn_a, "whose start TermAl was not told");
}

#[test]
fn bound_gemini_conflicting_evicted_cwd_terminal_refuses_slot_and_fences_a_and_c() {
    let (turn_a, worktree_a) = ordinary_carried_turn("reported-start-bound-gem-cwd-a");
    let project_id = turn_a.record(|record| record.session.project_id.clone().unwrap());
    let worktrees_dir = turn_a.root.join(".worktrees");
    let worktree_b = create_synthetic_linked_worktree(&worktrees_dir, "wt-b-gem-cwd");
    let worktree_c = create_synthetic_linked_worktree(&worktrees_dir, "wt-c-gem-cwd");
    let other = create_test_project_session(&turn_a.state, Agent::Gemini, &project_id, &worktree_a);
    let peer_c = create_test_project_session(&turn_a.state, Agent::Codex, &project_id, &worktree_c);
    let mut peer = AcpNotificationPeer::attached(
        turn_a.state.clone(),
        other.clone(),
        AcpAgent::Gemini,
        "gemini-bound-cwd-rt",
        1,
    )
    .with_conv_session("gem-bound-cwd-conv")
    .with_gemini_prompt_active();
    bind_peer_session_trace(&turn_a, &other, "bound-gemini-cwd-turn", Some(&worktree_a));

    // 1. Start two bound Gemini calls in B and evict their raw worktree slots
    //    while their bound keys remain in `running_command_keys`:
    //    - `gem-cwd-term`: will receive a conflicting `cwd`-only terminal in C.
    //    - `gem-cwd-start`: will receive a conflicting `in_progress` in C then terminal.
    for id in ["gem-cwd-term", "gem-cwd-start"] {
        peer.send_update(json!({
            "sessionUpdate": "tool_call",
            "toolCallId": id,
            "kind": "execute",
            "status": "in_progress",
            "title": "touch gem-orig.txt",
            "rawInput": {
                "command": "touch gem-orig.txt",
                "cwd": worktree_b.to_string_lossy(),
            },
        }));
    }
    seed_running_worktrees_for_eviction(
        &turn_a.state,
        &other,
        &["gem-cwd-term", "gem-cwd-start"],
        "gem-cwd-pad",
    );
    for idx in 0..2 {
        peer.send_update(json!({
            "sessionUpdate": "tool_call",
            "toolCallId": format!("gem-cwd-trigger-{idx}"),
            "kind": "execute",
            "status": "in_progress",
            "title": "git status",
            "rawInput": { "command": "git status" },
        }));
    }

    // 2. Open peer carried gate on writer's session root A (`turn_a`) AND an
    //    independent peer carried gate on C (`peer_c`).
    ordinary_launch_gate(&turn_a, &worktree_a, false);
    attach_peer_carried_gate(&turn_a, &peer_c, &worktree_c);

    // 3. Deliver a `cwd`-only terminal for `gem-cwd-term` naming C: Gemini
    //    detects the cwd contradiction (`call.conflicted = true`) BEFORE
    //    `command_described_with_flush`. Description must NOT reinstate the raw
    //    slot or overwrite remembered cwd, must independently fence `peer_c` in
    //    C, and END must fence `turn_a` in A via `UnreportedCommand`.
    peer.send_update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "gem-cwd-term",
        "kind": "execute",
        "status": "completed",
        "rawInput": {
            "cwd": worktree_c.to_string_lossy(),
        },
    }));
    turn_a.record(|record| {
        let fence = record.engram.carried_checks[0].fence.as_deref();
        assert!(
            fence.is_some_and(|line| line.contains("whose start TermAl was not told")),
            "conflicting Gemini cwd-only terminal must fence peer gate in A via UnreportedCommand, got: {fence:?}"
        );
    });
    {
        let inner = turn_a.state.inner.lock().unwrap();
        let peer_c_index = inner.find_session_index(&peer_c).unwrap();
        assert!(
            inner.sessions[peer_c_index].engram.carried_checks[0]
                .fence
                .is_some(),
            "conflicting Gemini terminal naming C must still fence peer gate in C independently"
        );
        // Original unsettled entry was neither consumed nor enriched with C.
        let wt_c_key = Some(engram_worktree_root(&worktree_c));
        assert!(
            inner.engram_reported_command_starts.has_unsettled_entry(
                &other,
                Agent::Gemini,
                Some(&peer.runtime_token),
                "gem-cwd-term",
            ),
            "conflicting Gemini terminal must leave original unsettled entry unconsumed"
        );
        assert_eq!(
            inner
                .engram_reported_command_starts
                .uncovered_write_worktrees(
                    &other,
                    Agent::Gemini,
                    Some(&peer.runtime_token),
                    "gem-cwd-term",
                    std::slice::from_ref(&wt_c_key),
                    false,
                ),
            Some((vec![wt_c_key], false)),
            "conflicting Gemini terminal must not mark C covered on the original entry"
        );
    }
    finish_run(&worktree_a, "passed", &"6".repeat(64));
    assert_carried_fence_custody(&turn_a, "whose start TermAl was not told");

    // 4. Repeated `starts` (`in_progress`) with conflicting Gemini `cwd` C
    //    must also refuse raw-slot reinstatement, fence C independently, and
    //    let the terminal fence A via `UnreportedCommand`.
    reopen_peer_gate_turn(&turn_a);
    ordinary_launch_gate(&turn_a, &worktree_a, false);
    {
        let mut inner = turn_a.state.inner.lock().unwrap();
        let peer_c_index = inner.find_session_index(&peer_c).unwrap();
        inner.sessions[peer_c_index].engram.carried_checks.clear();
    }
    attach_peer_carried_gate(&turn_a, &peer_c, &worktree_c);
    peer.send_update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "gem-cwd-start",
        "kind": "execute",
        "status": "in_progress",
        "rawInput": {
            "cwd": worktree_c.to_string_lossy(),
        },
    }));
    assert!(
        peer.running_worktrees("gem-cwd-start").is_none(),
        "conflicting Gemini in_progress must not reinstate raw worktree slot"
    );
    {
        let inner = turn_a.state.inner.lock().unwrap();
        let peer_c_index = inner.find_session_index(&peer_c).unwrap();
        assert!(
            inner.sessions[peer_c_index].engram.carried_checks[0]
                .fence
                .is_some(),
            "conflicting Gemini in_progress in C must still fence peer gate in C independently"
        );
    }
    peer.send_update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "gem-cwd-start",
        "kind": "execute",
        "status": "completed",
        "rawInput": {
            "cwd": worktree_c.to_string_lossy(),
        },
    }));
    turn_a.record(|record| {
        let fence = record.engram.carried_checks[0].fence.as_deref();
        assert!(
            fence.is_some_and(|line| line.contains("whose start TermAl was not told")),
            "terminal after conflicting Gemini in_progress must fence peer gate in A via UnreportedCommand, got: {fence:?}"
        );
    });
    finish_run(&worktree_a, "passed", &"7".repeat(64));
    assert_carried_fence_custody(&turn_a, "whose start TermAl was not told");
}

#[test]
fn kimi_bound_pending_placeholder_admits_first_dispatch_once_and_refuses_unannounced_or_evicted_progress()
 {
    let (turn_a, worktree_a) = ordinary_carried_turn("reported-start-kimi-first-dispatch-a");
    let project_id = turn_a.record(|record| record.session.project_id.clone().unwrap());
    let worktree_b =
        create_synthetic_linked_worktree(&turn_a.root.join(".worktrees"), "wt-b-kimi-first");
    let other = create_test_project_session(&turn_a.state, Agent::Kimi, &project_id, &worktree_a);
    let mut peer = AcpNotificationPeer::attached(
        turn_a.state.clone(),
        other.clone(),
        AcpAgent::Kimi,
        "kimi-bound-first-rt",
        1,
    )
    .with_conv_session("kimi-bound-first-conv");
    bind_peer_session_trace(&turn_a, &other, "bound-kimi-first-turn", Some(&worktree_a));

    // 1. Open peer carried gate on writer root A.
    ordinary_launch_gate(&turn_a, &worktree_a, false);

    // 2. Kimi pending placeholder -> first runnable dispatch with rawInput in B
    //    must be admitted exactly once (live worktree slot + running key) and
    //    complete with Presence without fencing A.
    peer.send_update(json!({
        "sessionUpdate": "tool_call",
        "toolCallId": "kimi-first-1",
        "title": "Bash",
        "kind": "execute",
        "status": "pending",
        "content": [{"type": "content", "content": {"type": "text", "text": ""}}],
    }));
    peer.send_update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "kimi-first-1",
        "title": "Running: echo ok",
        "kind": "execute",
        "status": "in_progress",
        "rawInput": {
            "command": "echo ok",
            "cwd": worktree_b.to_string_lossy(),
        },
    }));
    {
        let inner = turn_a.state.inner.lock().unwrap();
        let index = inner.find_session_index(&other).unwrap();
        assert!(
            inner.sessions[index]
                .engram
                .running_command_worktrees
                .iter()
                .any(|(key, _)| key == "kimi-first-1"),
            "Kimi first runnable dispatch after pending placeholder must enter running_command_worktrees"
        );
        assert!(
            inner.sessions[index]
                .engram
                .running_command_keys
                .contains_key("kimi-first-1"),
            "Kimi first runnable dispatch after pending placeholder must enter running_command_keys"
        );
    }
    peer.send_update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "kimi-first-1",
        "kind": "execute",
        "status": "completed",
        "rawOutput": "ok\n",
    }));
    turn_a.record(|record| {
        assert_eq!(
            record.engram.carried_checks[0].fence, None,
            "completed Kimi command in B after genuine first dispatch must not fence peer gate in A"
        );
    });

    // 3. An unannounced Kimi `tool_call_update` with NO prior `tool_call` pending
    //    placeholder must be refused and never enter `running_command_worktrees`.
    peer.send_update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "kimi-unannounced",
        "title": "Running: echo ghost",
        "kind": "execute",
        "status": "in_progress",
        "rawInput": {
            "command": "echo ghost",
            "cwd": worktree_b.to_string_lossy(),
        },
    }));
    assert!(
        peer.running_worktrees("kimi-unannounced").is_none(),
        "unannounced Kimi tool_call_update without prior pending placeholder must be refused"
    );

    // 4. A second Kimi call whose placeholder was consumed once, then evicted,
    //    must still refuse a contradictory follow-up `tool_call_update` and
    //    fence A via `UnreportedCommand` at terminal.
    peer.send_update(json!({
        "sessionUpdate": "tool_call",
        "toolCallId": "kimi-evicted-2",
        "title": "Bash",
        "kind": "execute",
        "status": "pending",
    }));
    peer.send_update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "kimi-evicted-2",
        "kind": "execute",
        "status": "in_progress",
        "rawInput": {
            "command": "echo original",
            "cwd": worktree_b.to_string_lossy(),
        },
    }));
    seed_running_worktrees_for_eviction(&turn_a.state, &other, &["kimi-evicted-2"], "kimi-pad");
    peer.send_update(json!({
        "sessionUpdate": "tool_call",
        "toolCallId": "kimi-trigger-evict",
        "kind": "execute",
        "status": "in_progress",
        "rawInput": {
            "command": "git status",
            "cwd": worktree_b.to_string_lossy(),
        },
    }));
    peer.send_update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "kimi-evicted-2",
        "kind": "execute",
        "status": "in_progress",
        "rawInput": {
            "command": "echo contradictory",
            "cwd": worktree_b.to_string_lossy(),
        },
    }));
    assert!(
        peer.running_worktrees("kimi-evicted-2").is_none(),
        "contradictory post-eviction Kimi progress must be refused"
    );
    peer.send_update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "kimi-evicted-2",
        "kind": "execute",
        "status": "completed",
        "rawOutput": "done\n",
    }));
    turn_a.record(|record| {
        let fence = record.engram.carried_checks[0].fence.as_deref();
        assert!(
            fence.is_some_and(|line| line.contains("whose start TermAl was not told")),
            "terminal after refused post-eviction Kimi progress must fence A via UnreportedCommand, got: {fence:?}"
        );
    });
}

#[test]
fn gemini_live_slot_conflict_refuses_key_attribution_and_fences_a_b_c() {
    let (turn_a, worktree_a) = ordinary_carried_turn("reported-start-gem-live-conflict-a");
    let project_id = turn_a.record(|record| record.session.project_id.clone().unwrap());
    let worktrees_dir = turn_a.root.join(".worktrees");
    let worktree_b = create_synthetic_linked_worktree(&worktrees_dir, "wt-b-gem-live");
    let worktree_c = create_synthetic_linked_worktree(&worktrees_dir, "wt-c-gem-live");
    let other = create_test_project_session(&turn_a.state, Agent::Gemini, &project_id, &worktree_a);
    let peer_c = create_test_project_session(&turn_a.state, Agent::Codex, &project_id, &worktree_c);
    let mut peer = AcpNotificationPeer::attached(
        turn_a.state.clone(),
        other.clone(),
        AcpAgent::Gemini,
        "gemini-live-conflict-rt",
        1,
    )
    .with_conv_session("gem-live-conflict-conv")
    .with_gemini_prompt_active();
    bind_peer_session_trace(
        &turn_a,
        &other,
        "bound-gemini-live-conflict-turn",
        Some(&worktree_a),
    );

    // 1. Open peer carried gates on A (`turn_a`) and C (`peer_c`).
    ordinary_launch_gate(&turn_a, &worktree_a, false);
    attach_peer_carried_gate(&turn_a, &peer_c, &worktree_c);

    // 2. Non-conflicted live Gemini call in B completes cleanly with Presence
    //    (must NOT fence A or C).
    peer.send_update(json!({
        "sessionUpdate": "tool_call",
        "toolCallId": "gem-clean-live",
        "kind": "execute",
        "status": "in_progress",
        "rawInput": {
            "command": "touch gem-clean.txt",
            "cwd": worktree_b.to_string_lossy(),
        },
    }));
    peer.send_update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "gem-clean-live",
        "kind": "execute",
        "status": "completed",
        "rawOutput": { "exit_code": 0, "output": "ok" },
    }));
    turn_a.record(|record| {
        assert_eq!(
            record.engram.carried_checks[0].fence, None,
            "non-conflicted Gemini live completion in B must keep Presence and leave A unfenced"
        );
    });

    // 3. Live Gemini call in B receives a conflicting `in_progress` in C while
    //    its slot is STILL LIVE (not evicted!). Must NOT overwrite
    //    `running_command_keys`, must NOT mark original Ambiguous via `note_start`,
    //    must independently fence C, and terminal must fence A via `UnreportedCommand`.
    peer.send_update(json!({
        "sessionUpdate": "tool_call",
        "toolCallId": "gem-live-conflicted",
        "kind": "execute",
        "status": "in_progress",
        "rawInput": {
            "command": "touch gem-b.txt",
            "cwd": worktree_b.to_string_lossy(),
        },
    }));
    peer.send_update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "gem-live-conflicted",
        "kind": "execute",
        "status": "in_progress",
        "rawInput": {
            "command": "touch gem-c.txt",
            "cwd": worktree_c.to_string_lossy(),
        },
    }));
    {
        let inner = turn_a.state.inner.lock().unwrap();
        let index = inner.find_session_index(&other).unwrap();
        assert_eq!(
            inner.sessions[index]
                .engram
                .running_command_keys
                .get("gem-live-conflicted")
                .and_then(|cwd| cwd.as_deref()),
            Some(worktree_b.to_string_lossy().as_ref()),
            "conflicting live Gemini in_progress must NOT overwrite running_command_keys cwd"
        );
        assert!(
            inner.engram_reported_command_starts.has_unsettled_entry(
                &other,
                Agent::Gemini,
                Some(&peer.runtime_token),
                "gem-live-conflicted",
            ),
            "conflicting live Gemini in_progress must NOT consume or mutate the original unsettled entry via note_start"
        );
        let peer_c_index = inner.find_session_index(&peer_c).unwrap();
        assert!(
            inner.sessions[peer_c_index].engram.carried_checks[0]
                .fence
                .is_some(),
            "conflicting live Gemini in_progress naming C must independently fence peer gate in C"
        );
    }
    peer.send_update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "gem-live-conflicted",
        "kind": "execute",
        "status": "completed",
        "rawInput": {
            "cwd": worktree_c.to_string_lossy(),
        },
    }));
    turn_a.record(|record| {
        let fence = record.engram.carried_checks[0].fence.as_deref();
        assert!(
            fence.is_some_and(|line| line.contains("whose start TermAl was not told")),
            "conflicting live Gemini terminal must fence peer gate in A via UnreportedCommand (NOT Presence), got: {fence:?}"
        );
    });
    {
        let inner = turn_a.state.inner.lock().unwrap();
        assert!(
            inner.engram_reported_command_starts.has_unsettled_entry(
                &other,
                Agent::Gemini,
                Some(&peer.runtime_token),
                "gem-live-conflicted",
            ),
            "conflicting live Gemini terminal must NOT settle/consume the original owner"
        );
    }

    // 4. Direct live-slot terminal conflict (no intermediate duplicate
    //    `in_progress`): reset carried gates on A and C, start a fresh live
    //    Gemini call in B, then deliver a conflicting terminal naming C.
    //    Must NOT overwrite `running_command_keys`, must fence C via
    //    independent description, and must fence A via `UnreportedCommand`.
    {
        let mut inner = turn_a.state.inner.lock().unwrap();
        let peer_a_index = inner.find_session_index(&turn_a.session_id).unwrap();
        inner.sessions[peer_a_index].engram.carried_checks[0].fence = None;
        let peer_c_index = inner.find_session_index(&peer_c).unwrap();
        inner.sessions[peer_c_index].engram.carried_checks[0].fence = None;
    }
    peer.send_update(json!({
        "sessionUpdate": "tool_call",
        "toolCallId": "gem-live-term-conflict",
        "kind": "execute",
        "status": "in_progress",
        "rawInput": {
            "command": "touch gem-b2.txt",
            "cwd": worktree_b.to_string_lossy(),
        },
    }));
    peer.send_update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "gem-live-term-conflict",
        "kind": "execute",
        "status": "completed",
        "rawInput": {
            "cwd": worktree_c.to_string_lossy(),
        },
    }));
    {
        let inner = turn_a.state.inner.lock().unwrap();
        let peer_c_index = inner.find_session_index(&peer_c).unwrap();
        assert!(
            inner.sessions[peer_c_index].engram.carried_checks[0]
                .fence
                .is_some(),
            "direct conflicting live Gemini terminal naming C must independently fence peer gate in C"
        );
        assert!(
            inner.engram_reported_command_starts.has_unsettled_entry(
                &other,
                Agent::Gemini,
                Some(&peer.runtime_token),
                "gem-live-term-conflict",
            ),
            "direct conflicting live Gemini terminal must NOT settle/consume the original owner"
        );
    }
    turn_a.record(|record| {
        let fence = record.engram.carried_checks[0].fence.as_deref();
        assert!(
            fence.is_some_and(|line| line.contains("whose start TermAl was not told")),
            "direct conflicting live Gemini terminal must fence peer gate in A via UnreportedCommand, got: {fence:?}"
        );
    });
}

#[test]
fn opencode_unbound_ambiguous_terminal_explicit_cwd_fences_target_and_writer_root() {
    let (turn_a, worktree_a) = ordinary_carried_turn("reported-start-oc-unbound-ambig-a");
    let project_id = turn_a.record(|record| record.session.project_id.clone().unwrap());
    let worktree_b =
        create_synthetic_linked_worktree(&turn_a.root.join(".worktrees"), "wt-b-oc-ambig");
    let other =
        create_test_project_session(&turn_a.state, Agent::OpenCode, &project_id, &worktree_a);
    let peer_b = create_test_project_session(&turn_a.state, Agent::Codex, &project_id, &worktree_b);
    let mut peer = AcpNotificationPeer::attached(
        turn_a.state.clone(),
        other.clone(),
        AcpAgent::OpenCode,
        "opencode-unbound-ambig-rt",
        1,
    )
    .with_conv_session("oc-unbound-ambig-conv");

    // 1. Start unbound OpenCode call in A, evict its slot, and make it Ambiguous.
    peer.send_update(json!({
        "sessionUpdate": "tool_call",
        "toolCallId": "oc-unbound-ambig-1",
        "kind": "execute",
        "status": "in_progress",
        "rawInput": { "command": "echo orig" },
    }));
    seed_running_worktrees_for_eviction(
        &turn_a.state,
        &other,
        &["oc-unbound-ambig-1"],
        "oc-ambig-pad",
    );
    peer.send_update(json!({
        "sessionUpdate": "tool_call",
        "toolCallId": "oc-ambig-trigger",
        "kind": "execute",
        "status": "in_progress",
        "rawInput": { "command": "git status" },
    }));
    peer.send_update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "oc-unbound-ambig-1",
        "kind": "execute",
        "status": "in_progress",
        "rawInput": { "command": "echo contradictory" },
    }));
    {
        let inner = turn_a.state.inner.lock().unwrap();
        assert!(
            !inner.engram_reported_command_starts.has_unsettled_entry(
                &other,
                Agent::OpenCode,
                Some(&peer.runtime_token),
                "oc-unbound-ambig-1",
            ),
            "entry must be Ambiguous (not unsettled) before terminal"
        );
    }

    // 2. Open peer carried gates on A (`turn_a`) and B (`peer_b`).
    ordinary_launch_gate(&turn_a, &worktree_a, false);
    attach_peer_carried_gate(&turn_a, &peer_b, &worktree_b);

    // 3. Deliver terminal with explicit `cwd: B` for the unbound Ambiguous key.
    //    Must fence BOTH peer B (explicit cwd) AND peer A (`UnreportedCommand`).
    peer.send_update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "oc-unbound-ambig-1",
        "kind": "execute",
        "status": "completed",
        "rawInput": {
            "command": "touch out.txt",
            "cwd": worktree_b.to_string_lossy(),
        },
    }));
    assert!(
        peer.running_worktrees("oc-unbound-ambig-1").is_none(),
        "unbound Ambiguous terminal must never restore a live worktree slot"
    );
    {
        let inner = turn_a.state.inner.lock().unwrap();
        let peer_b_index = inner.find_session_index(&peer_b).unwrap();
        assert!(
            inner.sessions[peer_b_index].engram.carried_checks[0]
                .fence
                .is_some(),
            "unbound Ambiguous OpenCode terminal with explicit cwd B must independently fence peer gate in B"
        );
    }
    turn_a.record(|record| {
        let fence = record.engram.carried_checks[0].fence.as_deref();
        assert!(
            fence.is_some_and(|line| line.contains("whose start TermAl was not told")),
            "unbound Ambiguous OpenCode terminal must still fence writer root A via UnreportedCommand, got: {fence:?}"
        );
    });
}

#[test]
fn kimi_prompt_reply_clears_pending_placeholder_before_late_update_and_allows_next_prompt() {
    let (turn_a, worktree_a) = ordinary_carried_turn("reported-start-kimi-prompt-reply-a");
    let project_id = turn_a.record(|record| record.session.project_id.clone().unwrap());
    let worktree_b =
        create_synthetic_linked_worktree(&turn_a.root.join(".worktrees"), "wt-b-kimi-reply");
    let other = create_test_project_session(&turn_a.state, Agent::Kimi, &project_id, &worktree_a);
    let mut peer = AcpNotificationPeer::attached(
        turn_a.state.clone(),
        other.clone(),
        AcpAgent::Kimi,
        "kimi-prompt-reply-rt",
        1,
    )
    .with_conv_session("kimi-prompt-reply-conv");
    let pending: AcpPendingRequestMap = Arc::new(Mutex::new(HashMap::new()));
    let deliver = |frame: Value, peer: &mut AcpNotificationPeer| {
        handle_acp_message(
            &frame,
            &peer.state,
            &peer.session_id,
            &peer.runtime_token,
            &pending,
            &peer.runtime_state,
            &peer.input_tx,
            &mut peer.acp_turn_state,
            &mut peer.recorder,
            AcpAgent::Kimi,
        )
        .unwrap();
    };

    // 1. Both success (`result`) and failure (`error`) `session/prompt` replies
    //    must clear pending Kimi placeholders before any late `in_progress`
    //    arrives on the same `observation_turn_generation`.
    for (req_id, call_id, is_error) in [
        ("prompt-ok", "kimi-stale-ok", false),
        ("prompt-err", "kimi-stale-err", true),
    ] {
        deliver(
            json!({
                "method": "session/update",
                "params": {
                    "sessionId": "kimi-prompt-reply-conv",
                    "update": {
                        "sessionUpdate": "tool_call",
                        "toolCallId": call_id,
                        "title": "Bash",
                        "kind": "execute",
                        "status": "pending",
                    }
                }
            }),
            &mut peer,
        );
        let (reply_tx, _reply_rx) = mpsc::channel();
        pending.lock().unwrap().insert(
            req_id.to_owned(),
            AcpPendingResponder {
                sender: reply_tx,
                gemini_config_reply: None,
                is_prompt: true,
            },
        );
        let reply = if is_error {
            json!({"id": req_id, "error": {"code": -1, "message": "cancelled"}})
        } else {
            json!({"id": req_id, "result": {"stopReason": "end_turn"}})
        };
        deliver(reply, &mut peer);
        deliver(
            json!({
                "method": "session/update",
                "params": {
                    "sessionId": "kimi-prompt-reply-conv",
                    "update": {
                        "sessionUpdate": "tool_call_update",
                        "toolCallId": call_id,
                        "kind": "execute",
                        "status": "in_progress",
                        "rawInput": {
                            "command": "echo stale-after-prompt",
                            "cwd": worktree_b.to_string_lossy(),
                        }
                    }
                }
            }),
            &mut peer,
        );
        assert!(
            peer.running_worktrees(call_id).is_none(),
            "late Kimi in_progress after session/prompt reply ({req_id}) must not consume stale placeholder"
        );
    }

    // 2. Positive control: a fresh prompt (`turn_generation = 2`) admits its own
    //    pending placeholder -> first runnable dispatch cleanly.
    ordinary_launch_gate(&turn_a, &worktree_a, false);
    {
        let mut inner = turn_a.state.inner.lock().unwrap();
        let index = inner.find_session_index(&other).unwrap();
        inner.sessions[index].active_turn_generation = 2;
    }
    peer.runtime_state
        .lock()
        .unwrap()
        .observation_turn_generation = Some(2);
    deliver(
        json!({
            "method": "session/update",
            "params": {
                "sessionId": "kimi-prompt-reply-conv",
                "update": {
                    "sessionUpdate": "tool_call",
                    "toolCallId": "kimi-next-prompt-1",
                    "title": "Bash",
                    "kind": "execute",
                    "status": "pending",
                }
            }
        }),
        &mut peer,
    );
    deliver(
        json!({
            "method": "session/update",
            "params": {
                "sessionId": "kimi-prompt-reply-conv",
                "update": {
                    "sessionUpdate": "tool_call_update",
                    "toolCallId": "kimi-next-prompt-1",
                    "kind": "execute",
                    "status": "in_progress",
                    "rawInput": {
                        "command": "echo next-prompt",
                        "cwd": worktree_b.to_string_lossy(),
                    }
                }
            }
        }),
        &mut peer,
    );
    assert!(
        peer.running_worktrees("kimi-next-prompt-1").is_some(),
        "distinct next Kimi prompt must still admit its genuine first dispatch"
    );
    deliver(
        json!({
            "method": "session/update",
            "params": {
                "sessionId": "kimi-prompt-reply-conv",
                "update": {
                    "sessionUpdate": "tool_call_update",
                    "toolCallId": "kimi-next-prompt-1",
                    "kind": "execute",
                    "status": "completed",
                    "rawOutput": "ok\n",
                }
            }
        }),
        &mut peer,
    );
    turn_a.record(|record| {
        assert_eq!(
            record.engram.carried_checks[0].fence, None,
            "completed next-prompt Kimi call in B must keep Presence and leave A unfenced"
        );
    });
}

#[test]
fn conflicting_gemini_shell_move_preserves_original_pending_dir_for_later_cwdless_command() {
    let (turn_a, worktree_a) = ordinary_carried_turn("reported-start-gem-shell-move-a");
    let project_id = turn_a.record(|record| record.session.project_id.clone().unwrap());
    let worktrees_dir = turn_a.root.join(".worktrees");
    let worktree_b = create_synthetic_linked_worktree(&worktrees_dir, "wt-b-gem-shell");
    let worktree_c = create_synthetic_linked_worktree(&worktrees_dir, "wt-c-gem-shell");
    let other = create_test_project_session(&turn_a.state, Agent::Gemini, &project_id, &worktree_a);
    let peer_b = create_test_project_session(&turn_a.state, Agent::Codex, &project_id, &worktree_b);
    let peer_c = create_test_project_session(&turn_a.state, Agent::Codex, &project_id, &worktree_c);
    let mut peer = AcpNotificationPeer::attached(
        turn_a.state.clone(),
        other,
        AcpAgent::Gemini,
        "gemini-shell-move-rt",
        1,
    )
    .with_conv_session("gem-shell-move-conv")
    .with_gemini_prompt_active();

    // 1. Start a cwd-less Gemini call moving shell to B, then deliver a
    //    conflicting same-ID progress moving shell to C, then conflicted END.
    peer.send_update(json!({
        "sessionUpdate": "tool_call",
        "toolCallId": "gem-shell-1",
        "kind": "execute",
        "status": "in_progress",
        "rawInput": {
            "command": format!("cd \"{}\" && echo b", worktree_b.to_string_lossy()),
        },
    }));
    peer.send_update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "gem-shell-1",
        "kind": "execute",
        "status": "in_progress",
        "rawInput": {
            "command": format!("cd \"{}\" && echo c", worktree_c.to_string_lossy()),
        },
    }));
    peer.send_update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "gem-shell-1",
        "kind": "execute",
        "status": "completed",
        "rawOutput": { "exit_code": 0, "output": "ok" },
    }));

    // 2. Open fresh peer carried gates on B and C and run a subsequent
    //    cwd-less command; BOTH B and C must remain protected.
    ordinary_launch_gate(&turn_a, &worktree_a, false);
    attach_peer_carried_gate(&turn_a, &peer_b, &worktree_b);
    attach_peer_carried_gate(&turn_a, &peer_c, &worktree_c);
    peer.send_update(json!({
        "sessionUpdate": "tool_call",
        "toolCallId": "gem-shell-after",
        "kind": "execute",
        "status": "in_progress",
        "rawInput": { "command": "touch probe.txt" },
    }));
    {
        let inner = turn_a.state.inner.lock().unwrap();
        let peer_b_index = inner.find_session_index(&peer_b).unwrap();
        let peer_c_index = inner.find_session_index(&peer_c).unwrap();
        assert!(
            inner.sessions[peer_b_index].engram.carried_checks[0]
                .fence
                .is_some(),
            "subsequent cwd-less command after conflicting Gemini shell move must still fence original pending dir B"
        );
        assert!(
            inner.sessions[peer_c_index].engram.carried_checks[0]
                .fence
                .is_some(),
            "subsequent cwd-less command after conflicting Gemini shell move must also conservatively fence reported dir C"
        );
    }
}
