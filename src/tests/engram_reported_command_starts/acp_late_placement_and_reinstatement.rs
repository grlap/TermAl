// ACP late cwd/command worktree placement, placement overflow/wildcard
// bounds, and live or evicted reinstatement across rollovers.
use super::*;

#[test]
fn opencode_late_cwd_after_live_key_loss_fences_new_worktree_and_allows_covered_location() {
    let (turn_b, worktree_b) = ordinary_carried_turn("reported-start-acp-late-cwd-b");
    let worktree_a = create_synthetic_linked_worktree(&turn_b.root.join(".worktrees"), "wt-a");
    let project_id = turn_b.record(|record| record.session.project_id.clone().unwrap());
    let other =
        create_test_project_session(&turn_b.state, Agent::OpenCode, &project_id, &worktree_b);
    let mut peer = AcpNotificationPeer::attached(
        turn_b.state.clone(),
        other,
        AcpAgent::OpenCode,
        "opencode-late-cwd-rt",
        1,
    );

    // OpenCode session rooted in worktree B starts two commands placed in
    // worktree A ("oc-cwd-new-b" and "oc-cwd-sparse") and one command already
    // placed in worktree B ("oc-cwd-same-b").
    for (id, start_cwd) in [
        ("oc-cwd-new-b", &worktree_a),
        ("oc-cwd-same-b", &worktree_b),
        ("oc-cwd-sparse", &worktree_a),
    ] {
        peer.send_update(json!({
            "sessionUpdate": "tool_call",
            "toolCallId": id,
            "kind": "execute",
            "title": "Run command",
            "status": "in_progress",
            "rawInput": {
                "command": "touch x",
                "cwd": start_cwd.to_string_lossy(),
            },
        }));
    }

    // Turn 2 clears all live keys so all three entries move to PriorTurn.
    peer.advance_turn(2);

    // 1. Late terminal naming cwd B (not covered by start placement in A) MUST
    //    fence the peer carried gate running in B before Presence runs.
    ordinary_launch_gate(&turn_b, &worktree_b, false);
    peer.send_update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "oc-cwd-new-b",
        "kind": "execute",
        "status": "completed",
        "rawInput": {
            "command": "touch x",
            "cwd": worktree_b.to_string_lossy(),
        },
    }));
    finish_run(&worktree_b, "passed", &"1".repeat(64));
    assert_carried_fence_custody(&turn_b, "ran a `touch` command there");

    // 2. Late terminal naming the already-covered location B (covered at start)
    //    must NOT falsely fence the peer carried gate in B.
    reopen_peer_gate_turn(&turn_b);
    ordinary_launch_gate(&turn_b, &worktree_b, false);
    peer.send_update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "oc-cwd-same-b",
        "kind": "execute",
        "status": "completed",
        "rawInput": {
            "command": "touch x",
            "cwd": worktree_b.to_string_lossy(),
        },
    }));
    assert_carried_gate_unfenced(&turn_b, &worktree_b);

    // 3. Sparse late terminal (no cwd) inherits start cwd A and does NOT create
    //    a false fence in session workdir B.
    reopen_peer_gate_turn(&turn_b);
    ordinary_launch_gate(&turn_b, &worktree_b, false);
    peer.send_update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "oc-cwd-sparse",
        "kind": "execute",
        "status": "completed",
        "rawInput": {
            "command": "touch x",
        },
    }));
    assert_carried_gate_unfenced(&turn_b, &worktree_b);
}

#[test]
fn opencode_late_cwd_only_terminal_resolves_retained_command_derived_worktree() {
    let (turn_child, worktree_child) = ordinary_carried_turn("reported-start-acp-derived-child");
    // Place `worktree_child` as `<base_b>/child` where `<base_b>` is a distinct
    // worktree root from `worktree_child` (and from `worktree_a`).
    let base_b = worktree_child.parent().unwrap().to_path_buf();
    let child_name = worktree_child
        .file_name()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let worktree_a =
        create_synthetic_linked_worktree(&turn_child.root.join(".worktrees"), "wt-a-derived");
    let project_id = turn_child.record(|record| record.session.project_id.clone().unwrap());
    let other =
        create_test_project_session(&turn_child.state, Agent::OpenCode, &project_id, &worktree_a);
    let mut peer = AcpNotificationPeer::attached(
        turn_child.state.clone(),
        other,
        AcpAgent::OpenCode,
        "opencode-derived-child-rt",
        1,
    );

    // Start `cd <child_name> && touch marker` at `worktree_a`.
    let cmd = format!("cd {child_name} && touch marker");
    peer.send_update(json!({
        "sessionUpdate": "tool_call",
        "toolCallId": "oc-derived-child",
        "kind": "execute",
        "title": "Run command",
        "status": "in_progress",
        "rawInput": {
            "command": cmd,
            "cwd": worktree_a.to_string_lossy(),
        },
    }));

    // Turn 2 clears live keys; peer gate opens in `worktree_child` (`base_b/child`).
    peer.advance_turn(2);
    ordinary_launch_gate(&turn_child, &worktree_child, false);

    // Late cwd-only terminal (omitting `command`) names `base_b`; resolving the
    // retained `cd <child_name> && touch marker` command relative to `base_b`
    // MUST discover and fence `worktree_child` (`base_b/child`).
    peer.send_update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "oc-derived-child",
        "kind": "execute",
        "status": "completed",
        "rawInput": {
            "cwd": base_b.to_string_lossy(),
        },
    }));
    finish_run(&worktree_child, "passed", &"4".repeat(64));
    assert_carried_fence_custody(&turn_child, "ran a command there");
}

#[test]
fn opencode_late_command_without_cwd_ignores_later_unrelated_shell_move() {
    let (turn_b, worktree_b) = ordinary_carried_turn("reported-start-acp-shell-move-b");
    let worktree_a =
        create_synthetic_linked_worktree(&turn_b.root.join(".worktrees"), "wt-a-shell");
    let project_id = turn_b.record(|record| record.session.project_id.clone().unwrap());
    let other =
        create_test_project_session(&turn_b.state, Agent::OpenCode, &project_id, &worktree_a);
    let mut peer = AcpNotificationPeer::attached(
        turn_b.state.clone(),
        other,
        AcpAgent::OpenCode,
        "opencode-shell-move-rt",
        1,
    );

    // Start two commands in session workdir A without an explicit cwd: one
    // carrying its command text at start and one omitting command text so a
    // late frame can introduce a new command line without cwd.
    peer.send_update(json!({
        "sessionUpdate": "tool_call",
        "toolCallId": "oc-original-a",
        "kind": "execute",
        "title": "Run command",
        "status": "in_progress",
        "rawInput": { "command": "touch a.txt" },
    }));
    peer.send_update(json!({
        "sessionUpdate": "tool_call",
        "toolCallId": "oc-new-cmd-a",
        "kind": "execute",
        "title": "Run command",
        "status": "in_progress",
        "rawInput": {},
    }));

    // Rollover clears live keys; an unrelated command moves the session's shell
    // to worktree B before a peer opens a carried gate in B.
    peer.advance_turn(2);
    let cd_b = format!("cd {}", worktree_b.to_string_lossy());
    peer.send_update(json!({
        "sessionUpdate": "tool_call",
        "toolCallId": "oc-move-shell-b",
        "kind": "execute",
        "title": "Move shell",
        "status": "in_progress",
        "rawInput": { "command": cd_b },
    }));
    peer.send_update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "oc-move-shell-b",
        "kind": "execute",
        "status": "completed",
        "rawInput": { "command": cd_b },
    }));

    // Peer opens carried gate in B; late terminals for both `oc-original-a`
    // (repeating its original command without cwd) and `oc-new-cmd-a`
    // (supplying a new command line without cwd) MUST resolve relative to
    // their retained start placement in A and MUST NOT falsely fence B.
    ordinary_launch_gate(&turn_b, &worktree_b, false);
    peer.send_update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "oc-original-a",
        "kind": "execute",
        "status": "completed",
        "rawInput": { "command": "touch a.txt" },
    }));
    peer.send_update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "oc-new-cmd-a",
        "kind": "execute",
        "status": "completed",
        "rawInput": { "command": "touch b.txt" },
    }));
    assert_carried_gate_unfenced(&turn_b, &worktree_b);
}

#[test]
fn opencode_split_late_command_then_cwd_terminal_fences_derived_worktree() {
    let (turn_child, worktree_child) =
        ordinary_carried_turn("reported-start-acp-split-late-derived");
    let base_b = worktree_child
        .parent()
        .expect("worktree_child should have a parent directory")
        .to_path_buf();
    let child_name = worktree_child
        .file_name()
        .expect("worktree_child should have a file name")
        .to_string_lossy()
        .to_string();
    let worktree_a =
        create_synthetic_linked_worktree(&turn_child.root.join(".worktrees"), "wt-a-split");
    let project_id = turn_child.record(|record| record.session.project_id.clone().unwrap());
    let other =
        create_test_project_session(&turn_child.state, Agent::OpenCode, &project_id, &worktree_a);
    let mut peer = AcpNotificationPeer::attached(
        turn_child.state.clone(),
        other,
        AcpAgent::OpenCode,
        "opencode-split-late-rt",
        1,
    );

    // Start in `worktree_a` WITHOUT command text.
    peer.send_update(json!({
        "sessionUpdate": "tool_call",
        "toolCallId": "oc-split-late",
        "kind": "execute",
        "title": "Run command",
        "status": "in_progress",
        "rawInput": {
            "cwd": worktree_a.to_string_lossy(),
        },
    }));

    // Turn 2 rollover clears live keys.
    peer.advance_turn(2);

    // Late statusless update supplies ONLY the command line (no `cwd`).
    let cmd = format!("cd {child_name} && touch marker");
    peer.send_update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "oc-split-late",
        "kind": "execute",
        "rawInput": {
            "command": cmd,
        },
    }));

    // Peer opens carried gate in `worktree_child` (`base_b/<child_name>`).
    ordinary_launch_gate(&turn_child, &worktree_child, false);

    // Late cwd-only terminal names `base_b` (no `command`); resolving the
    // retained late placement command against `base_b` MUST discover and fence
    // `worktree_child`.
    peer.send_update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "oc-split-late",
        "kind": "execute",
        "status": "completed",
        "rawInput": {
            "cwd": base_b.to_string_lossy(),
        },
    }));
    finish_run(&worktree_child, "passed", &"4".repeat(64));
    assert_carried_fence_custody(&turn_child, "ran a command there");
}

#[test]
fn opencode_rollover_during_off_lock_resolution_does_not_fence_moved_shell() {
    let (turn_b, worktree_b) = ordinary_carried_turn("reported-start-acp-rollover-race-b");
    let worktree_a = create_synthetic_linked_worktree(&turn_b.root.join(".worktrees"), "wt-a-race");
    let project_id = turn_b.record(|record| record.session.project_id.clone().unwrap());
    let other =
        create_test_project_session(&turn_b.state, Agent::OpenCode, &project_id, &worktree_a);
    let mut peer = AcpNotificationPeer::attached(
        turn_b.state.clone(),
        other.clone(),
        AcpAgent::OpenCode,
        "opencode-rollover-race-rt",
        1,
    );

    // Start `oc-race-a` in worktree A without an explicit cwd.
    peer.send_update(json!({
        "sessionUpdate": "tool_call",
        "toolCallId": "oc-race-a",
        "kind": "execute",
        "title": "Run command",
        "status": "in_progress",
        "rawInput": { "command": "touch a.txt" },
    }));

    // While `oc-race-a` is still live in Turn 1, an unrelated command moves
    // the session's live shell position to worktree B.
    let cd_b = format!("cd {}", worktree_b.to_string_lossy());
    peer.send_update(json!({
        "sessionUpdate": "tool_call",
        "toolCallId": "oc-race-move-b",
        "kind": "execute",
        "title": "Move shell",
        "status": "in_progress",
        "rawInput": { "command": cd_b },
    }));
    peer.send_update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "oc-race-move-b",
        "kind": "execute",
        "status": "completed",
        "rawInput": { "command": cd_b },
    }));

    // Peer opens carried gate in B. Inject a deterministic Turn 2 rollover
    // right between off-lock placement resolution (when `oc-race-a` was still
    // live and `worktrees` saw the moved shell B) and the final apply lock.
    ordinary_launch_gate(&turn_b, &worktree_b, false);
    let hook_fired = Arc::new(AtomicBool::new(false));
    let hook_fired_clone = hook_fired.clone();
    let state_clone = turn_b.state.clone();
    let other_clone = other;
    let runtime_state_clone = peer.runtime_state.clone();
    TEST_BEFORE_DESCRIBE_APPLY_LOCK.with(|slot| {
        *slot.borrow_mut() = Some(Box::new(move || {
            advance_session_turn_generation(&state_clone, &other_clone, 2);
            runtime_state_clone
                .lock()
                .unwrap()
                .observation_turn_generation = Some(2);
            hook_fired_clone.store(true, Ordering::SeqCst);
        }));
    });

    peer.send_update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "oc-race-a",
        "kind": "execute",
        "status": "completed",
        "rawInput": { "command": "touch a.txt" },
    }));
    assert!(
        hook_fired.load(Ordering::SeqCst),
        "rollover hook must fire before final describe lock"
    );
    assert_carried_gate_unfenced(&turn_b, &worktree_b);
}

#[test]
fn late_placement_own_fence_scopes_to_uncovered_worktree() {
    // When start was already `unplaced: true` and the writer later carries a
    // gate in worktree C, a late cwd update naming worktree B must NOT fence
    // the writer's own carried gate in C (only B is uncovered and
    // `uncovered_unplaced` is false).
    let (turn_c, worktree_c) =
        ordinary_carried_turn_for("reported-start-own-fence-c", Agent::OpenCode);
    let worktree_b = create_synthetic_linked_worktree(&turn_c.root.join(".worktrees"), "wt-b-own");
    let (runtime_token, turn1_gen) = turn_c.record(|record| {
        (
            record
                .runtime
                .runtime_token()
                .expect("OpenCode carried turn should attach an ACP runtime"),
            record.active_turn_generation,
        )
    });
    let mut peer = AcpNotificationPeer::unattached_with_token(
        turn_c.state.clone(),
        turn_c.session_id.clone(),
        AcpAgent::OpenCode,
        runtime_token,
        turn1_gen,
    );

    // Start a command whose dynamic `cd "$TARGET"` marks placement `unplaced`.
    peer.send_update(json!({
        "sessionUpdate": "tool_call",
        "toolCallId": "oc-unplaced-start",
        "kind": "execute",
        "title": "Run command",
        "status": "in_progress",
        "rawInput": { "command": "cd \"$TARGET\" && touch x" },
    }));

    // Move to Turn 2 (live key lost), then launch the session's own carried
    // gate in worktree C.
    let _ = turn_c.finish();
    turn_c.begin("Turn 2 for own carried gate.");
    let turn2_gen = turn_c.record(|record| record.active_turn_generation);
    peer.runtime_state
        .lock()
        .unwrap()
        .observation_turn_generation = Some(turn2_gen);
    ordinary_launch_gate(&turn_c, &worktree_c, false);

    // Late cwd-only update names worktree B: `uncovered_worktrees = [B]` and
    // `uncovered_unplaced = false` (start was already unplaced), so the own
    // carried gate in C must remain unfenced.
    peer.send_update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "oc-unplaced-start",
        "kind": "execute",
        "status": "completed",
        "rawInput": { "cwd": worktree_b.to_string_lossy() },
    }));
    assert_carried_gate_unfenced(&turn_c, &worktree_c);
}

#[test]
fn reported_start_placement_bounds_overflow_and_releases_on_settlement() {
    // Per-entry protected worktrees and late placement commands are bounded at
    // ENGRAM_REPORTED_START_PROTECTED_WORKTREE_LIMIT with conservative overflow
    // and released immediately on Settled or Ambiguous.
    let mut starts = EngramReportedCommandStarts::default();
    let rt = RuntimeToken::Acp("bound-placement-rt".to_owned());
    starts.note_start(
        "sess-bound",
        Agent::OpenCode,
        Some(rt.clone()),
        "cmd-bounded",
        Some("cmd-bounded"),
        1,
        Some("touch x"),
        false,
        false,
        None,
        vec![Some("wt-0".to_owned())],
        false,
        None,
        None,
        None,
    );
    for idx in 1..=(ENGRAM_REPORTED_START_PROTECTED_WORKTREE_LIMIT + 4) {
        let wt = Some(format!("wt-{idx}"));
        starts.record_protected_write_worktrees(
            "sess-bound",
            Agent::OpenCode,
            Some(&rt),
            "cmd-bounded",
            &[wt],
            false,
            None,
        );
        let late_cmd = format!("cd child-{idx} && touch x");
        starts.record_late_placement_evidence(
            "sess-bound",
            Agent::OpenCode,
            Some(&rt),
            "cmd-bounded",
            Some(&late_cmd),
            None,
        );
    }
    assert_eq!(
        starts.entry_protected_worktree_count(
            "sess-bound",
            Agent::OpenCode,
            Some(&rt),
            "cmd-bounded",
        ),
        Some(ENGRAM_REPORTED_START_PROTECTED_WORKTREE_LIMIT),
        "protected worktrees must stay bounded at cap"
    );
    let late_context = starts
        .unsettled_late_placement_context("sess-bound", Agent::OpenCode, Some(&rt), "cmd-bounded")
        .expect("unsettled entry must expose bounded late placement context");
    assert_eq!(
        late_context.late_placement_commands.len(),
        ENGRAM_REPORTED_START_PROTECTED_WORKTREE_LIMIT,
        "late placement commands must stay bounded at cap"
    );
    assert!(
        late_context.late_placement_commands_overflowed,
        "exceeding late placement command cap must latch conservative overflow"
    );
    let late_input = late_context
        .late_placement_input(Some("wt-b"), None, "wt-a")
        .expect("explicit cwd must produce late placement input");
    assert!(
        late_input.overflowed,
        "overflowed late command history must surface conservative overflow on cwd-only resolution"
    );
    // An overflowed worktree past the cap is conservatively treated as uncovered.
    let overflow_wt = Some(format!(
        "wt-{}",
        ENGRAM_REPORTED_START_PROTECTED_WORKTREE_LIMIT + 1
    ));
    assert_eq!(
        starts.uncovered_write_worktrees(
            "sess-bound",
            Agent::OpenCode,
            Some(&rt),
            "cmd-bounded",
            std::slice::from_ref(&overflow_wt),
            false,
        ),
        Some((vec![overflow_wt], false)),
        "overflowed worktree must remain conservatively uncovered"
    );
    // Settling immediately drops retained placement data.
    assert!(starts.observe_finish(
        "sess-bound",
        Agent::OpenCode,
        Some(rt.clone()),
        Some("cmd-bounded"),
        Some("touch x"),
        false,
        None,
        false,
        true,
    ));
    assert_eq!(
        starts.entry_protected_worktree_count(
            "sess-bound",
            Agent::OpenCode,
            Some(&rt),
            "cmd-bounded",
        ),
        None,
        "settled entry must release retained placement state"
    );

    // Ambiguous transition also immediately drops retained placement data.
    starts.note_start(
        "sess-bound",
        Agent::OpenCode,
        Some(rt.clone()),
        "cmd-ambig",
        Some("cmd-ambig"),
        1,
        Some("touch x"),
        false,
        false,
        None,
        vec![Some("wt-0".to_owned())],
        false,
        None,
        None,
        None,
    );
    starts.note_start(
        "sess-bound",
        Agent::OpenCode,
        Some(rt.clone()),
        "cmd-ambig",
        Some("cmd-ambig"),
        1,
        Some("touch x"),
        true,
        false,
        None,
        Vec::new(),
        false,
        None,
        None,
        None,
    );
    assert_eq!(
        starts.entry_protected_worktree_count(
            "sess-bound",
            Agent::OpenCode,
            Some(&rt),
            "cmd-ambig",
        ),
        None,
        "ambiguous entry must release retained placement state"
    );
}

struct LiveCwdDerivedFixture {
    turn_child: EOCheckedTurn,
    worktree_child: PathBuf,
    base_b: PathBuf,
    worktree_a: PathBuf,
    project_id: String,
    derived_cmd: String,
    expected_child_key: String,
    expected_a_key: String,
    peer: AcpNotificationPeer,
}

fn run_live_statusless_cwd_only_before_rollover(fx: &mut LiveCwdDerivedFixture) {
    // Start `cd <child_name> && touch marker` in `worktree_a` while Turn 1 is live.
    fx.peer.send_update(json!({
        "sessionUpdate": "tool_call",
        "toolCallId": "oc-live-cwd-derived",
        "kind": "execute",
        "title": "Run command",
        "status": "in_progress",
        "rawInput": {
            "command": fx.derived_cmd,
            "cwd": fx.worktree_a.to_string_lossy(),
        },
    }));

    // Peer opens carried gate in independent `worktree_child` (`base_b/<child_name>`).
    // Before the cwd-only update, `worktree_child` is untouched and unfenced.
    ordinary_launch_gate(&fx.turn_child, &fx.worktree_child, false);
    fx.turn_child.record(|record| {
        assert_eq!(record.engram.carried_checks.len(), 1);
        assert!(
            record.engram.carried_checks[0].fence.is_none(),
            "start in worktree_a must not pre-fence worktree_child"
        );
    });

    // While STILL LIVE in Turn 1, send statusless cwd-only update naming `base_b`
    // (no `command`). The host must merge `late_retained_worktrees` for this
    // confirmed open entry so `worktree_child` is fenced and tracked BEFORE rollover.
    fx.peer.send_update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "oc-live-cwd-derived",
        "kind": "execute",
        "rawInput": {
            "cwd": fx.base_b.to_string_lossy(),
        },
    }));

    // Assert BEFORE rollover that `worktree_child` is already fenced AND active
    // execution tracking preserves both prior places and derived `worktree_child`
    // without duplicates.
    fx.turn_child.record(|record| {
        assert_eq!(record.engram.carried_checks.len(), 1);
        let fence = record.engram.carried_checks[0].fence.as_deref();
        assert!(
            fence.is_some_and(|line| line.contains("ran a command there")),
            "live cwd-only update must fence derived worktree_child before rollover, got: {fence:?}"
        );
    });
    let tracked = fx
        .peer
        .running_worktrees("oc-live-cwd-derived")
        .expect("oc-live-cwd-derived must stay tracked in running_command_worktrees");
    assert!(
        tracked.contains(&Some(fx.expected_child_key.clone())),
        "active tracking must include derived worktree_child before rollover: {tracked:?}"
    );
    assert!(
        tracked.contains(&Some(fx.expected_a_key.clone())),
        "active tracking must retain prior worktree_a: {tracked:?}"
    );
    let child_occurrences = tracked
        .iter()
        .filter(|wt| wt.as_deref() == Some(fx.expected_child_key.as_str()))
        .count();
    assert_eq!(
        child_occurrences, 1,
        "merged active worktrees must not duplicate derived worktree_child: {tracked:?}"
    );

    // Rollover to Turn 2 clears live keys, then terminal supplies only `command`
    // (no `cwd`). `worktree_child` must still complete fenced.
    fx.peer.advance_turn(2);
    fx.peer.send_update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "oc-live-cwd-derived",
        "kind": "execute",
        "status": "completed",
        "rawInput": {
            "command": fx.derived_cmd,
        },
    }));
    finish_run(&fx.worktree_child, "passed", &"4".repeat(64));
    assert_carried_fence_custody(&fx.turn_child, "ran a command there");
}

fn run_live_cwd_within_worktree_a_positive_control(fx: &mut LiveCwdDerivedFixture) {
    // Positive control 1: live cwd-only update within `worktree_a` + rollover +
    // matching terminal leaves peer gate in `worktree_child` unfenced.
    reopen_peer_gate_turn(&fx.turn_child);
    fx.peer.send_update(json!({
        "sessionUpdate": "tool_call",
        "toolCallId": "oc-live-match-a",
        "kind": "execute",
        "title": "Run command",
        "status": "in_progress",
        "rawInput": {
            "command": "touch ok-a",
            "cwd": fx.worktree_a.to_string_lossy(),
        },
    }));
    ordinary_launch_gate(&fx.turn_child, &fx.worktree_child, false);
    fx.peer.send_update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "oc-live-match-a",
        "kind": "execute",
        "rawInput": {
            "cwd": fx.worktree_a.to_string_lossy(),
        },
    }));
    fx.peer.advance_turn(3);
    fx.peer.send_update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "oc-live-match-a",
        "kind": "execute",
        "status": "completed",
        "rawInput": {
            "command": "touch ok-a",
        },
    }));
    assert_carried_gate_unfenced(&fx.turn_child, &fx.worktree_child);
}

fn run_covered_child_and_unreported_controls(fx: &LiveCwdDerivedFixture) -> AcpNotificationPeer {
    // Positive control 2 & Negative control on a peer OpenCode session whose
    // workdir is `worktree_child` so `UnreportedCommand` overlaps `turn_child`:
    let other_child = create_test_project_session(
        &fx.turn_child.state,
        Agent::OpenCode,
        &fx.project_id,
        &fx.worktree_child,
    );
    let mut ctrl_peer = AcpNotificationPeer::attached(
        fx.turn_child.state.clone(),
        other_child,
        AcpAgent::OpenCode,
        "opencode-live-cwd-ctrl-rt",
        1,
    );

    // Positive control 2: reported start already covering `worktree_child` before
    // the peer gate opens settles cleanly across rollover without false fencing.
    reopen_peer_gate_turn(&fx.turn_child);
    ctrl_peer.send_update(json!({
        "sessionUpdate": "tool_call",
        "toolCallId": "oc-covered-child",
        "kind": "execute",
        "title": "Run command",
        "status": "in_progress",
        "rawInput": {
            "command": "touch ok-child",
            "cwd": fx.worktree_child.to_string_lossy(),
        },
    }));
    ctrl_peer.advance_turn(2);
    ordinary_launch_gate(&fx.turn_child, &fx.worktree_child, false);
    ctrl_peer.send_update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "oc-covered-child",
        "kind": "execute",
        "status": "completed",
        "rawInput": {
            "command": "touch ok-child",
            "cwd": fx.worktree_child.to_string_lossy(),
        },
    }));
    assert_carried_gate_unfenced(&fx.turn_child, &fx.worktree_child);

    // Negative control: truly unreported start in `worktree_child` still fences
    // with UnreportedCommand custody.
    reopen_peer_gate_turn(&fx.turn_child);
    ordinary_launch_gate(&fx.turn_child, &fx.worktree_child, false);
    ctrl_peer.send_update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "oc-never-started",
        "kind": "execute",
        "status": "completed",
        "rawInput": {
            "command": "touch unreported",
            "cwd": fx.worktree_child.to_string_lossy(),
        },
    }));
    finish_run(&fx.worktree_child, "passed", &"5".repeat(64));
    assert_carried_fence_custody(
        &fx.turn_child,
        "ran a command there whose start TermAl was not told",
    );
    ctrl_peer
}

fn run_describe_apply_lock_uncertainty_guard(fx: &mut LiveCwdDerivedFixture) {
    // Uncertainty / successor guard control: if a conflicting start makes the
    // entry ambiguous between off-lock resolution and the final apply lock,
    // the old command's derived worktree must NOT be attributed to the key.
    reopen_peer_gate_turn(&fx.turn_child);
    fx.peer.send_update(json!({
        "sessionUpdate": "tool_call",
        "toolCallId": "oc-uncertain-guard",
        "kind": "execute",
        "title": "Run command",
        "status": "in_progress",
        "rawInput": {
            "command": fx.derived_cmd,
            "cwd": fx.worktree_a.to_string_lossy(),
        },
    }));
    ordinary_launch_gate(&fx.turn_child, &fx.worktree_child, false);
    let hook_fired = Arc::new(AtomicBool::new(false));
    let hook_fired_clone = hook_fired.clone();
    let state_clone = fx.turn_child.state.clone();
    let other_clone = fx.peer.session_id.clone();
    let runtime_token_clone = fx.peer.runtime_token.clone();
    let worktree_a_clone = fx.worktree_a.clone();
    TEST_BEFORE_DESCRIBE_APPLY_LOCK.with(|slot| {
        *slot.borrow_mut() = Some(Box::new(move || {
            let mut inner = state_clone.inner.lock().unwrap();
            inner.engram_reported_command_starts.note_start(
                &other_clone,
                Agent::OpenCode,
                Some(runtime_token_clone),
                "oc-uncertain-guard",
                Some("oc-uncertain-guard"),
                3,
                Some("touch successor"),
                true,
                false,
                None,
                vec![Some(engram_worktree_root(&worktree_a_clone))],
                false,
                Some(&worktree_a_clone.to_string_lossy()),
                None,
                None,
            );
            hook_fired_clone.store(true, Ordering::SeqCst);
        }));
    });
    fx.peer.send_update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "oc-uncertain-guard",
        "kind": "execute",
        "rawInput": {
            "cwd": fx.base_b.to_string_lossy(),
        },
    }));
    assert!(
        hook_fired.load(Ordering::SeqCst),
        "uncertainty guard hook must fire before final describe lock"
    );
    assert_carried_gate_unfenced(&fx.turn_child, &fx.worktree_child);
}

fn run_live_in_progress_cwd_only_before_rollover(fx: &mut LiveCwdDerivedFixture) {
    // Scenario B (status-bearing ACP `in_progress` cwd-only update before rollover):
    // routes through `command_started_in_at`, must merge retained command-derived
    // `worktree_child` before rollover for both fencing and active tracking.
    fx.peer.advance_turn(4);
    reopen_peer_gate_turn(&fx.turn_child);
    fx.peer.send_update(json!({
        "sessionUpdate": "tool_call",
        "toolCallId": "oc-live-in-progress-cwd",
        "kind": "execute",
        "title": "Run command",
        "status": "in_progress",
        "rawInput": {
            "command": fx.derived_cmd,
            "cwd": fx.worktree_a.to_string_lossy(),
        },
    }));
    ordinary_launch_gate(&fx.turn_child, &fx.worktree_child, false);
    fx.turn_child.record(|record| {
        assert!(
            record.engram.carried_checks[0].fence.is_none(),
            "start in worktree_a must not pre-fence worktree_child before in_progress cwd update"
        );
    });
    fx.peer.send_update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "oc-live-in-progress-cwd",
        "kind": "execute",
        "status": "in_progress",
        "rawInput": {
            "cwd": fx.base_b.to_string_lossy(),
        },
    }));
    fx.turn_child.record(|record| {
        let fence = record.engram.carried_checks[0].fence.as_deref();
        assert!(
            fence.is_some_and(|line| line.contains("ran a command there")),
            "in_progress cwd-only update must fence derived worktree_child before rollover, got: {fence:?}"
        );
    });
    let tracked = fx
        .peer
        .running_worktrees("oc-live-in-progress-cwd")
        .expect("oc-live-in-progress-cwd must stay tracked in running_command_worktrees");
    assert!(
        tracked.contains(&Some(fx.expected_child_key.clone())),
        "active tracking must include derived worktree_child on in_progress cwd update: {tracked:?}"
    );
    assert!(
        tracked.contains(&Some(fx.expected_a_key.clone())),
        "active tracking must retain prior worktree_a on in_progress cwd update: {tracked:?}"
    );
    assert_eq!(
        tracked
            .iter()
            .filter(|wt| wt.as_deref() == Some(fx.expected_child_key.as_str()))
            .count(),
        1,
        "merged active worktrees must not duplicate derived worktree_child: {tracked:?}"
    );
    fx.peer.advance_turn(5);
    fx.peer.send_update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "oc-live-in-progress-cwd",
        "kind": "execute",
        "status": "completed",
        "rawInput": {
            "command": fx.derived_cmd,
        },
    }));
    finish_run(&fx.worktree_child, "passed", &"6".repeat(64));
    assert_carried_fence_custody(&fx.turn_child, "ran a command there");
}

fn run_live_statusless_cwd_then_command_before_rollover(fx: &mut LiveCwdDerivedFixture) {
    // Scenario C (cwd-before-command order on unbound OpenCode session, statusless):
    // Start in `worktree_a` without command text, send statusless cwd-only update
    // naming `base_b`, then send statusless command-only update supplying `derived_cmd`.
    // Must resolve `derived_cmd` against retained `base_b` before rollover.
    reopen_peer_gate_turn(&fx.turn_child);
    fx.peer.send_update(json!({
        "sessionUpdate": "tool_call",
        "toolCallId": "oc-live-cwd-then-cmd",
        "kind": "execute",
        "title": "Run command",
        "status": "in_progress",
        "rawInput": {
            "cwd": fx.worktree_a.to_string_lossy(),
        },
    }));
    fx.peer.send_update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "oc-live-cwd-then-cmd",
        "kind": "execute",
        "rawInput": {
            "cwd": fx.base_b.to_string_lossy(),
        },
    }));
    ordinary_launch_gate(&fx.turn_child, &fx.worktree_child, false);
    fx.turn_child.record(|record| {
        assert!(
            record.engram.carried_checks[0].fence.is_none(),
            "cwd-only update to base_b without command must not pre-fence worktree_child"
        );
    });
    fx.peer.send_update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "oc-live-cwd-then-cmd",
        "kind": "execute",
        "rawInput": {
            "command": fx.derived_cmd,
        },
    }));
    fx.turn_child.record(|record| {
        let fence = record.engram.carried_checks[0].fence.as_deref();
        assert!(
            fence.is_some_and(|line| line.contains("ran a `cd` command") && line.contains("there")),
            "live command-only update must use retained cwd base_b to fence worktree_child before rollover, got: {fence:?}"
        );
    });
    let tracked = fx
        .peer
        .running_worktrees("oc-live-cwd-then-cmd")
        .expect("oc-live-cwd-then-cmd must stay tracked in running_command_worktrees");
    assert!(
        tracked.contains(&Some(fx.expected_child_key.clone())),
        "active tracking must include derived worktree_child on command-only update: {tracked:?}"
    );
    assert!(
        tracked.contains(&Some(fx.expected_a_key.clone())),
        "active tracking must retain prior worktree_a on command-only update: {tracked:?}"
    );
    fx.peer.advance_turn(6);
    fx.peer.send_update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "oc-live-cwd-then-cmd",
        "kind": "execute",
        "status": "completed",
        "rawInput": {
            "command": fx.derived_cmd,
        },
    }));
    finish_run(&fx.worktree_child, "passed", &"7".repeat(64));
    assert_carried_fence_custody(&fx.turn_child, "ran a `cd` command");
}

fn run_live_in_progress_cwd_then_command_before_rollover(fx: &mut LiveCwdDerivedFixture) {
    // Scenario D (cwd-before-command order via status-bearing `in_progress` updates
    // on unbound OpenCode session):
    reopen_peer_gate_turn(&fx.turn_child);
    fx.peer.send_update(json!({
        "sessionUpdate": "tool_call",
        "toolCallId": "oc-live-in-progress-cwd-then-cmd",
        "kind": "execute",
        "title": "Run command",
        "status": "in_progress",
        "rawInput": {
            "cwd": fx.worktree_a.to_string_lossy(),
        },
    }));
    fx.peer.send_update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "oc-live-in-progress-cwd-then-cmd",
        "kind": "execute",
        "status": "in_progress",
        "rawInput": {
            "cwd": fx.base_b.to_string_lossy(),
        },
    }));
    ordinary_launch_gate(&fx.turn_child, &fx.worktree_child, false);
    fx.peer.send_update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "oc-live-in-progress-cwd-then-cmd",
        "kind": "execute",
        "status": "in_progress",
        "rawInput": {
            "command": fx.derived_cmd,
        },
    }));
    fx.turn_child.record(|record| {
        let fence = record.engram.carried_checks[0].fence.as_deref();
        assert!(
            fence.is_some_and(|line| line.contains("ran a `cd` command") && line.contains("there")),
            "in_progress command-only update must use retained cwd base_b to fence worktree_child before rollover, got: {fence:?}"
        );
    });
    let tracked = fx
        .peer
        .running_worktrees("oc-live-in-progress-cwd-then-cmd")
        .expect("oc-live-in-progress-cwd-then-cmd must stay tracked in running_command_worktrees");
    assert!(
        tracked.contains(&Some(fx.expected_child_key.clone())),
        "active tracking must include derived worktree_child on in_progress command-only update: {tracked:?}"
    );
    assert!(
        tracked.contains(&Some(fx.expected_a_key.clone())),
        "active tracking must retain prior worktree_a on in_progress command-only update: {tracked:?}"
    );
    fx.peer.advance_turn(7);
    fx.peer.send_update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "oc-live-in-progress-cwd-then-cmd",
        "kind": "execute",
        "status": "completed",
        "rawInput": {
            "command": fx.derived_cmd,
        },
    }));
    finish_run(&fx.worktree_child, "passed", &"8".repeat(64));
    assert_carried_fence_custody(&fx.turn_child, "ran a `cd` command");
}

fn run_evicted_in_progress_cwd_only_reinstatement(fx: &mut LiveCwdDerivedFixture) {
    // Scenario E (worktree-evicted unbound OpenCode `in_progress` cwd-only
    // continuation): start pending `derived_cmd` in `worktree_a`, evict its
    // live worktree slot via pre-limit seeding + 1 real overflow frame, then
    // send status-bearing `in_progress` with only `cwd: base_b`. The host must
    // merge retained `worktree_child` when restoring the slot, fencing the peer
    // gate and tracking `worktree_child` before terminal delivery.
    reopen_peer_gate_turn(&fx.turn_child);
    fx.peer.send_update(json!({
        "sessionUpdate": "tool_call",
        "toolCallId": "oc-evicted-in-progress-cwd",
        "kind": "execute",
        "title": "Run command",
        "status": "pending",
        "rawInput": {
            "command": fx.derived_cmd,
            "cwd": fx.worktree_a.to_string_lossy(),
        },
    }));
    seed_running_worktrees_for_eviction(
        &fx.turn_child.state,
        &fx.peer.session_id,
        &["oc-evicted-in-progress-cwd"],
        "oc-evicted-cwd-pad",
    );
    fx.peer.send_update(json!({
        "sessionUpdate": "tool_call",
        "toolCallId": "oc-evicted-cwd-trigger",
        "kind": "execute",
        "title": "Run command",
        "status": "pending",
        "rawInput": { "command": "git status" },
    }));
    assert!(
        fx.peer
            .running_worktrees("oc-evicted-in-progress-cwd")
            .is_none(),
        "target must be evicted from running_command_worktrees before in_progress cwd update"
    );
    ordinary_launch_gate(&fx.turn_child, &fx.worktree_child, false);
    fx.peer.send_update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "oc-evicted-in-progress-cwd",
        "kind": "execute",
        "status": "in_progress",
        "rawInput": {
            "cwd": fx.base_b.to_string_lossy(),
        },
    }));
    fx.turn_child.record(|record| {
        let fence = record.engram.carried_checks[0].fence.as_deref();
        assert!(
            fence.is_some_and(|line| line.contains("ran a command there")),
            "evicted in_progress cwd-only update must fence derived worktree_child before terminal, got: {fence:?}"
        );
    });
    let tracked = fx
        .peer
        .running_worktrees("oc-evicted-in-progress-cwd")
        .expect("evicted in_progress update must restore running_command_worktrees slot");
    assert!(
        tracked.contains(&Some(fx.expected_child_key.clone())),
        "restored slot must track derived worktree_child before terminal: {tracked:?}"
    );
    fx.peer.advance_turn(8);
    fx.peer.send_update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "oc-evicted-in-progress-cwd",
        "kind": "execute",
        "status": "completed",
        "rawInput": {
            "command": fx.derived_cmd,
        },
    }));
    finish_run(&fx.worktree_child, "passed", &"9".repeat(64));
    assert_carried_fence_custody(&fx.turn_child, "ran a command there");
}

fn run_evicted_in_progress_same_command_and_status_only_reinstatement(
    fx: &mut LiveCwdDerivedFixture,
) {
    // Scenario E2 (worktree-evicted `in_progress` with UNCHANGED command and NO
    // `cwd`) and E3 (worktree-evicted status-only `in_progress` with NO
    // `rawInput`): start pending `"touch from-child"` in `worktree_child` (not
    // `session.workdir`), evict its slot, then deliver `in_progress` without a
    // new `cwd` or command change. Restoring `LiveOwner` must restore
    // `worktree_child` into BOTH immediate overlap fencing AND
    // `running_command_worktrees`, protecting both an already-open peer check
    // on `worktree_child` and a NEW peer check opened AFTER reinstatement
    // (before terminal).
    for (id, pad_prefix, trigger_id, run_sha_a, in_progress_update) in [
        (
            "oc-evicted-in-progress-same-cmd",
            "oc-evicted-same-cmd-pad",
            "oc-evicted-same-cmd-trigger",
            "a",
            json!({
                "sessionUpdate": "tool_call_update",
                "toolCallId": "oc-evicted-in-progress-same-cmd",
                "kind": "execute",
                "status": "in_progress",
                "rawInput": {
                    "command": "touch from-child",
                },
            }),
        ),
        (
            "oc-evicted-in-progress-status-only",
            "oc-evicted-status-only-pad",
            "oc-evicted-status-only-trigger",
            "c",
            json!({
                "sessionUpdate": "tool_call_update",
                "toolCallId": "oc-evicted-in-progress-status-only",
                "kind": "execute",
                "status": "in_progress",
            }),
        ),
    ] {
        reopen_peer_gate_turn(&fx.turn_child);
        fx.peer.send_update(json!({
            "sessionUpdate": "tool_call",
            "toolCallId": id,
            "kind": "execute",
            "title": "Run command",
            "status": "pending",
            "rawInput": {
                "command": "touch from-child",
                "cwd": fx.worktree_child.to_string_lossy(),
            },
        }));
        seed_running_worktrees_for_eviction(
            &fx.turn_child.state,
            &fx.peer.session_id,
            &[id],
            pad_prefix,
        );
        fx.peer.send_update(json!({
            "sessionUpdate": "tool_call",
            "toolCallId": trigger_id,
            "kind": "execute",
            "title": "Run command",
            "status": "pending",
            "rawInput": { "command": "git status" },
        }));
        assert!(
            fx.peer.running_worktrees(id).is_none(),
            "{id}: target must be evicted before in_progress reinstatement"
        );
        // Peer check open BEFORE reinstatement must be fenced immediately on
        // reinstatement (before terminal).
        ordinary_launch_gate(&fx.turn_child, &fx.worktree_child, false);
        fx.peer.send_update(in_progress_update);
        fx.turn_child.record(|record| {
            let fence = record.engram.carried_checks[0].fence.as_deref();
            assert!(
                fence.is_some(),
                "{id}: evicted in_progress reinstatement must fence worktree_child before terminal, got: {fence:?}"
            );
        });
        let tracked = fx
            .peer
            .running_worktrees(id)
            .expect("evicted in_progress update must restore running_command_worktrees slot");
        assert!(
            tracked.contains(&Some(fx.expected_child_key.clone())),
            "{id}: restored running_command_worktrees slot must include worktree_child before terminal: {tracked:?}"
        );
        finish_run(&fx.worktree_child, "passed", &run_sha_a.repeat(64));
        assert_carried_fence_custody(&fx.turn_child, "ran a");
        // A NEW peer check launched on `worktree_child` while `other` is active
        // AFTER reinstatement (and BEFORE terminal) must be refused at launch
        // because `running_command_worktrees` now carries `worktree_child`.
        {
            let mut inner = fx.turn_child.state.inner.lock().unwrap();
            let index = inner.find_session_index(&fx.peer.session_id).unwrap();
            inner.sessions[index].session.status = SessionStatus::Active;
            let peer_index = inner.find_session_index(&fx.turn_child.session_id).unwrap();
            let cause = engram_other_writer_cause_cached(
                &mut inner,
                peer_index,
                &fx.worktree_child.to_string_lossy(),
            );
            assert!(
                cause
                    .as_deref()
                    .is_some_and(|line| line.contains("runs a command in it")),
                "{id}: active reinstated command must block new peer check on worktree_child, got: {cause:?}"
            );
            inner.sessions[index].session.status = SessionStatus::Idle;
        }
        // Clean up the reinstated command before the next sub-scenario.
        fx.peer.send_update(json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": id,
            "kind": "execute",
            "status": "completed",
            "rawInput": {
                "command": "touch from-child",
            },
        }));
    }
}

fn run_in_progress_start_resolution_uncertainty_guard(fx: &mut LiveCwdDerivedFixture) {
    // Lock-2 `acp_progress_uncertain == true` guard on status-bearing
    // `in_progress` cwd-only update: keep `runtime_state.observation_turn_generation`
    // at 8 (matching the still-`Open` entry) while advancing the session's
    // `active_turn_generation` to 9 between off-lock resolution and Lock 2, so
    // `confirm_live_continuation_target` returns false (`acp_progress_retained_confirmed
    // == false`) while `has_open_acp_progress_continuation_start` remains true
    // (`acp_progress_uncertain == true`). Lock 2 must neither merge the
    // invalidated snapshot nor mark `base_b` covered, so a subsequent retained
    // terminal naming `base_b` still fences `worktree_child`.
    reopen_peer_gate_turn(&fx.turn_child);
    fx.peer.send_update(json!({
        "sessionUpdate": "tool_call",
        "toolCallId": "oc-in-progress-uncertain",
        "kind": "execute",
        "title": "Run command",
        "status": "in_progress",
        "rawInput": {
            "command": fx.derived_cmd,
            "cwd": fx.worktree_a.to_string_lossy(),
        },
    }));
    ordinary_launch_gate(&fx.turn_child, &fx.worktree_child, false);
    let start_hook_fired = Arc::new(AtomicBool::new(false));
    let start_hook_fired_clone = start_hook_fired.clone();
    let state_clone = fx.turn_child.state.clone();
    let other_clone = fx.peer.session_id.clone();
    TEST_ENGRAM_AFTER_START_RESOLUTION.with(|slot| {
        *slot.borrow_mut() = Some(Box::new(move || {
            let mut inner = state_clone.inner.lock().unwrap();
            let index = inner.find_session_index(&other_clone).unwrap();
            inner.sessions[index].active_turn_generation = 9;
            start_hook_fired_clone.store(true, Ordering::SeqCst);
        }));
    });
    fx.peer.send_update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "oc-in-progress-uncertain",
        "kind": "execute",
        "status": "in_progress",
        "rawInput": {
            "cwd": fx.base_b.to_string_lossy(),
        },
    }));
    assert!(
        start_hook_fired.load(Ordering::SeqCst),
        "start resolution uncertainty hook must fire before final start lock"
    );
    fx.turn_child.record(|record| {
        assert_eq!(
            record.engram.carried_checks[0].fence, None,
            "uncertain in_progress cwd-only update must not merge invalidated snapshot"
        );
    });
    {
        let inner = fx.turn_child.state.inner.lock().unwrap();
        let base_b_key = Some(engram_worktree_root(&fx.base_b));
        assert_eq!(
            inner
                .engram_reported_command_starts
                .uncovered_write_worktrees(
                    &fx.peer.session_id,
                    Agent::OpenCode,
                    Some(&fx.peer.runtime_token),
                    "oc-in-progress-uncertain",
                    std::slice::from_ref(&base_b_key),
                    false,
                ),
            Some((vec![base_b_key], false)),
            "acp_progress_uncertain must suppress marking base_b covered"
        );
    }
    {
        let mut inner = fx.turn_child.state.inner.lock().unwrap();
        let index = inner.find_session_index(&fx.peer.session_id).unwrap();
        engram_note_turn_started(&mut inner, index);
    }
    fx.peer
        .runtime_state
        .lock()
        .unwrap()
        .observation_turn_generation = Some(9);
    fx.peer.send_update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "oc-in-progress-uncertain",
        "kind": "execute",
        "status": "completed",
        "rawInput": {
            "cwd": fx.base_b.to_string_lossy(),
        },
    }));
    finish_run(&fx.worktree_child, "passed", &"a".repeat(64));
    assert_carried_fence_custody(&fx.turn_child, "ran a command there");
}

#[test]
fn opencode_live_cwd_only_update_before_rollover_fences_derived_worktree_and_preserves_controls() {
    // Shared single-fixture scenario map (1 `ordinary_carried_turn`, 2 `ParkedProcess::spawn`):
    // - Scenario A (gen 1 -> 2): `run_live_statusless_cwd_only_before_rollover`
    // - Positive control 1 (gen 2 -> 3): `run_live_cwd_within_worktree_a_positive_control`
    // - Positive control 2 + Negative control (2nd peer, gen 1 -> 2): `run_covered_child_and_unreported_controls`
    // - Lock-2 describe uncertainty guard (gen 3, `TEST_BEFORE_DESCRIBE_APPLY_LOCK`): `run_describe_apply_lock_uncertainty_guard`
    // - Scenario B (gen 4 -> 5): `run_live_in_progress_cwd_only_before_rollover`
    // - Scenario C (gen 5 -> 6): `run_live_statusless_cwd_then_command_before_rollover`
    // - Scenario D (gen 6 -> 7): `run_live_in_progress_cwd_then_command_before_rollover`
    // - Scenario E (gen 7 -> 8): `run_evicted_in_progress_cwd_only_reinstatement`
    // - Scenarios E2 & E3 (gen 8): `run_evicted_in_progress_same_command_and_status_only_reinstatement`
    // - Lock-2 `in_progress` uncertainty guard (gen 8 -> 9, `TEST_ENGRAM_AFTER_START_RESOLUTION`): `run_in_progress_start_resolution_uncertainty_guard`
    let (turn_child, worktree_child) = ordinary_carried_turn("reported-start-acp-live-cwd-derived");
    let base_b = worktree_child
        .parent()
        .expect("worktree_child should have a parent directory")
        .to_path_buf();
    let child_name = worktree_child
        .file_name()
        .expect("worktree_child should have a directory name")
        .to_string_lossy()
        .to_string();
    let worktree_a =
        create_synthetic_linked_worktree(&turn_child.root.join(".worktrees"), "wt-a-live-cwd");
    let project_id = turn_child.record(|record| record.session.project_id.clone().unwrap());
    let other =
        create_test_project_session(&turn_child.state, Agent::OpenCode, &project_id, &worktree_a);
    let peer = AcpNotificationPeer::attached(
        turn_child.state.clone(),
        other,
        AcpAgent::OpenCode,
        "opencode-live-cwd-rt",
        1,
    );
    let expected_child_key = engram_worktree_root(&worktree_child);
    let expected_a_key = engram_worktree_root(&worktree_a);
    let mut fx = LiveCwdDerivedFixture {
        turn_child,
        worktree_child,
        base_b,
        worktree_a,
        project_id,
        derived_cmd: format!("cd {child_name} && touch marker"),
        expected_child_key,
        expected_a_key,
        peer,
    };

    run_live_statusless_cwd_only_before_rollover(&mut fx);
    run_live_cwd_within_worktree_a_positive_control(&mut fx);
    let _ctrl_peer = run_covered_child_and_unreported_controls(&fx);
    run_describe_apply_lock_uncertainty_guard(&mut fx);
    run_live_in_progress_cwd_only_before_rollover(&mut fx);
    run_live_statusless_cwd_then_command_before_rollover(&mut fx);
    run_live_in_progress_cwd_then_command_before_rollover(&mut fx);
    run_evicted_in_progress_cwd_only_reinstatement(&mut fx);
    run_evicted_in_progress_same_command_and_status_only_reinstatement(&mut fx);
    run_in_progress_start_resolution_uncertainty_guard(&mut fx);
}

#[test]
fn opencode_evicted_overflowed_in_progress_reinstatement_preserves_wildcard_protection_and_controls()
 {
    let (turn_17, worktree_17) = ordinary_carried_turn("reported-start-acp-overflow-wt17");
    let project_id = turn_17.record(|record| record.session.project_id.clone().unwrap());
    let worktree_a =
        create_synthetic_linked_worktree(&turn_17.root.join(".worktrees"), "wt-a-overflow");
    let other =
        create_test_project_session(&turn_17.state, Agent::OpenCode, &project_id, &worktree_a);
    let mut peer = AcpNotificationPeer::attached(
        turn_17.state.clone(),
        other.clone(),
        AcpAgent::OpenCode,
        "opencode-overflow-reinstate-rt",
        1,
    );

    // 1. Control AT CAP (16 distinct worktrees, NOT overflowed): start at
    //    `worktree_a`, seed to exact cap (16), evict its live slot, then send
    //    status-only `in_progress`. An unrelated foreign worktree MUST NOT get
    //    spurious fencing or launch blocking.
    peer.send_update(json!({
        "sessionUpdate": "tool_call",
        "toolCallId": "oc-at-cap",
        "kind": "execute",
        "title": "Run command",
        "status": "pending",
        "rawInput": {
            "command": "touch at-cap",
            "cwd": worktree_a.to_string_lossy(),
        },
    }));
    {
        let mut inner = turn_17.state.inner.lock().unwrap();
        inner
            .engram_reported_command_starts
            .seed_protected_worktrees_to_cap(
                &other,
                Agent::OpenCode,
                Some(&peer.runtime_token),
                "oc-at-cap",
                "at-cap",
            );
    }
    seed_running_worktrees_for_eviction(&turn_17.state, &other, &["oc-at-cap"], "oc-at-cap-pad");
    peer.send_update(json!({
        "sessionUpdate": "tool_call",
        "toolCallId": "oc-at-cap-trigger",
        "kind": "execute",
        "title": "Run command",
        "status": "pending",
        "rawInput": { "command": "git status" },
    }));
    ordinary_launch_gate(&turn_17, &worktree_17, false);
    peer.send_update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "oc-at-cap",
        "kind": "execute",
        "status": "in_progress",
    }));
    turn_17.record(|record| {
        assert_eq!(
            record.engram.carried_checks[0].fence, None,
            "at-cap (non-overflowed) reinstatement must not spuriously fence unrelated worktree_17"
        );
    });
    {
        let mut inner = turn_17.state.inner.lock().unwrap();
        let index = inner.find_session_index(&other).unwrap();
        let tracked = inner.sessions[index]
            .engram
            .running_command_worktrees
            .iter()
            .find(|(key, _)| key == "oc-at-cap")
            .map(|(_, wts)| wts.clone())
            .expect("at-cap reinstatement must restore running_command_worktrees slot");
        assert!(
            !tracked.iter().any(Option::is_none),
            "at-cap (non-overflowed) reinstatement must not inject wildcard None: {tracked:?}"
        );
        inner.sessions[index].session.status = SessionStatus::Active;
        let peer_index = inner.find_session_index(&turn_17.session_id).unwrap();
        assert_eq!(
            engram_other_writer_cause_cached(
                &mut inner,
                peer_index,
                &worktree_17.to_string_lossy(),
            ),
            None,
            "at-cap (non-overflowed) reinstatement must not block unrelated worktree_17"
        );
        inner.sessions[index].session.status = SessionStatus::Idle;
    }
    assert_carried_gate_unfenced(&turn_17, &worktree_17);
    peer.send_update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "oc-at-cap",
        "kind": "execute",
        "status": "completed",
        "rawInput": { "command": "touch at-cap" },
    }));

    // 2. OVERFLOWED (`cap + 1` via ONE real handler event): start at
    //    `worktree_a`, seed to exact cap (16), then send ONE real statusless
    //    `cwd: worktree_17` update through `handle_acp_notification` so
    //    `worktree_17` crosses cap 16 and sets `protected_worktrees_overflowed`.
    peer.send_update(json!({
        "sessionUpdate": "tool_call",
        "toolCallId": "oc-overflow-17",
        "kind": "execute",
        "title": "Run command",
        "status": "pending",
        "rawInput": {
            "command": "touch overflow-17",
            "cwd": worktree_a.to_string_lossy(),
        },
    }));
    {
        let mut inner = turn_17.state.inner.lock().unwrap();
        inner
            .engram_reported_command_starts
            .seed_protected_worktrees_to_cap(
                &other,
                Agent::OpenCode,
                Some(&peer.runtime_token),
                "oc-overflow-17",
                "overflow",
            );
    }
    // Cross the cap by ONE real handler event naming `worktree_17`.
    peer.send_update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "oc-overflow-17",
        "kind": "execute",
        "rawInput": {
            "cwd": worktree_17.to_string_lossy(),
        },
    }));
    // Evict its live worktree slot via pre-limit seeding + 1 real trigger frame.
    seed_running_worktrees_for_eviction(
        &turn_17.state,
        &other,
        &["oc-overflow-17"],
        "oc-overflow-pad",
    );
    peer.send_update(json!({
        "sessionUpdate": "tool_call",
        "toolCallId": "oc-overflow-trigger",
        "kind": "execute",
        "title": "Run command",
        "status": "pending",
        "rawInput": { "command": "git status" },
    }));
    assert!(
        peer.running_worktrees("oc-overflow-17").is_none(),
        "oc-overflow-17 must be evicted before status-only in_progress reinstatement"
    );

    // 2a. Peer gate opened in omitted 17th worktree BEFORE reinstatement MUST
    //     be fenced immediately on status-only `in_progress` (before terminal).
    reopen_peer_gate_turn(&turn_17);
    ordinary_launch_gate(&turn_17, &worktree_17, false);
    peer.send_update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "oc-overflow-17",
        "kind": "execute",
        "status": "in_progress",
    }));
    turn_17.record(|record| {
        let fence = record.engram.carried_checks[0].fence.as_deref();
        assert!(
            fence.is_some_and(|line| line.contains("could not place")),
            "overflowed WorktreeEvicted reinstatement must immediately fence omitted worktree_17 before terminal, got: {fence:?}"
        );
    });
    finish_run(&worktree_17, "passed", &"b".repeat(64));
    assert_carried_fence_custody(&turn_17, "could not place");

    // 2b. Restored `running_command_worktrees` keeps known roots PLUS wildcard
    //     `None`, blocking a NEW peer check in omitted `worktree_17` before terminal.
    let expected_a_key = engram_worktree_root(&worktree_a);
    {
        let mut inner = turn_17.state.inner.lock().unwrap();
        let index = inner.find_session_index(&other).unwrap();
        let tracked = inner.sessions[index]
            .engram
            .running_command_worktrees
            .iter()
            .find(|(key, _)| key == "oc-overflow-17")
            .map(|(_, wts)| wts.clone())
            .expect("overflowed reinstatement must restore running_command_worktrees slot");
        assert!(
            tracked.contains(&Some(expected_a_key.clone())) && tracked.contains(&None),
            "restored slot must preserve known roots and wildcard None: {tracked:?}"
        );
        inner.sessions[index].session.status = SessionStatus::Active;
        let peer_index = inner.find_session_index(&turn_17.session_id).unwrap();
        let cause = engram_other_writer_cause_cached(
            &mut inner,
            peer_index,
            &worktree_17.to_string_lossy(),
        );
        assert!(
            cause
                .as_deref()
                .is_some_and(|line| line.contains("counts in every worktree")),
            "overflowed reinstated command must block new peer check on omitted worktree_17, got: {cause:?}"
        );
        inner.sessions[index].session.status = SessionStatus::Idle;
    }

    // 2c. A subsequent description on the SAME active command preserves wildcard
    //     `None` in both `running_command_worktrees` and immediate peer fencing,
    //     and never treats `None` as concrete coverage for `worktree_17`.
    reopen_peer_gate_turn(&turn_17);
    ordinary_launch_gate(&turn_17, &worktree_17, false);
    peer.send_update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "oc-overflow-17",
        "kind": "execute",
        "rawInput": {
            "cwd": worktree_a.to_string_lossy(),
        },
    }));
    turn_17.record(|record| {
        let fence = record.engram.carried_checks[0].fence.as_deref();
        assert!(
            fence.is_some_and(|line| line.contains("could not place")),
            "subsequent description of overflowed active command must keep fencing omitted worktree_17, got: {fence:?}"
        );
    });
    finish_run(&worktree_17, "passed", &"c".repeat(64));
    assert_carried_fence_custody(&turn_17, "could not place");
    let wt_17_key = Some(engram_worktree_root(&worktree_17));
    {
        let inner = turn_17.state.inner.lock().unwrap();
        let index = inner.find_session_index(&other).unwrap();
        let tracked = inner.sessions[index]
            .engram
            .running_command_worktrees
            .iter()
            .find(|(key, _)| key == "oc-overflow-17")
            .map(|(_, wts)| wts.clone())
            .expect("subsequent description must keep running_command_worktrees slot");
        assert!(
            tracked.contains(&None),
            "subsequent description must preserve wildcard None: {tracked:?}"
        );
        assert_eq!(
            inner
                .engram_reported_command_starts
                .uncovered_write_worktrees(
                    &other,
                    Agent::OpenCode,
                    Some(&peer.runtime_token),
                    "oc-overflow-17",
                    std::slice::from_ref(&wt_17_key),
                    false,
                ),
            Some((vec![wt_17_key], false)),
            "wildcard None must never count as concrete coverage for omitted worktree_17"
        );
    }

    // 3. Control AFTER COMPLETION: once the overflowed command finishes,
    //    wildcard `None` is cleared — no global block or spurious fence remains
    //    for a fresh check on `worktree_17` or `worktree_foreign`.
    peer.send_update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "oc-overflow-17",
        "kind": "execute",
        "status": "completed",
        "rawInput": {
            "command": "touch overflow-17",
        },
    }));
    {
        let mut inner = turn_17.state.inner.lock().unwrap();
        let index = inner.find_session_index(&other).unwrap();
        assert!(
            !inner.sessions[index]
                .engram
                .running_command_worktrees
                .iter()
                .any(|(key, _)| key == "oc-overflow-17"),
            "completed overflowed command must clear its running_command_worktrees slot"
        );
        inner.sessions[index].session.status = SessionStatus::Active;
        let peer_index = inner.find_session_index(&turn_17.session_id).unwrap();
        assert_eq!(
            engram_other_writer_cause_cached(
                &mut inner,
                peer_index,
                &worktree_17.to_string_lossy(),
            ),
            None,
            "completed overflowed command must not leave any global launch block"
        );
        inner.sessions[index].session.status = SessionStatus::Idle;
    }
    reopen_peer_gate_turn(&turn_17);
    ordinary_launch_gate(&turn_17, &worktree_17, false);
    assert_carried_gate_unfenced(&turn_17, &worktree_17);
}

#[test]
fn opencode_statusless_cwd_reinstatement_restores_overflow_wildcard_and_controls() {
    let (turn_17, worktree_17) = ordinary_carried_turn("reported-start-acp-statusless-wt17");
    let project_id = turn_17.record(|record| record.session.project_id.clone().unwrap());
    let worktree_a =
        create_synthetic_linked_worktree(&turn_17.root.join(".worktrees"), "wt-a-statusless");
    let other =
        create_test_project_session(&turn_17.state, Agent::OpenCode, &project_id, &worktree_a);
    let mut peer = AcpNotificationPeer::attached(
        turn_17.state.clone(),
        other.clone(),
        AcpAgent::OpenCode,
        "opencode-statusless-reinstate-rt",
        1,
    );
    bind_peer_session_trace(
        &turn_17,
        &other,
        "bound-opencode-statusless-turn",
        Some(&worktree_a),
    );

    // 1. Control AT CAP (16 distinct worktrees, NOT overflowed): statusless
    //    cwd-only update on an evicted bound command restores known worktrees
    //    without wildcard `None` and does not spuriously fence `worktree_17`.
    peer.send_update(json!({
        "sessionUpdate": "tool_call",
        "toolCallId": "oc-sl-at-cap",
        "kind": "execute",
        "title": "Run command",
        "status": "pending",
        "rawInput": {
            "command": "touch sl-at-cap",
            "cwd": worktree_a.to_string_lossy(),
        },
    }));
    {
        let mut inner = turn_17.state.inner.lock().unwrap();
        inner
            .engram_reported_command_starts
            .seed_protected_worktrees_to_cap(
                &other,
                Agent::OpenCode,
                Some(&peer.runtime_token),
                "oc-sl-at-cap",
                "sl-at-cap",
            );
    }
    seed_running_worktrees_for_eviction(&turn_17.state, &other, &["oc-sl-at-cap"], "oc-sl-cap-pad");
    peer.send_update(json!({
        "sessionUpdate": "tool_call",
        "toolCallId": "oc-sl-cap-trigger",
        "kind": "execute",
        "title": "Run command",
        "status": "pending",
        "rawInput": { "command": "git status" },
    }));
    ordinary_launch_gate(&turn_17, &worktree_17, false);
    peer.send_update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "oc-sl-at-cap",
        "kind": "execute",
        "rawInput": {
            "command": "touch sl-at-cap",
            "cwd": worktree_a.to_string_lossy(),
        },
    }));
    turn_17.record(|record| {
        assert_eq!(
            record.engram.carried_checks[0].fence, None,
            "at-cap (non-overflowed) statusless reinstatement must not spuriously fence worktree_17"
        );
    });
    assert_carried_gate_unfenced(&turn_17, &worktree_17);
    let tracked = peer
        .running_worktrees("oc-sl-at-cap")
        .expect("at-cap statusless reinstatement should restore live worktrees");
    assert!(
        !tracked.contains(&None),
        "at-cap statusless reinstatement must not add wildcard None: {tracked:?}"
    );
    assert!(
        tracked.len() >= 16,
        "at-cap statusless reinstatement must restore retained known worktrees: {tracked:?}"
    );
    peer.send_update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "oc-sl-at-cap",
        "kind": "execute",
        "status": "completed",
        "rawInput": { "command": "touch sl-at-cap" },
    }));

    // 2. OVERFLOWED (17 worktrees, `worktree_17` omitted past cap): evict live
    //    slot while `running_command_keys` still holds `oc-sl-overflow-17`.
    peer.send_update(json!({
        "sessionUpdate": "tool_call",
        "toolCallId": "oc-sl-overflow-17",
        "kind": "execute",
        "title": "Run command",
        "status": "pending",
        "rawInput": {
            "command": "touch sl-overflow-17",
            "cwd": worktree_a.to_string_lossy(),
        },
    }));
    {
        let mut inner = turn_17.state.inner.lock().unwrap();
        inner
            .engram_reported_command_starts
            .seed_protected_worktrees_to_cap(
                &other,
                Agent::OpenCode,
                Some(&peer.runtime_token),
                "oc-sl-overflow-17",
                "sl-overflow-17",
            );
    }
    peer.send_update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "oc-sl-overflow-17",
        "kind": "execute",
        "rawInput": {
            "cwd": worktree_17.to_string_lossy(),
        },
    }));
    seed_running_worktrees_for_eviction(
        &turn_17.state,
        &other,
        &["oc-sl-overflow-17"],
        "oc-sl-ovf-pad",
    );
    peer.send_update(json!({
        "sessionUpdate": "tool_call",
        "toolCallId": "oc-sl-ovf-trigger",
        "kind": "execute",
        "title": "Run command",
        "status": "pending",
        "rawInput": { "command": "git status" },
    }));
    {
        let inner = turn_17.state.inner.lock().unwrap();
        let index = inner.find_session_index(&other).unwrap();
        assert!(
            inner.sessions[index]
                .engram
                .running_command_keys
                .contains_key("oc-sl-overflow-17"),
            "bound session must still hold oc-sl-overflow-17 in running_command_keys"
        );
        assert!(
            !inner.sessions[index]
                .engram
                .running_command_worktrees
                .iter()
                .any(|(key, _)| key == "oc-sl-overflow-17"),
            "oc-sl-overflow-17 must be evicted from running_command_worktrees before description"
        );
    }

    // 2a. Open peer gate in omitted `worktree_17`, then send a statusless
    //     cwd-only update naming `worktree_a`. It must restore retained roots
    //     + overflow wildcard immediately BEFORE any status.
    reopen_peer_gate_turn(&turn_17);
    ordinary_launch_gate(&turn_17, &worktree_17, false);
    peer.send_update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "oc-sl-overflow-17",
        "kind": "execute",
        "rawInput": {
            "cwd": worktree_a.to_string_lossy(),
        },
    }));
    turn_17.record(|record| {
        let fence = record.engram.carried_checks[0].fence.as_deref();
        assert!(
            fence.is_some_and(|line| line.contains("could not place")),
            "statusless reinstatement of overflowed command must fence omitted worktree_17 immediately, got: {fence:?}"
        );
    });
    finish_run(&worktree_17, "passed", &"d".repeat(64));
    assert_carried_fence_custody(&turn_17, "could not place");
    {
        let mut inner = turn_17.state.inner.lock().unwrap();
        let index = inner.find_session_index(&other).unwrap();
        let tracked = inner.sessions[index]
            .engram
            .running_command_worktrees
            .iter()
            .find(|(key, _)| key == "oc-sl-overflow-17")
            .map(|(_, wts)| wts.clone())
            .expect("statusless reinstatement must populate running_command_worktrees");
        assert!(
            tracked.contains(&None),
            "statusless reinstatement of overflowed command must carry wildcard None: {tracked:?}"
        );
        inner.sessions[index].session.status = SessionStatus::Active;
        let peer_index = inner.find_session_index(&turn_17.session_id).unwrap();
        let cause = engram_other_writer_cause_cached(
            &mut inner,
            peer_index,
            &worktree_17.to_string_lossy(),
        );
        assert!(
            cause
                .as_deref()
                .is_some_and(|line| line.contains("counts in every worktree")),
            "statusless-reinstated overflowed command must block new peer check on omitted worktree_17, got: {cause:?}"
        );
        inner.sessions[index].session.status = SessionStatus::Idle;
    }

    // 2b. A subsequent status-only `in_progress` must keep fencing a new peer
    //     gate opened on omitted `worktree_17`.
    reopen_peer_gate_turn(&turn_17);
    ordinary_launch_gate(&turn_17, &worktree_17, false);
    peer.send_update(json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "oc-sl-overflow-17",
        "kind": "execute",
        "status": "in_progress",
    }));
    turn_17.record(|record| {
        let fence = record.engram.carried_checks[0].fence.as_deref();
        assert!(
            fence.is_some_and(|line| line.contains("could not place")),
            "subsequent status-only in_progress after statusless reinstatement must fence new peer gate on omitted worktree_17, got: {fence:?}"
        );
    });
    finish_run(&worktree_17, "passed", &"e".repeat(64));
    assert_carried_fence_custody(&turn_17, "could not place");
}
