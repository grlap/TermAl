// Tests for explicit-ID reported command starts retained across abandon,
// running-command eviction, and turn boundaries without altering active
// in-turn handling or ID-less fallbacks.
use super::*;

fn session_recorder_with_provenance(
    state: AppState,
    session_id: String,
    provenance: EngramObservationProvenance,
) -> SessionRecorder {
    let mut recorder = SessionRecorder::new(state, session_id);
    recorder.recorder_state.observation_provenance = provenance;
    recorder
}

fn seed_reported_starts_to_limit_minus(
    state: &AppState,
    session_id: &str,
    provider: Agent,
    runtime: Option<RuntimeToken>,
    turn_generation: u64,
    remaining_before_limit: usize,
    prefix: &str,
) {
    let mut inner = state.inner.lock().unwrap();
    let target = ENGRAM_REPORTED_COMMAND_START_LIMIT.saturating_sub(remaining_before_limit);
    let mut i = 0usize;
    while inner
        .engram_reported_command_starts
        .session_entry_count(session_id)
        < target
    {
        let id = format!("{prefix}-{i}");
        inner.engram_reported_command_starts.note_start(
            session_id,
            provider,
            runtime.clone(),
            &id,
            Some(&id),
            turn_generation,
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
        i += 1;
    }
}

fn seed_running_worktrees_to_limit_minus_one(state: &AppState, session_id: &str, prefix: &str) {
    let mut inner = state.inner.lock().unwrap();
    let index = inner.find_session_index(session_id).unwrap();
    let worktrees = &mut inner.sessions[index].engram.running_command_worktrees;
    let target = ENGRAM_RUNNING_COMMAND_LIMIT.saturating_sub(1);
    let mut i = 0usize;
    while worktrees.len() < target {
        worktrees.push((format!("{prefix}-{i}"), Vec::new()));
        i += 1;
    }
}

/// Retains the specified target keys at the front of `running_command_worktrees`
/// (in their existing order) and pads dummy slots up to
/// `ENGRAM_RUNNING_COMMAND_LIMIT` so delivering `targets.len()` real production
/// command starts evicts every target through `engram_note_command_worktrees`
/// without issuing 64 filler transcript cards.
fn seed_running_worktrees_for_eviction(
    state: &AppState,
    session_id: &str,
    targets: &[&str],
    prefix: &str,
) {
    let mut inner = state.inner.lock().unwrap();
    let index = inner.find_session_index(session_id).unwrap();
    let worktrees = &mut inner.sessions[index].engram.running_command_worktrees;
    worktrees.retain(|(key, _)| targets.contains(&key.as_str()));
    assert_eq!(
        worktrees.len(),
        targets.len(),
        "all eviction targets must be present before seeding: {targets:?}"
    );
    let mut i = 0usize;
    while worktrees.len() < ENGRAM_RUNNING_COMMAND_LIMIT {
        worktrees.push((format!("{prefix}-{i}"), Vec::new()));
        i += 1;
    }
}

fn reopen_peer_gate_turn(turn: &EOCheckedTurn) {
    {
        let mut inner = turn.state.inner.lock().unwrap();
        let index = inner.find_session_index(&turn.session_id).unwrap();
        inner.sessions[index].engram.carried_checks.clear();
        inner.sessions[index].engram.carried_consumed_runs.clear();
    }
    turn.begin("Next peer carried gate.");
}

fn assert_carried_gate_unfenced(turn: &EOCheckedTurn, worktree: &FsPath) {
    let run = finish_run(worktree, "passed", &"f".repeat(64));
    turn.record(|record| {
        assert_eq!(record.engram.carried_checks.len(), 1);
        assert_eq!(
            record.engram.carried_checks[0].fence, None,
            "carried gate must not be fenced"
        );
    });
    assert_carried_artifact_custody(turn, &run, true);
}

#[test]
fn abandoned_explicit_command_completion_does_not_fence_other_sessions_carried_gate() {
    // 1. Direct explicit-ID start -> abandon -> completion in another session.
    let (turn, worktree) = ordinary_carried_turn("reported-start-abandon-direct");
    let project_id = turn.record(|record| record.session.project_id.clone().unwrap());
    let other = create_test_project_session(&turn.state, Agent::Codex, &project_id, &worktree);
    let mut recorder = SessionRecorder::new(turn.state.clone(), other);
    recorder
        .command_started("cmd-abandoned", "git status")
        .expect("start should record");
    recorder
        .command_abandoned("cmd-abandoned")
        .expect("abandon should record");
    ordinary_launch_gate(&turn, &worktree, false);
    recorder
        .command_completed_with_exit(
            "cmd-abandoned",
            "git status",
            "",
            CommandStatus::Error,
            EngramCommandExit::Code(1),
        )
        .expect("completion after abandon should record");
    assert_carried_gate_unfenced(&turn, &worktree);

    // 2. Real Codex declined command path (item/started -> item/completed status=declined),
    // including an explicit provider id that literally equals the command text (no key != command heuristic).
    let (turn, worktree) = ordinary_carried_turn("reported-start-abandon-codex-declined");
    let project_id = turn.record(|record| record.session.project_id.clone().unwrap());
    let other = create_test_project_session(&turn.state, Agent::Codex, &project_id, &worktree);
    let mut recorder = SessionRecorder::new(turn.state.clone(), other);
    let started = json!({
        "type": "commandExecution",
        "id": "git status",
        "command": "git status",
    });
    handle_codex_app_server_item_started(&started, &mut recorder)
        .expect("codex item/started should record");
    ordinary_launch_gate(&turn, &worktree, false);
    let declined = json!({
        "type": "commandExecution",
        "id": "git status",
        "command": "git status",
        "status": "declined",
        "aggregatedOutput": "",
    });
    record_codex_command_completed(&declined, &mut recorder, false)
        .expect("codex declined item/completed should record");
    assert_carried_gate_unfenced(&turn, &worktree);
}

#[test]
fn evicted_explicit_command_completion_does_not_fence_other_sessions_carried_gate() {
    let (turn, worktree) = ordinary_carried_turn("reported-start-eviction");
    let project_id = turn.record(|record| record.session.project_id.clone().unwrap());
    let other = create_test_project_session(&turn.state, Agent::Codex, &project_id, &worktree);
    let mut recorder = SessionRecorder::new(turn.state.clone(), other.clone());
    recorder
        .command_started("cmd-evicted", "git status")
        .expect("first start should record");
    seed_running_worktrees_for_eviction(&turn.state, &other, &["cmd-evicted"], "cmd-fill");
    recorder
        .command_started("cmd-evict-trigger", "git status")
        .expect("overflow start should evict target");
    {
        let inner = turn.state.inner.lock().unwrap();
        let index = inner.find_session_index(&other).unwrap();
        let running = &inner.sessions[index].engram.running_command_worktrees;
        assert_eq!(running.len(), ENGRAM_RUNNING_COMMAND_LIMIT);
        assert!(running.iter().all(|(key, _)| key != "cmd-evicted"));
    }
    ordinary_launch_gate(&turn, &worktree, false);
    recorder
        .command_completed_with_exit(
            "cmd-evicted",
            "git status",
            "",
            CommandStatus::Success,
            EngramCommandExit::Code(0),
        )
        .expect("evicted command completion should record");
    assert_carried_gate_unfenced(&turn, &worktree);
}

#[test]
fn prior_turn_explicit_command_completion_does_not_fence_other_sessions_carried_gate() {
    let (turn, worktree) = ordinary_carried_turn("reported-start-turn-change");
    let project_id = turn.record(|record| record.session.project_id.clone().unwrap());
    let other = create_test_project_session(&turn.state, Agent::Codex, &project_id, &worktree);
    let mut recorder = SessionRecorder::new(turn.state.clone(), other.clone());
    recorder
        .command_started("cmd-prior-turn", "git status")
        .expect("prior-turn start should record");
    {
        let mut inner = turn.state.inner.lock().unwrap();
        let index = inner.find_session_index(&other).unwrap();
        inner.sessions[index].active_turn_generation += 1;
        engram_note_turn_started(&mut inner, index);
        assert!(
            inner.sessions[index]
                .engram
                .running_command_worktrees
                .is_empty()
        );
    }
    ordinary_launch_gate(&turn, &worktree, false);
    recorder
        .command_completed_with_exit(
            "cmd-prior-turn",
            "git status",
            "",
            CommandStatus::Success,
            EngramCommandExit::Code(0),
        )
        .expect("late completion after turn start should record");
    assert_carried_gate_unfenced(&turn, &worktree);
}

#[test]
fn idless_codex_fallback_and_blank_id_cannot_use_or_consume_reported_starts() {
    // 1. Missing or blank id on Codex declined command still fails closed after abandon.
    for (label, id_field) in [("missing-id", None), ("blank-id", Some("   "))] {
        let (turn, worktree) = ordinary_carried_turn(label);
        let project_id = turn.record(|record| record.session.project_id.clone().unwrap());
        let other = create_test_project_session(&turn.state, Agent::Codex, &project_id, &worktree);
        let mut recorder = SessionRecorder::new(turn.state.clone(), other);
        let mut started = json!({
            "type": "commandExecution",
            "command": "git status",
        });
        let mut declined = json!({
            "type": "commandExecution",
            "command": "git status",
            "status": "declined",
            "aggregatedOutput": "",
        });
        if let Some(id) = id_field {
            started["id"] = json!(id);
            declined["id"] = json!(id);
        }
        handle_codex_app_server_item_started(&started, &mut recorder).unwrap();
        ordinary_launch_gate(&turn, &worktree, false);
        record_codex_command_completed(&declined, &mut recorder, false).unwrap();
        finish_run(&worktree, "passed", &"b".repeat(64));
        assert_carried_fence_custody(&turn, "ran a command there whose start TermAl was not told");
    }

    // 2. An ID-less fallback completion whose command text collides with an
    // explicit reported start neither uses nor consumes the explicit entry.
    let (turn, worktree) = ordinary_carried_turn("idless-cannot-consume-explicit");
    let project_id = turn.record(|record| record.session.project_id.clone().unwrap());
    let other = create_test_project_session(&turn.state, Agent::Codex, &project_id, &worktree);
    let mut recorder = SessionRecorder::new(turn.state.clone(), other.clone());
    handle_codex_app_server_item_started(
        &json!({
            "type": "commandExecution",
            "id": "git status",
            "command": "git status",
        }),
        &mut recorder,
    )
    .unwrap();
    recorder
        .command_abandoned_with_explicit_id("git status", Some("git status"))
        .unwrap();
    ordinary_launch_gate(&turn, &worktree, false);
    // ID-less completion with command == "git status" must fail closed AND leave
    // the explicit entry intact (both app-server and REPL completion paths).
    let mut repl_turn_state = CodexTurnState::default();
    crate::repl::handle_repl_codex_app_server_item_completed(
        &json!({
            "type": "commandExecution",
            "command": "git status",
            "status": "completed",
            "exitCode": 0,
            "aggregatedOutput": "",
        }),
        &mut repl_turn_state,
        &mut recorder,
    )
    .unwrap();
    record_codex_command_completed(
        &json!({
            "type": "commandExecution",
            "command": "git status",
            "status": "completed",
            "exitCode": 0,
            "aggregatedOutput": "",
        }),
        &mut recorder,
        false,
    )
    .unwrap();
    finish_run(&worktree, "passed", &"c".repeat(64));
    assert_carried_fence_custody(&turn, "ran a command there whose start TermAl was not told");

    let mut inner = turn.state.inner.lock().unwrap();
    let other_index = inner.find_session_index(&other).unwrap();
    let other_runtime = inner.sessions[other_index].runtime.runtime_token();
    assert!(inner.engram_reported_command_starts.observe_finish(
        &other,
        Agent::Codex,
        other_runtime,
        Some("git status"),
        Some("git status"),
        false,
        None,
        false,
        true,
    ));
}

#[test]
fn colliding_reused_and_settled_explicit_ids_fail_closed_after_key_loss() {
    // 1. Nonterminal NotFinished reaches the Engram completion observer without
    // consuming the entry; first terminal completion succeeds once; a second
    // completion after Settled fails closed.
    let (turn, worktree) = ordinary_carried_turn("reported-start-one-shot");
    let project_id = turn.record(|record| record.session.project_id.clone().unwrap());
    let other = create_test_project_session(&turn.state, Agent::Codex, &project_id, &worktree);
    let mut recorder = SessionRecorder::new(turn.state.clone(), other);
    let launcher_cmd = "node scripts/test-launcher.mjs focused --input commit -- cargo test";
    recorder.command_started("cmd-once", launcher_cmd).unwrap();
    recorder.command_abandoned("cmd-once").unwrap();
    ordinary_launch_gate(&turn, &worktree, false);
    assert!(
        EngramHost::is_nonterminal_launcher_reply(
            launcher_cmd,
            Some(EngramCommandExit::NotFinished),
        ),
        "nonterminal launcher reply must enter the Engram completion observer"
    );
    recorder
        .command_completed_with_exit(
            "cmd-once",
            launcher_cmd,
            "",
            CommandStatus::Running,
            EngramCommandExit::NotFinished,
        )
        .unwrap();
    // Prove observably that a Running+NotFinished launcher reply actually
    // enters the Engram completion observer (not silently dropped by the
    // recorder): an unstarted ID taking the exact same path fences the gate.
    {
        let (obs_turn, obs_worktree) = ordinary_carried_turn("reported-start-not-finished-reaches");
        let obs_project = obs_turn.record(|record| record.session.project_id.clone().unwrap());
        let obs_other =
            create_test_project_session(&obs_turn.state, Agent::Codex, &obs_project, &obs_worktree);
        let mut obs_recorder = SessionRecorder::new(obs_turn.state.clone(), obs_other);
        ordinary_launch_gate(&obs_turn, &obs_worktree, false);
        obs_recorder
            .command_completed_with_exit(
                "cmd-unstarted-not-finished",
                launcher_cmd,
                "",
                CommandStatus::Running,
                EngramCommandExit::NotFinished,
            )
            .unwrap();
        finish_run(&obs_worktree, "passed", &"a".repeat(64));
        assert_carried_fence_custody(
            &obs_turn,
            "ran a command there whose start TermAl was not told",
        );
    }
    recorder
        .command_completed_with_exit(
            "cmd-once",
            launcher_cmd,
            "",
            CommandStatus::Success,
            EngramCommandExit::Code(0),
        )
        .unwrap();
    turn.record(|record| assert_eq!(record.engram.carried_checks[0].fence, None));
    // A second completion reusing the already-settled ID must fail closed.
    recorder
        .command_completed_with_exit(
            "cmd-once",
            launcher_cmd,
            "",
            CommandStatus::Success,
            EngramCommandExit::Code(0),
        )
        .unwrap();
    finish_run(&worktree, "passed", &"d".repeat(64));
    assert_carried_fence_custody(&turn, "ran a command there whose start TermAl was not told");

    // 2. Duplicate Codex start with the same explicit ID poisons the entry as
    // Ambiguous so post-abandon completion fails closed.
    let (turn, worktree) = ordinary_carried_turn("reported-start-collision");
    let project_id = turn.record(|record| record.session.project_id.clone().unwrap());
    let other = create_test_project_session(&turn.state, Agent::Codex, &project_id, &worktree);
    let mut recorder = SessionRecorder::new(turn.state.clone(), other);
    recorder.command_started("cmd-dup", "git status").unwrap();
    recorder.command_started("cmd-dup", "git status").unwrap();
    recorder.command_abandoned("cmd-dup").unwrap();
    ordinary_launch_gate(&turn, &worktree, false);
    recorder
        .command_completed_with_exit(
            "cmd-dup",
            "git status",
            "",
            CommandStatus::Success,
            EngramCommandExit::Code(0),
        )
        .unwrap();
    finish_run(&worktree, "passed", &"e".repeat(64));
    assert_carried_fence_custody(&turn, "ran a command there whose start TermAl was not told");

    // 3. Reusing an explicit ID in a later turn poisons the entry as Ambiguous
    // so after the second turn abandons it, completion fails closed.
    let (turn, worktree) = ordinary_carried_turn("reported-start-cross-turn-reuse");
    let project_id = turn.record(|record| record.session.project_id.clone().unwrap());
    let other = create_test_project_session(&turn.state, Agent::Codex, &project_id, &worktree);
    let mut recorder = SessionRecorder::new(turn.state.clone(), other.clone());
    recorder
        .command_started("cmd-reused", "git status")
        .unwrap();
    {
        let mut inner = turn.state.inner.lock().unwrap();
        let index = inner.find_session_index(&other).unwrap();
        inner.sessions[index].active_turn_generation += 1;
        engram_note_turn_started(&mut inner, index);
    }
    recorder
        .command_started("cmd-reused", "git status")
        .unwrap();
    recorder.command_abandoned("cmd-reused").unwrap();
    ordinary_launch_gate(&turn, &worktree, false);
    recorder
        .command_completed_with_exit(
            "cmd-reused",
            "git status",
            "",
            CommandStatus::Success,
            EngramCommandExit::Code(0),
        )
        .unwrap();
    finish_run(&worktree, "passed", &"f".repeat(64));
    assert_carried_fence_custody(&turn, "ran a command there whose start TermAl was not told");
}

#[test]
fn foreign_runtime_and_session_cannot_use_or_consume_reported_starts() {
    let (turn, worktree) = ordinary_carried_turn("reported-start-foreign-runtime");
    let project_id = turn.record(|record| record.session.project_id.clone().unwrap());
    let other_a = create_test_project_session(&turn.state, Agent::Claude, &project_id, &worktree);

    let rt1 = EngramObservationProvenance::Runtime {
        token: RuntimeToken::Claude("rt-1".to_owned()),
        turn_generation: 1,
    };
    let rt2 = EngramObservationProvenance::Runtime {
        token: RuntimeToken::Claude("rt-2".to_owned()),
        turn_generation: 1,
    };
    let mut rec_a_rt1 = session_recorder_with_provenance(turn.state.clone(), other_a.clone(), rt1);
    rec_a_rt1.command_started("toolu-1", "git status").unwrap();
    rec_a_rt1.command_abandoned("toolu-1").unwrap();

    ordinary_launch_gate(&turn, &worktree, false);
    // Foreign runtime in the same session cannot match or consume rt-1's entry.
    let mut rec_a_rt2 = session_recorder_with_provenance(turn.state.clone(), other_a.clone(), rt2);
    rec_a_rt2
        .command_completed_with_exit(
            "toolu-1",
            "git status",
            "",
            CommandStatus::Success,
            EngramCommandExit::Code(0),
        )
        .unwrap();
    finish_run(&worktree, "passed", &"1".repeat(64));
    assert_carried_fence_custody(&turn, "ran a command there whose start TermAl was not told");

    // Foreign session with the same explicit ID cannot match or consume sess_a's entry.
    let (turn2, worktree2) = ordinary_carried_turn("reported-start-foreign-session");
    let project_id2 = turn2.record(|record| record.session.project_id.clone().unwrap());
    let sess_a = create_test_project_session(&turn2.state, Agent::Codex, &project_id2, &worktree2);
    let sess_b = create_test_project_session(&turn2.state, Agent::Codex, &project_id2, &worktree2);
    let mut rec_a = SessionRecorder::new(turn2.state.clone(), sess_a.clone());
    rec_a.command_started("shared-id", "git status").unwrap();
    rec_a.command_abandoned("shared-id").unwrap();
    ordinary_launch_gate(&turn2, &worktree2, false);
    let mut rec_b = SessionRecorder::new(turn2.state.clone(), sess_b);
    rec_b
        .command_completed_with_exit(
            "shared-id",
            "git status",
            "",
            CommandStatus::Success,
            EngramCommandExit::Code(0),
        )
        .unwrap();
    finish_run(&worktree2, "passed", &"2".repeat(64));
    assert_carried_fence_custody(
        &turn2,
        "ran a command there whose start TermAl was not told",
    );

    // Both original entries remain intact and unconsumed by the foreign calls.
    {
        let mut inner = turn.state.inner.lock().unwrap();
        assert!(inner.engram_reported_command_starts.observe_finish(
            &other_a,
            Agent::Claude,
            Some(RuntimeToken::Claude("rt-1".to_owned())),
            Some("toolu-1"),
            Some("git status"),
            false,
            Some(1),
            false,
            true,
        ));
    }
    {
        let mut inner = turn2.state.inner.lock().unwrap();
        assert!(inner.engram_reported_command_starts.observe_finish(
            &sess_a,
            Agent::Codex,
            None,
            Some("shared-id"),
            Some("git status"),
            false,
            None,
            false,
            true,
        ));
    }
}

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
fn late_completion_after_abandon_never_grants_credit_or_closes_another_check() {
    let (turn, worktree) = ordinary_carried_turn("reported-start-no-credit");
    let cwd = fs::canonicalize(&worktree)
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let mut recorder = turn.recorder();
    let cmd = "cargo test --bin termal -- reported_starts";
    recorder
        .command_started_in("abandoned-test", cmd, Some(cmd), Some(&cwd))
        .unwrap();
    turn.wait_for_snapshots();
    recorder.command_abandoned("abandoned-test").unwrap();
    turn.record(|record| assert!(record.engram.active_turn_checks.is_empty()));
    // Start a separate live check in the same turn; completing the abandoned
    // command must neither grant credit nor close the other live check.
    recorder
        .command_started_in("other-live-check", cmd, Some(cmd), Some(&cwd))
        .unwrap();
    turn.wait_for_snapshots();
    recorder
        .command_completed_with_exit(
            "abandoned-test",
            cmd,
            "test result: ok. 1 passed; 0 failed; 0 ignored",
            CommandStatus::Success,
            EngramCommandExit::Code(0),
        )
        .unwrap();
    turn.record(|record| {
        assert_eq!(record.engram.active_turn_checks.len(), 1);
        assert_eq!(record.engram.active_turn_checks[0].key, "other-live-check");
        assert!(record.engram.active_turn_checks[0].end.is_none());
    });
    assert_ordinary_observation_has_no_native_credit(&turn, &turn.finish());
}

#[test]
fn session_removal_single_and_bulk_clears_reported_command_starts() {
    let state = test_app_state();
    let single = test_session_id(&state, Agent::Codex);
    let bulk = test_session_id(&state, Agent::Codex);
    let keep = test_session_id(&state, Agent::Codex);
    for (session_id, key) in [(&single, "k-single"), (&bulk, "k-bulk"), (&keep, "k-keep")] {
        SessionRecorder::new(state.clone(), session_id.clone())
            .command_started(key, "git status")
            .unwrap();
    }
    {
        let mut inner = state.inner.lock().unwrap();
        assert_eq!(
            inner
                .engram_reported_command_starts
                .session_entry_count(&single),
            1
        );
        assert_eq!(
            inner
                .engram_reported_command_starts
                .session_entry_count(&bulk),
            1
        );
        assert_eq!(
            inner
                .engram_reported_command_starts
                .session_entry_count(&keep),
            1
        );

        let single_index = inner.find_session_index(&single).unwrap();
        inner.remove_session_at(single_index).unwrap();
        assert_eq!(
            inner
                .engram_reported_command_starts
                .session_entry_count(&single),
            0
        );
        assert_eq!(
            inner
                .engram_reported_command_starts
                .session_entry_count(&bulk),
            1
        );

        inner.retain_sessions(|record| record.session.id != bulk);
        assert_eq!(
            inner
                .engram_reported_command_starts
                .session_entry_count(&bulk),
            0
        );
        assert_eq!(
            inner
                .engram_reported_command_starts
                .session_entry_count(&keep),
            1
        );
    }
    let _ = fs::remove_file(state.persistence_path.as_path());
}

#[test]
fn mismatched_command_and_later_idless_live_key_cannot_use_or_consume_reported_starts() {
    // 1. Completion for a different command reusing an abandoned explicit ID
    // fails closed and leaves the original retained start intact.
    let (turn, worktree) = ordinary_carried_turn("reported-start-diff-cmd");
    let project_id = turn.record(|record| record.session.project_id.clone().unwrap());
    let other = create_test_project_session(&turn.state, Agent::Codex, &project_id, &worktree);
    let mut recorder = SessionRecorder::new(turn.state.clone(), other.clone());
    recorder.command_started("cmd-a", "git status").unwrap();
    recorder.command_abandoned("cmd-a").unwrap();
    ordinary_launch_gate(&turn, &worktree, false);
    recorder
        .command_completed_with_exit(
            "cmd-a",
            "touch forged.txt",
            "",
            CommandStatus::Success,
            EngramCommandExit::Code(0),
        )
        .unwrap();
    finish_run(&worktree, "passed", &"6".repeat(64));
    assert_carried_fence_custody(&turn, "ran a command there whose start TermAl was not told");
    {
        let mut inner = turn.state.inner.lock().unwrap();
        assert!(inner.engram_reported_command_starts.observe_finish(
            &other,
            Agent::Codex,
            None,
            Some("cmd-a"),
            Some("git status"),
            false,
            None,
            false,
            true,
        ));
    }

    // 2. A later ID-less start supplying the same live raw key keeps base
    // active-key behavior when it completes, without consuming the earlier
    // abandoned explicit-ID entry.
    let (turn2, worktree2) = ordinary_carried_turn("reported-start-idless-live-key");
    let project_id2 = turn2.record(|record| record.session.project_id.clone().unwrap());
    let other2 = create_test_project_session(&turn2.state, Agent::Codex, &project_id2, &worktree2);
    let mut recorder2 = SessionRecorder::new(turn2.state.clone(), other2.clone());
    handle_codex_app_server_item_started(
        &json!({
            "type": "commandExecution",
            "id": "git status",
            "command": "git status",
        }),
        &mut recorder2,
    )
    .unwrap();
    recorder2
        .command_abandoned_with_explicit_id("git status", Some("git status"))
        .unwrap();
    // ID-less start puts raw key "git status" back in running_command_worktrees.
    handle_codex_app_server_item_started(
        &json!({
            "type": "commandExecution",
            "command": "git status",
        }),
        &mut recorder2,
    )
    .unwrap();
    // Even if a completion arrives while that ID-less live key is in
    // running_command_worktrees, it must NOT consume the earlier Abandoned entry.
    recorder2
        .command_completed_with_explicit_id(
            "git status",
            Some("git status"),
            "git status",
            "",
            CommandStatus::Success,
        )
        .unwrap();
    ordinary_launch_gate(&turn2, &worktree2, false);
    recorder2
        .command_completed_with_explicit_id(
            "git status",
            Some("git status"),
            "git status",
            "",
            CommandStatus::Success,
        )
        .unwrap();
    assert_carried_gate_unfenced(&turn2, &worktree2);
}

#[test]
fn evicted_reported_start_history_requires_post_eviction_turn_proof() {
    let (turn, worktree) = ordinary_carried_turn("reported-start-evict-reuse");
    let project_id = turn.record(|record| record.session.project_id.clone().unwrap());
    let other = create_test_project_session(&turn.state, Agent::Codex, &project_id, &worktree);
    let token = RuntimeToken::Codex("codex-evict-rt".to_owned());

    // Start and settle "reuse-id" in turn 1, seed controlled pre-limit history,
    // then cross the 512-entry cap through the production start handler so
    // "reuse-id"'s Settled tombstone is actually evicted.
    let mut rec_t1 = session_recorder_with_provenance(
        turn.state.clone(),
        other.clone(),
        EngramObservationProvenance::Runtime {
            token: token.clone(),
            turn_generation: 1,
        },
    );
    rec_t1.command_started("reuse-id", "git status").unwrap();
    rec_t1
        .command_completed_with_exit(
            "reuse-id",
            "git status",
            "",
            CommandStatus::Success,
            EngramCommandExit::Code(0),
        )
        .unwrap();
    seed_reported_starts_to_limit_minus(
        &turn.state,
        &other,
        Agent::Codex,
        Some(token.clone()),
        1,
        1,
        "evict-seed",
    );
    rec_t1
        .command_started("evict-fill-limit", "git status")
        .unwrap();
    rec_t1
        .command_started("evict-fill-overflow", "git status")
        .unwrap();
    {
        let mut inner = turn.state.inner.lock().unwrap();
        assert_eq!(
            inner
                .engram_reported_command_starts
                .session_entry_count(&other),
            ENGRAM_REPORTED_COMMAND_START_LIMIT
        );
        let index = inner.find_session_index(&other).unwrap();
        inner.sessions[index].active_turn_generation = 2;
        engram_note_turn_started(&mut inner, index);
    }

    // Turn 2 reuses "reuse-id" and abandons it.
    let mut rec_t2 = session_recorder_with_provenance(
        turn.state.clone(),
        other.clone(),
        EngramObservationProvenance::Runtime {
            token: token.clone(),
            turn_generation: 2,
        },
    );
    rec_t2.command_started("reuse-id", "git status").unwrap();
    rec_t2.command_abandoned("reuse-id").unwrap();
    ordinary_launch_gate(&turn, &worktree, false);

    // Delayed completion from turn 1 (or Ambient without turn proof) must fail
    // closed and must NOT settle turn 2's retained entry.
    let mut rec_ambient = SessionRecorder::new(turn.state.clone(), other.clone());
    rec_ambient.set_reported_start_runtime(Some(token.clone()));
    rec_ambient
        .command_completed_with_exit(
            "reuse-id",
            "git status",
            "",
            CommandStatus::Success,
            EngramCommandExit::Code(0),
        )
        .unwrap();
    rec_t1
        .command_completed_with_exit(
            "reuse-id",
            "git status",
            "",
            CommandStatus::Success,
            EngramCommandExit::Code(0),
        )
        .unwrap();
    finish_run(&worktree, "passed", &"7".repeat(64));
    assert_carried_fence_custody(&turn, "ran a command there whose start TermAl was not told");

    // Turn 2's own proven completion (turn_generation 2 > max evicted 1) still
    // matches turn 2's unconsumed retained entry once.
    let mut inner = turn.state.inner.lock().unwrap();
    assert!(inner.engram_reported_command_starts.observe_finish(
        &other,
        Agent::Codex,
        Some(token.clone()),
        Some("reuse-id"),
        Some("git status"),
        false,
        Some(2),
        false,
        true,
    ));
    assert!(!inner.engram_reported_command_starts.observe_finish(
        &other,
        Agent::Codex,
        Some(token),
        Some("reuse-id"),
        Some("git status"),
        false,
        Some(2),
        false,
        true,
    ));
}

#[test]
fn ambient_completion_never_claims_or_consumes_replacement_runtime_entry() {
    let (turn, worktree) = ordinary_carried_turn("reported-start-ambient-replacement");
    let project_id = turn.record(|record| record.session.project_id.clone().unwrap());
    let other = create_test_project_session(&turn.state, Agent::Cursor, &project_id, &worktree);
    let rt1 = RuntimeToken::Acp("rt-old".to_owned());
    let rt2 = RuntimeToken::Acp("rt-replacement".to_owned());

    // Replacement runtime rt2 starts and abandons "reused-call".
    let mut rec_rt2 = session_recorder_with_provenance(
        turn.state.clone(),
        other.clone(),
        EngramObservationProvenance::Runtime {
            token: rt2.clone(),
            turn_generation: 2,
        },
    );
    rec_rt2
        .command_started("reused-call", "git status")
        .unwrap();
    rec_rt2.command_abandoned("reused-call").unwrap();

    // Attach rt2 as the session's live runtime token so any lookup falling back
    // to `record.runtime.runtime_token()` would wrongly see rt2.
    let _parked = phase_sync::ParkedProcess::spawn();
    let (input_tx, _input_rx) = mpsc::channel();
    {
        let mut inner = turn.state.inner.lock().unwrap();
        let index = inner.find_session_index(&other).unwrap();
        inner.sessions[index].runtime = SessionRuntime::Acp(AcpRuntimeHandle {
            agent: AcpAgent::Cursor,
            runtime_id: "rt-replacement".to_owned(),
            input_tx,
            #[cfg(windows)]
            process_tree: None,
            process: _parked.process.clone(),
            turn_lifecycle: Arc::new((Mutex::new(false), Condvar::new())),
        });
    }

    ordinary_launch_gate(&turn, &worktree, false);

    // 1. In-flight Ambient completion carrying producing runtime rt1 cannot
    // match or consume rt2's entry.
    let mut rec_rt1_ambient = SessionRecorder::new(turn.state.clone(), other.clone());
    rec_rt1_ambient.set_reported_start_runtime(Some(rt1));
    rec_rt1_ambient
        .command_completed_with_exit(
            "reused-call",
            "git status",
            "",
            CommandStatus::Success,
            EngramCommandExit::Code(0),
        )
        .unwrap();
    // 2. Tokenless Ambient completion while rt2 is attached also fails closed
    // and cannot consume rt2's entry.
    let mut rec_tokenless = SessionRecorder::new(turn.state.clone(), other.clone());
    rec_tokenless
        .command_completed_with_exit(
            "reused-call",
            "git status",
            "",
            CommandStatus::Success,
            EngramCommandExit::Code(0),
        )
        .unwrap();
    finish_run(&worktree, "passed", &"8".repeat(64));
    assert_carried_fence_custody(&turn, "ran a command there whose start TermAl was not told");

    // rt2's retained entry remains intact and unconsumed.
    let mut inner = turn.state.inner.lock().unwrap();
    assert!(inner.engram_reported_command_starts.observe_finish(
        &other,
        Agent::Cursor,
        Some(rt2),
        Some("reused-call"),
        Some("git status"),
        false,
        Some(2),
        false,
        true,
    ));
}

#[test]
fn acp_post_eviction_delayed_terminal_fails_closed_through_notification_handler() {
    let (turn, worktree) = ordinary_carried_turn("reported-start-acp-evict-notif");
    let project_id = turn.record(|record| record.session.project_id.clone().unwrap());
    let other = create_test_project_session(&turn.state, Agent::OpenCode, &project_id, &worktree);
    let runtime_token = RuntimeToken::Acp("acp-notif-rt".to_owned());
    let runtime_state = Arc::new(Mutex::new(AcpRuntimeState {
        observation_turn_generation: Some(1),
        ..AcpRuntimeState::default()
    }));
    let (input_tx, _input_rx) = mpsc::channel();
    let mut acp_turn_state = AcpTurnState::default();
    let mut recorder = SessionRecorder::new(turn.state.clone(), other.clone());
    let send_acp =
        |update: Value, acp_turn_state: &mut AcpTurnState, recorder: &mut SessionRecorder| {
            handle_acp_notification(
                "session/update",
                &json!({ "params": { "update": update } }),
                &turn.state,
                &other,
                &runtime_token,
                &runtime_state,
                &input_tx,
                acp_turn_state,
                recorder,
                AcpAgent::OpenCode,
            )
            .unwrap();
        };

    // Turn 1: start and settle "acp-reuse", seed controlled pre-limit history,
    // then cross the 512-entry cap through the production notification handler
    // so "acp-reuse"'s Settled tombstone is actually evicted.
    send_acp(
        json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "acp-reuse",
            "kind": "execute",
            "status": "in_progress",
            "title": "git status",
            "rawInput": { "command": "git status" },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
    send_acp(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "acp-reuse",
            "kind": "execute",
            "status": "completed",
            "title": "git status",
            "rawInput": { "command": "git status" },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
    seed_reported_starts_to_limit_minus(
        &turn.state,
        &other,
        Agent::OpenCode,
        Some(runtime_token.clone()),
        1,
        1,
        "acp-seed",
    );
    for id in ["acp-fill-limit", "acp-fill-overflow"] {
        send_acp(
            json!({
                "sessionUpdate": "tool_call",
                "toolCallId": id,
                "kind": "execute",
                "status": "in_progress",
                "title": "git status",
                "rawInput": { "command": "git status" },
            }),
            &mut acp_turn_state,
            &mut recorder,
        );
    }

    // Turn 2 opens: reuse "acp-reuse", then evict its live worktree key via
    // controlled pre-limit seeding + production handler overflow.
    {
        let mut inner = turn.state.inner.lock().unwrap();
        let index = inner.find_session_index(&other).unwrap();
        inner.sessions[index].active_turn_generation = 2;
        engram_note_turn_started(&mut inner, index);
    }
    runtime_state.lock().unwrap().observation_turn_generation = Some(2);
    send_acp(
        json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "acp-reuse",
            "kind": "execute",
            "status": "in_progress",
            "title": "git status",
            "rawInput": { "command": "git status" },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
    seed_running_worktrees_to_limit_minus_one(&turn.state, &other, "acp-t2-seed");
    for id in ["acp-t2-fill-limit", "acp-t2-fill-overflow"] {
        send_acp(
            json!({
                "sessionUpdate": "tool_call",
                "toolCallId": id,
                "kind": "execute",
                "status": "in_progress",
                "title": "git status",
                "rawInput": { "command": "git status" },
            }),
            &mut acp_turn_state,
            &mut recorder,
        );
    }

    ordinary_launch_gate(&turn, &worktree, false);
    // Delayed turn 1 terminal arrives while turn 2 is open: ACP stamps it with
    // generation 2, but because ACP frames carry no wire turnId it must fail
    // closed after history eviction and fence the carried gate.
    send_acp(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "acp-reuse",
            "kind": "execute",
            "status": "completed",
            "title": "git status",
            "rawInput": { "command": "git status" },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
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
fn ordinary_codex_decline_after_history_eviction_keeps_shared_router_turn_proof() {
    let (turn, worktree) = ordinary_carried_turn("reported-start-codex-router-evict");
    let project_id = turn.record(|record| record.session.project_id.clone().unwrap());
    let other = create_test_project_session(&turn.state, Agent::Codex, &project_id, &worktree);
    let runtime_id = "codex-router-evict-rt";
    let runtime_token = RuntimeToken::Codex(runtime_id.to_owned());
    let (input_tx, _input_rx) = mpsc::channel();
    let pending_requests = Arc::new(Mutex::new(HashMap::new()));
    let sessions: SharedCodexSessionMap = SharedCodexSessions::new();
    let thread_sessions: SharedCodexThreadMap = Arc::new(Mutex::new(HashMap::new()));
    let thread_id = "thread-router-evict";
    let _parked = phase_sync::ParkedProcess::spawn();
    {
        let mut inner = turn.state.inner.lock().unwrap();
        let index = inner.find_session_index(&other).unwrap();
        inner.sessions[index].active_turn_generation = 1;
        inner.sessions[index].runtime = SessionRuntime::Codex(CodexRuntimeHandle {
            runtime_id: runtime_id.to_owned(),
            input_tx: input_tx.clone(),
            process: _parked.process.clone(),
            shared_session: None,
        });
    }
    {
        let mut map = sessions.lock().unwrap();
        let entry = map.entry(other.clone()).or_default();
        entry.thread_id = Some(thread_id.to_owned());
        entry.turn_id = Some("turn-1".to_owned());
        entry.turn_started = true;
        entry.turn_id_provisional = false;
        entry.active_turn_generation = Some(1);
    }
    thread_sessions
        .lock()
        .unwrap()
        .insert(thread_id.to_owned(), other.clone());

    let dispatch = |message: Value| {
        handle_shared_codex_app_server_message(
            &message,
            &turn.state,
            runtime_id,
            &pending_requests,
            &sessions,
            &thread_sessions,
            &input_tx,
        )
        .unwrap();
    };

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
        dispatch(json!({
            "method": "item/started",
            "params": {
                "threadId": thread_id,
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
    {
        let mut inner = turn.state.inner.lock().unwrap();
        let index = inner.find_session_index(&other).unwrap();
        inner.sessions[index].active_turn_generation = 2;
        engram_note_turn_started(&mut inner, index);
    }
    {
        let mut map = sessions.lock().unwrap();
        let entry = map.get_mut(&other).unwrap();
        entry.turn_id = Some("turn-2".to_owned());
        entry.turn_started = true;
        entry.turn_id_provisional = false;
        entry.active_turn_generation = Some(2);
    }

    dispatch(json!({
        "method": "item/started",
        "params": {
            "threadId": thread_id,
            "turnId": "turn-2",
            "item": {
                "type": "commandExecution",
                "id": "codex-declined-t2",
                "command": "git status",
            },
        },
    }));
    ordinary_launch_gate(&turn, &worktree, false);
    dispatch(json!({
        "method": "item/completed",
        "params": {
            "threadId": thread_id,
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
    let runtime_id = "codex-pre-evict-rt";
    let (input_tx, _input_rx) = mpsc::channel();
    let pending_requests = Arc::new(Mutex::new(HashMap::new()));
    let sessions: SharedCodexSessionMap = SharedCodexSessions::new();
    let thread_sessions: SharedCodexThreadMap = Arc::new(Mutex::new(HashMap::new()));
    let thread_id = "thread-pre-evict-gen";
    let _parked = phase_sync::ParkedProcess::spawn();
    {
        let mut inner = turn.state.inner.lock().unwrap();
        let index = inner.find_session_index(&other).unwrap();
        inner.sessions[index].active_turn_generation = 1;
        inner.sessions[index].runtime = SessionRuntime::Codex(CodexRuntimeHandle {
            runtime_id: runtime_id.to_owned(),
            input_tx: input_tx.clone(),
            process: _parked.process.clone(),
            shared_session: None,
        });
    }
    {
        let mut map = sessions.lock().unwrap();
        let entry = map.entry(other.clone()).or_default();
        entry.thread_id = Some(thread_id.to_owned());
        entry.turn_id = Some("turn-1".to_owned());
        entry.turn_started = true;
        entry.turn_id_provisional = false;
        entry.active_turn_generation = Some(1);
    }
    thread_sessions
        .lock()
        .unwrap()
        .insert(thread_id.to_owned(), other.clone());

    let dispatch = |message: Value| {
        handle_shared_codex_app_server_message(
            &message,
            &turn.state,
            runtime_id,
            &pending_requests,
            &sessions,
            &thread_sessions,
            &input_tx,
        )
        .unwrap();
    };

    // Turn 1 starts "cmd-gen-1" (no history eviction occurs).
    dispatch(json!({
        "method": "item/started",
        "params": {
            "threadId": thread_id,
            "turnId": "turn-1",
            "item": {
                "type": "commandExecution",
                "id": "cmd-gen-1",
                "command": "git status",
            },
        },
    }));

    // Turn 2 opens: live key is cleared and "cmd-gen-1" moves to PriorTurn.
    {
        let mut inner = turn.state.inner.lock().unwrap();
        let index = inner.find_session_index(&other).unwrap();
        inner.sessions[index].active_turn_generation = 2;
        engram_note_turn_started(&mut inner, index);
    }
    {
        let mut map = sessions.lock().unwrap();
        let entry = map.get_mut(&other).unwrap();
        entry.turn_id = Some("turn-2".to_owned());
        entry.turn_started = true;
        entry.turn_id_provisional = false;
        entry.active_turn_generation = Some(2);
    }

    ordinary_launch_gate(&turn, &worktree, false);

    // Terminal B (typed `item/completed`) carries wire-proven turnId "turn-2"
    // (!= turn 1 start): must fail closed even before any eviction, fence the
    // peer's carried gate, and leave Turn 1's start A unconsumed.
    dispatch(json!({
        "method": "item/completed",
        "params": {
            "threadId": thread_id,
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
    dispatch(json!({
        "method": "codex/event/item_completed",
        "params": {
            "conversationId": thread_id,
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
        let map = sessions.lock().unwrap();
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
    dispatch(json!({
        "method": "item/completed",
        "params": {
            "threadId": thread_id,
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
    dispatch(json!({
        "method": "item/completed",
        "params": {
            "threadId": thread_id,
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
fn opencode_statusless_description_records_command_without_cwd_and_blocks_mismatched_terminal() {
    // 1. OpenCode start with rawInput: None -> statusless description A (no
    // cwd) -> empty statusless update (must not erase A) -> live key loss ->
    // mismatched terminal B fails closed without consuming A; matching
    // terminal A still succeeds.
    let (turn, worktree) = ordinary_carried_turn("reported-start-opencode-desc");
    let project_id = turn.record(|record| record.session.project_id.clone().unwrap());
    let other = create_test_project_session(&turn.state, Agent::OpenCode, &project_id, &worktree);
    let runtime_token = RuntimeToken::Acp("opencode-desc-rt".to_owned());
    let runtime_state = Arc::new(Mutex::new(AcpRuntimeState {
        observation_turn_generation: Some(1),
        ..AcpRuntimeState::default()
    }));
    let (input_tx, _input_rx) = mpsc::channel();
    let mut acp_turn_state = AcpTurnState::default();
    let mut recorder = SessionRecorder::new(turn.state.clone(), other.clone());
    let send_acp =
        |update: Value, acp_turn_state: &mut AcpTurnState, recorder: &mut SessionRecorder| {
            handle_acp_notification(
                "session/update",
                &json!({ "params": { "update": update } }),
                &turn.state,
                &other,
                &runtime_token,
                &runtime_state,
                &input_tx,
                acp_turn_state,
                recorder,
                AcpAgent::OpenCode,
            )
            .unwrap();
        };

    // Start without rawInput and without cwd.
    send_acp(
        json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "oc-desc-a",
            "kind": "execute",
            "status": "in_progress",
            "title": "Run command",
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
    // An early statusless update with an explicit empty command string must
    // not record an empty command identity or conflict with the later command.
    send_acp(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "oc-desc-a",
            "kind": "execute",
            "title": "Run command",
            "rawInput": { "command": "" },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
    // Statusless description supplies command A without cwd.
    send_acp(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "oc-desc-a",
            "kind": "execute",
            "title": "git status",
            "rawInput": { "command": "git status" },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
    // Subsequent statusless updates without rawInput or with blank command
    // text must neither erase A nor poison it as Ambiguous.
    send_acp(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "oc-desc-a",
            "kind": "execute",
            "title": "Run command",
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
    for blank in ["", "   "] {
        send_acp(
            json!({
                "sessionUpdate": "tool_call_update",
                "toolCallId": "oc-desc-a",
                "kind": "execute",
                "title": "Run command",
                "rawInput": { "command": blank },
            }),
            &mut acp_turn_state,
            &mut recorder,
        );
    }

    // Lose live worktree key via turn boundary.
    {
        let mut inner = turn.state.inner.lock().unwrap();
        let index = inner.find_session_index(&other).unwrap();
        inner.sessions[index].active_turn_generation = 2;
        engram_note_turn_started(&mut inner, index);
    }
    runtime_state.lock().unwrap().observation_turn_generation = Some(2);

    ordinary_launch_gate(&turn, &worktree, false);
    // Terminal B with different command fails closed and leaves A unconsumed.
    send_acp(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "oc-desc-a",
            "kind": "execute",
            "status": "completed",
            "title": "touch forged.txt",
            "rawInput": { "command": "touch forged.txt" },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
    finish_run(&worktree, "passed", &"3".repeat(64));
    assert_carried_fence_custody(&turn, "ran a command there whose start TermAl was not told");

    // Control: matching terminal A still succeeds against the retained start A.
    reopen_peer_gate_turn(&turn);
    ordinary_launch_gate(&turn, &worktree, false);
    send_acp(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "oc-desc-a",
            "kind": "execute",
            "status": "completed",
            "title": "git status",
            "rawInput": { "command": "git status" },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
    assert_carried_gate_unfenced(&turn, &worktree);

    // 2. Conflicting statusless description marks the Open entry Ambiguous.
    reopen_peer_gate_turn(&turn);
    send_acp(
        json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "oc-desc-conflict",
            "kind": "execute",
            "status": "in_progress",
            "title": "Run command",
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
    send_acp(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "oc-desc-conflict",
            "kind": "execute",
            "rawInput": { "command": "git status" },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
    send_acp(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "oc-desc-conflict",
            "kind": "execute",
            "rawInput": { "command": "git diff" },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
    {
        let mut inner = turn.state.inner.lock().unwrap();
        let index = inner.find_session_index(&other).unwrap();
        inner.sessions[index].active_turn_generation = 3;
        engram_note_turn_started(&mut inner, index);
    }
    runtime_state.lock().unwrap().observation_turn_generation = Some(3);
    ordinary_launch_gate(&turn, &worktree, false);
    send_acp(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "oc-desc-conflict",
            "kind": "execute",
            "status": "completed",
            "rawInput": { "command": "git status" },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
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
    let flush_runtime_token = RuntimeToken::Acp("opencode-desc-flush-rt".to_owned());
    let flush_runtime_state = Arc::new(Mutex::new(AcpRuntimeState {
        observation_turn_generation: Some(1),
        ..AcpRuntimeState::default()
    }));
    let (flush_input_tx, _flush_input_rx) = mpsc::channel();
    let mut flush_acp_turn_state = AcpTurnState::default();
    let mut flush_recorder = SessionRecorder::new(flush_turn.state.clone(), flush_other.clone());
    let send_flush_acp =
        |update: Value, acp_turn_state: &mut AcpTurnState, recorder: &mut SessionRecorder| {
            handle_acp_notification(
                "session/update",
                &json!({ "params": { "update": update } }),
                &flush_turn.state,
                &flush_other,
                &flush_runtime_token,
                &flush_runtime_state,
                &flush_input_tx,
                acp_turn_state,
                recorder,
                AcpAgent::OpenCode,
            )
            .unwrap();
        };
    send_flush_acp(
        json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "oc-desc-flush",
            "kind": "execute",
            "status": "in_progress",
            "rawInput": { "command": "git status" },
        }),
        &mut flush_acp_turn_state,
        &mut flush_recorder,
    );
    send_flush_acp(
        json!({
            "sessionUpdate": "agent_thought_chunk",
            "content": { "text": "thinking before description" },
        }),
        &mut flush_acp_turn_state,
        &mut flush_recorder,
    );
    let state_for_hook = flush_turn.state.clone();
    let other_for_hook = flush_other.clone();
    crate::TEST_ACP_AFTER_THINKING_FLUSH.with(|slot| {
        *slot.borrow_mut() = Some(Box::new(move || {
            let mut inner = state_for_hook.inner.lock().unwrap();
            let index = inner.find_session_index(&other_for_hook).unwrap();
            inner.sessions[index].active_turn_generation = 2;
            engram_note_turn_started(&mut inner, index);
        }));
    });
    send_flush_acp(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "oc-desc-flush",
            "kind": "execute",
            "rawInput": { "command": "git diff" },
        }),
        &mut flush_acp_turn_state,
        &mut flush_recorder,
    );
    flush_runtime_state
        .lock()
        .unwrap()
        .observation_turn_generation = Some(2);
    ordinary_launch_gate(&flush_turn, &flush_worktree, false);
    // Because the post-flush re-check rejected the stale description, the
    // original "git status" start was not poisoned and still matches once.
    send_flush_acp(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "oc-desc-flush",
            "kind": "execute",
            "status": "completed",
            "rawInput": { "command": "git status" },
        }),
        &mut flush_acp_turn_state,
        &mut flush_recorder,
    );
    assert_carried_gate_unfenced(&flush_turn, &flush_worktree);

    // 4. A terminal frame never self-attests or creates a start on an unstarted
    // ID.
    reopen_peer_gate_turn(&turn);
    ordinary_launch_gate(&turn, &worktree, false);
    send_acp(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "oc-terminal-only",
            "kind": "execute",
            "status": "completed",
            "rawInput": { "command": "git status" },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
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
    let blank_runtime_token = RuntimeToken::Acp("opencode-blank-term-rt".to_owned());
    let blank_runtime_state = Arc::new(Mutex::new(AcpRuntimeState {
        observation_turn_generation: Some(1),
        ..AcpRuntimeState::default()
    }));
    let (blank_input_tx, _blank_input_rx) = mpsc::channel();
    let mut blank_acp_turn_state = AcpTurnState::default();
    let mut blank_recorder = SessionRecorder::new(blank_turn.state.clone(), blank_other.clone());
    let send_blank_acp =
        |update: Value, acp_turn_state: &mut AcpTurnState, recorder: &mut SessionRecorder| {
            handle_acp_notification(
                "session/update",
                &json!({ "params": { "update": update } }),
                &blank_turn.state,
                &blank_other,
                &blank_runtime_token,
                &blank_runtime_state,
                &blank_input_tx,
                acp_turn_state,
                recorder,
                AcpAgent::OpenCode,
            )
            .unwrap();
        };
    send_blank_acp(
        json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "oc-blank-term",
            "kind": "execute",
            "status": "in_progress",
            "rawInput": { "command": "git status" },
        }),
        &mut blank_acp_turn_state,
        &mut blank_recorder,
    );
    {
        let mut inner = blank_turn.state.inner.lock().unwrap();
        let index = inner.find_session_index(&blank_other).unwrap();
        inner.sessions[index].active_turn_generation = 2;
        engram_note_turn_started(&mut inner, index);
    }
    blank_runtime_state
        .lock()
        .unwrap()
        .observation_turn_generation = Some(2);
    ordinary_launch_gate(&blank_turn, &blank_worktree, false);
    send_blank_acp(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "oc-blank-term",
            "kind": "execute",
            "status": "completed",
            "title": "git status",
            "rawInput": { "command": "   " },
        }),
        &mut blank_acp_turn_state,
        &mut blank_recorder,
    );
    assert_carried_gate_unfenced(&blank_turn, &blank_worktree);

    // After the blank-command terminal settled the start, a duplicate terminal
    // fences a subsequent peer gate.
    reopen_peer_gate_turn(&blank_turn);
    ordinary_launch_gate(&blank_turn, &blank_worktree, false);
    send_blank_acp(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "oc-blank-term",
            "kind": "execute",
            "status": "completed",
            "title": "git status",
            "rawInput": { "command": "" },
        }),
        &mut blank_acp_turn_state,
        &mut blank_recorder,
    );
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
    let pending_requests = Arc::new(Mutex::new(HashMap::new()));
    let sessions: SharedCodexSessionMap = SharedCodexSessions::new();
    let thread_sessions: SharedCodexThreadMap = Arc::new(Mutex::new(HashMap::new()));
    let thread_id = "thread-drop-carried";
    {
        let mut map = sessions.lock().unwrap();
        let entry = map.entry(turn.session_id.clone()).or_default();
        entry.thread_id = Some(thread_id.to_owned());
        entry.turn_id = Some("turn-1".to_owned());
        entry.turn_started = true;
        entry.turn_id_provisional = false;
        entry.active_turn_generation = Some(turn1_gen);
    }
    thread_sessions
        .lock()
        .unwrap()
        .insert(thread_id.to_owned(), turn.session_id.clone());

    let dispatch = |message: Value| {
        handle_shared_codex_app_server_message(
            &message,
            &turn.state,
            &runtime_id,
            &pending_requests,
            &sessions,
            &thread_sessions,
            &input_tx,
        )
        .unwrap();
    };

    // Turn 1 starts a recognized Codex test through the shared router, then
    // closes Turn 1 while it is still running so it becomes a carried check.
    let carried_cmd = "cargo test --bin termal -- reported_starts";
    dispatch(json!({
        "method": "item/started",
        "params": {
            "threadId": thread_id,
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
    {
        let mut map = sessions.lock().unwrap();
        let entry = map.get_mut(&turn.session_id).unwrap();
        entry.turn_id = Some("turn-2".to_owned());
        entry.turn_started = true;
        entry.turn_id_provisional = false;
        entry.active_turn_generation = Some(turn2_gen);
    }
    dispatch(json!({
        "method": "item/started",
        "params": {
            "threadId": thread_id,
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
    dispatch(json!({
        "method": "item/completed",
        "params": {
            "threadId": thread_id,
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
    dispatch(json!({
        "method": "item/completed",
        "params": {
            "threadId": thread_id,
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
    let (input_tx, _input_rx) = mpsc::channel();
    let pending_requests = Arc::new(Mutex::new(HashMap::new()));
    let sessions: SharedCodexSessionMap = SharedCodexSessions::new();
    let thread_sessions: SharedCodexThreadMap = Arc::new(Mutex::new(HashMap::new()));
    let thread_id = "thread-deferred-legacy";
    let _parked = phase_sync::ParkedProcess::spawn();
    {
        let mut inner = turn.state.inner.lock().unwrap();
        let index = inner.find_session_index(&other).unwrap();
        inner.sessions[index].active_turn_generation = 1;
        inner.sessions[index].runtime = SessionRuntime::Codex(CodexRuntimeHandle {
            runtime_id: runtime_id.to_owned(),
            input_tx: input_tx.clone(),
            process: _parked.process.clone(),
            shared_session: None,
        });
    }
    {
        let mut map = sessions.lock().unwrap();
        let entry = map.entry(other.clone()).or_default();
        entry.thread_id = Some(thread_id.to_owned());
        entry.turn_id = Some("turn-1".to_owned());
        entry.turn_started = true;
        entry.turn_id_provisional = false;
        entry.active_turn_generation = Some(1);
    }
    thread_sessions
        .lock()
        .unwrap()
        .insert(thread_id.to_owned(), other.clone());

    let dispatch = |message: Value| {
        handle_shared_codex_app_server_message(
            &message,
            &turn.state,
            runtime_id,
            &pending_requests,
            &sessions,
            &thread_sessions,
            &input_tx,
        )
        .unwrap();
    };

    // Turn 1: seed controlled pre-limit history, then cross the 512-entry cap
    // through the production shared router so Turn 1 advances the eviction
    // watermark for `runtime_token`.
    seed_reported_starts_to_limit_minus(
        &turn.state,
        &other,
        Agent::Codex,
        Some(runtime_token.clone()),
        1,
        1,
        "codex-def-seed",
    );
    for id in ["codex-def-limit", "codex-def-overflow"] {
        dispatch(json!({
            "method": "item/started",
            "params": {
                "threadId": thread_id,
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
    {
        let mut inner = turn.state.inner.lock().unwrap();
        let index = inner.find_session_index(&other).unwrap();
        inner.sessions[index].active_turn_generation = 2;
        engram_note_turn_started(&mut inner, index);
    }
    {
        let mut map = sessions.lock().unwrap();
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
    dispatch(json!({
        "method": "item/started",
        "params": {
            "threadId": thread_id,
            "item": {
                "type": "commandExecution",
                "id": "codex-deferred-decline",
                "command": selected_full_cmd,
            },
        },
    }));
    dispatch(json!({
        "method": "codex/event/item_completed",
        "params": {
            "conversationId": thread_id,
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
    dispatch(json!({
        "method": "turn/started",
        "params": {
            "threadId": thread_id,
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
    dispatch(json!({
        "method": "codex/event/item_completed",
        "params": {
            "conversationId": thread_id,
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
fn opencode_contradictory_statusless_description_after_worktree_eviction_fences_peer_gate() {
    let (turn, worktree) = ordinary_carried_turn("reported-start-opencode-evict-desc");
    let project_id = turn.record(|record| record.session.project_id.clone().unwrap());
    let other = create_test_project_session(&turn.state, Agent::OpenCode, &project_id, &worktree);
    let runtime_token = RuntimeToken::Acp("opencode-evict-desc-rt".to_owned());
    let runtime_state = Arc::new(Mutex::new(AcpRuntimeState {
        observation_turn_generation: Some(1),
        ..AcpRuntimeState::default()
    }));
    let (input_tx, _input_rx) = mpsc::channel();
    let _parked = phase_sync::ParkedProcess::spawn();
    let mut acp_turn_state = AcpTurnState::default();
    let mut recorder = SessionRecorder::new(turn.state.clone(), other.clone());
    let send_acp =
        |update: Value, acp_turn_state: &mut AcpTurnState, recorder: &mut SessionRecorder| {
            handle_acp_notification(
                "session/update",
                &json!({ "params": { "update": update } }),
                &turn.state,
                &other,
                &runtime_token,
                &runtime_state,
                &input_tx,
                acp_turn_state,
                recorder,
                AcpAgent::OpenCode,
            )
            .unwrap();
        };
    {
        let mut inner = turn.state.inner.lock().unwrap();
        let index = inner.find_session_index(&other).unwrap();
        inner.sessions[index].active_turn_generation = 1;
        inner.sessions[index].runtime = SessionRuntime::Acp(AcpRuntimeHandle {
            runtime_id: "opencode-evict-desc-rt".to_owned(),
            agent: AcpAgent::OpenCode,
            input_tx: input_tx.clone(),
            #[cfg(windows)]
            process_tree: None,
            process: _parked.process.clone(),
            turn_lifecycle: Arc::new((Mutex::new(false), Condvar::new())),
        });
    }

    // Start explicit-ID read-only command in the unbound OpenCode session.
    send_acp(
        json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "oc-evict-desc",
            "kind": "execute",
            "title": "Run command",
            "status": "pending",
            "rawInput": { "command": "git status" },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );

    // Evict "oc-evict-desc" past the 64-entry `running_command_worktrees` limit
    // via pre-limit seeding + a real overflow `tool_call` notification.
    seed_running_worktrees_for_eviction(&turn.state, &other, &["oc-evict-desc"], "oc-evict-filler");
    send_acp(
        json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "oc-evict-trigger",
            "kind": "execute",
            "title": "Run command",
            "status": "pending",
            "rawInput": { "command": "git status" },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
    {
        let inner = turn.state.inner.lock().unwrap();
        let index = inner.find_session_index(&other).unwrap();
        assert!(
            !inner.sessions[index]
                .engram
                .running_command_worktrees
                .iter()
                .any(|(key, _)| key == "oc-evict-desc"),
            "live worktree key must be evicted before statusless contradiction arrives"
        );
    }

    ordinary_launch_gate(&turn, &worktree, false);

    // Statusless update naming a different, potentially writing command must
    // invalidate the evicted retained start without re-inserting it into
    // `running_command_worktrees`.
    send_acp(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "oc-evict-desc",
            "kind": "execute",
            "rawInput": { "command": "touch pwned.txt" },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
    {
        let inner = turn.state.inner.lock().unwrap();
        let index = inner.find_session_index(&other).unwrap();
        assert!(
            !inner.sessions[index]
                .engram
                .running_command_worktrees
                .iter()
                .any(|(key, _)| key == "oc-evict-desc"),
            "statusless description must not restore live worktree ownership"
        );
    }

    // Sparse terminal without `rawInput` must fail closed and fence the peer gate.
    send_acp(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "oc-evict-desc",
            "kind": "execute",
            "status": "completed",
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
    finish_run(&worktree, "passed", &"d".repeat(64));
    assert_carried_fence_custody(&turn, "ran a command there whose start TermAl was not told");
}

#[test]
fn opencode_matching_in_progress_after_worktree_eviction_and_second_eviction_preserves_peer_gate() {
    let (turn, worktree) = ordinary_carried_turn("reported-start-opencode-evict-prog");
    let project_id = turn.record(|record| record.session.project_id.clone().unwrap());
    let other = create_test_project_session(&turn.state, Agent::OpenCode, &project_id, &worktree);
    let runtime_token = RuntimeToken::Acp("opencode-evict-prog-rt".to_owned());
    let runtime_state = Arc::new(Mutex::new(AcpRuntimeState {
        observation_turn_generation: Some(1),
        ..AcpRuntimeState::default()
    }));
    let (input_tx, _input_rx) = mpsc::channel();
    let _parked = phase_sync::ParkedProcess::spawn();
    let mut acp_turn_state = AcpTurnState::default();
    let mut recorder = SessionRecorder::new(turn.state.clone(), other.clone());
    let send_acp =
        |update: Value, acp_turn_state: &mut AcpTurnState, recorder: &mut SessionRecorder| {
            handle_acp_notification(
                "session/update",
                &json!({ "params": { "update": update } }),
                &turn.state,
                &other,
                &runtime_token,
                &runtime_state,
                &input_tx,
                acp_turn_state,
                recorder,
                AcpAgent::OpenCode,
            )
            .unwrap();
        };
    {
        let mut inner = turn.state.inner.lock().unwrap();
        let index = inner.find_session_index(&other).unwrap();
        inner.sessions[index].active_turn_generation = 1;
        inner.sessions[index].runtime = SessionRuntime::Acp(AcpRuntimeHandle {
            runtime_id: "opencode-evict-prog-rt".to_owned(),
            agent: AcpAgent::OpenCode,
            input_tx: input_tx.clone(),
            #[cfg(windows)]
            process_tree: None,
            process: _parked.process.clone(),
            turn_lifecycle: Arc::new((Mutex::new(false), Condvar::new())),
        });
    }

    // Start three explicit-ID pending calls: one for the positive continuation
    // path and two for negative controls (duplicate create & conflicting
    // progress after eviction).
    for id in [
        "oc-evict-prog",
        "oc-evict-dup-create",
        "oc-evict-conflict-prog",
    ] {
        send_acp(
            json!({
                "sessionUpdate": "tool_call",
                "toolCallId": id,
                "kind": "execute",
                "title": "Run command",
                "status": "pending",
                "rawInput": { "command": "git status" },
            }),
            &mut acp_turn_state,
            &mut recorder,
        );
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
        send_acp(
            json!({
                "sessionUpdate": "tool_call",
                "toolCallId": format!("oc-prog-evict-1-trigger-{idx}"),
                "kind": "execute",
                "title": "Run command",
                "status": "pending",
                "rawInput": { "command": "git status" },
            }),
            &mut acp_turn_state,
            &mut recorder,
        );
    }
    {
        let inner = turn.state.inner.lock().unwrap();
        let index = inner.find_session_index(&other).unwrap();
        for id in [
            "oc-evict-prog",
            "oc-evict-dup-create",
            "oc-evict-conflict-prog",
        ] {
            assert!(
                !inner.sessions[index]
                    .engram
                    .running_command_worktrees
                    .iter()
                    .any(|(key, _)| key == id),
                "{id} must be evicted before progress update"
            );
        }
    }

    // 1. Positive path: matching `in_progress` update continues the evicted
    //    `pending` call and re-places it in `running_command_worktrees`.
    send_acp(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "oc-evict-prog",
            "kind": "execute",
            "status": "in_progress",
            "rawInput": { "command": "git status" },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
    // 2. Negative control: duplicate `tool_call` create (not progress update)
    //    still marks the evicted entry Ambiguous.
    send_acp(
        json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "oc-evict-dup-create",
            "kind": "execute",
            "title": "Run command",
            "status": "pending",
            "rawInput": { "command": "git status" },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
    // 3. Negative control: conflicting `in_progress` command still marks the
    //    evicted entry Ambiguous.
    send_acp(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "oc-evict-conflict-prog",
            "kind": "execute",
            "status": "in_progress",
            "rawInput": { "command": "touch conflict.txt" },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );

    {
        let inner = turn.state.inner.lock().unwrap();
        let index = inner.find_session_index(&other).unwrap();
        assert!(
            inner.sessions[index]
                .engram
                .running_command_worktrees
                .iter()
                .any(|(key, _)| key == "oc-evict-prog"),
            "matching in_progress update must restore live worktree entry"
        );
        for refused in ["oc-evict-dup-create", "oc-evict-conflict-prog"] {
            assert!(
                !inner.sessions[index]
                    .engram
                    .running_command_worktrees
                    .iter()
                    .any(|(key, _)| key == refused),
                "unconfirmed or duplicate start {refused} must not restore live worktree entry"
            );
        }
    }

    // Second eviction drops the reinstated `oc-evict-prog` slot again via
    // pre-limit seeding + 1 real overflow frame.
    seed_running_worktrees_for_eviction(
        &turn.state,
        &other,
        &["oc-evict-prog"],
        "oc-prog-evict-2-pad",
    );
    send_acp(
        json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "oc-prog-evict-2-trigger-0",
            "kind": "execute",
            "title": "Run command",
            "status": "pending",
            "rawInput": { "command": "git status" },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );

    // Matching terminal for "oc-evict-prog" must NOT fence the peer gate.
    ordinary_launch_gate(&turn, &worktree, false);
    send_acp(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "oc-evict-prog",
            "kind": "execute",
            "status": "completed",
            "rawInput": { "command": "git status" },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
    assert_carried_gate_unfenced(&turn, &worktree);

    // Negative control: duplicate create after second eviction MUST fence.
    reopen_peer_gate_turn(&turn);
    ordinary_launch_gate(&turn, &worktree, false);
    send_acp(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "oc-evict-dup-create",
            "kind": "execute",
            "status": "completed",
            "rawInput": { "command": "git status" },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
    finish_run(&worktree, "passed", &"e".repeat(64));
    assert_carried_fence_custody(&turn, "ran a command there whose start TermAl was not told");

    // Negative control: conflicting progress after second eviction MUST fence.
    reopen_peer_gate_turn(&turn);
    ordinary_launch_gate(&turn, &worktree, false);
    send_acp(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "oc-evict-conflict-prog",
            "kind": "execute",
            "status": "completed",
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
    finish_run(&worktree, "passed", &"f".repeat(64));
    assert_carried_fence_custody(&turn, "ran a command there whose start TermAl was not told");

    // Negative control: genuinely unreported command terminal MUST fence.
    reopen_peer_gate_turn(&turn);
    ordinary_launch_gate(&turn, &worktree, false);
    send_acp(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "oc-never-started",
            "kind": "execute",
            "status": "completed",
            "rawInput": { "command": "git status" },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
    finish_run(&worktree, "passed", &"0".repeat(64));
    assert_carried_fence_custody(&turn, "ran a command there whose start TermAl was not told");
}

#[test]
fn bound_opencode_cwd_only_and_terminal_worktree_reinstatement_preserve_ownership_and_settlement() {
    let (turn, worktree) = ordinary_carried_turn("reported-start-opencode-bound-reinst");
    let (project_id, binding, trace_template) = turn.record(|record| {
        (
            record.session.project_id.clone().unwrap(),
            record.engram.work_binding.clone().unwrap(),
            record.engram.unadmitted_active_turn.clone().unwrap(),
        )
    });
    let other = create_test_project_session(&turn.state, Agent::OpenCode, &project_id, &worktree);
    let runtime_token = RuntimeToken::Acp("opencode-bound-reinst-rt".to_owned());
    let runtime_state = Arc::new(Mutex::new(AcpRuntimeState {
        observation_turn_generation: Some(1),
        ..AcpRuntimeState::default()
    }));
    let (input_tx, _input_rx) = mpsc::channel();
    let _parked = phase_sync::ParkedProcess::spawn();
    let mut acp_turn_state = AcpTurnState::default();
    let mut recorder = SessionRecorder::new(turn.state.clone(), other.clone());
    let send_acp =
        |update: Value, acp_turn_state: &mut AcpTurnState, recorder: &mut SessionRecorder| {
            handle_acp_notification(
                "session/update",
                &json!({ "params": { "update": update } }),
                &turn.state,
                &other,
                &runtime_token,
                &runtime_state,
                &input_tx,
                acp_turn_state,
                recorder,
                AcpAgent::OpenCode,
            )
            .unwrap();
        };
    {
        let mut inner = turn.state.inner.lock().unwrap();
        let index = inner.find_session_index(&other).unwrap();
        let mut other_trace = trace_template;
        other_trace.generation = 1;
        other_trace.host_turn_ref = "bound-opencode-reinst-turn".to_owned();
        inner.sessions[index].active_turn_generation = 1;
        inner.sessions[index].engram.work_binding = Some(binding);
        inner.sessions[index].engram.unadmitted_active_turn = Some(other_trace);
        inner.sessions[index].runtime = SessionRuntime::Acp(AcpRuntimeHandle {
            runtime_id: "opencode-bound-reinst-rt".to_owned(),
            agent: AcpAgent::OpenCode,
            input_tx: input_tx.clone(),
            #[cfg(windows)]
            process_tree: None,
            process: _parked.process.clone(),
            turn_lifecycle: Arc::new((Mutex::new(false), Condvar::new())),
        });
    }

    // Start two explicit-ID pending calls in the bound OpenCode session so both
    // occupy `running_command_keys` and `running_command_worktrees`.
    for id in ["oc-bound-cwd", "oc-bound-term"] {
        send_acp(
            json!({
                "sessionUpdate": "tool_call",
                "toolCallId": id,
                "kind": "execute",
                "title": "Run command",
                "status": "pending",
                "rawInput": { "command": "git status" },
            }),
            &mut acp_turn_state,
            &mut recorder,
        );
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
        send_acp(
            json!({
                "sessionUpdate": "tool_call",
                "toolCallId": format!("oc-bound-evict-1-trigger-{idx}"),
                "kind": "execute",
                "title": "Run command",
                "status": "pending",
                "rawInput": { "command": "git status" },
            }),
            &mut acp_turn_state,
            &mut recorder,
        );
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
    send_acp(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "oc-bound-cwd",
            "kind": "execute",
            "rawInput": { "cwd": worktree.to_string_lossy() },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
    {
        let inner = turn.state.inner.lock().unwrap();
        let index = inner.find_session_index(&other).unwrap();
        assert!(
            inner.sessions[index]
                .engram
                .running_command_worktrees
                .iter()
                .any(|(key, _)| key == "oc-bound-cwd"),
            "cwd-only update on bound key must re-insert running_command_worktrees"
        );
    }
    send_acp(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "oc-bound-cwd",
            "kind": "execute",
            "status": "in_progress",
            "rawInput": { "command": "git status" },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
    seed_running_worktrees_for_eviction(
        &turn.state,
        &other,
        &["oc-bound-cwd"],
        "oc-bound-evict-2-pad",
    );
    send_acp(
        json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "oc-bound-evict-2-trigger",
            "kind": "execute",
            "title": "Run command",
            "status": "pending",
            "rawInput": { "command": "git status" },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
    // Deliver the matching sparse terminal after the second worktree eviction:
    // if the earlier cwd-only update had cleared `LiveOwner`, the `in_progress`
    // update would have marked the entry `Ambiguous`, causing this completion
    // to fence the peer gate as `UnreportedCommand`.
    ordinary_launch_gate(&turn, &worktree, false);
    send_acp(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "oc-bound-cwd",
            "kind": "execute",
            "status": "completed",
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
    assert_carried_gate_unfenced(&turn, &worktree);

    // Sequence 2: matching terminal carrying `rawInput.command` for the
    // still-evicted bound call "oc-bound-term" runs ACP's terminal description
    // (which passes `explicit_id: None`) and then completes it; the terminal
    // must reinstate live ownership only for the verified pre-existing start
    // and settle it so a subsequent duplicate sparse terminal fences the peer
    // carried gate.
    send_acp(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "oc-bound-term",
            "kind": "execute",
            "status": "completed",
            "rawInput": { "command": "git status" },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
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
    send_acp(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "oc-bound-term",
            "kind": "execute",
            "status": "completed",
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
    finish_run(&worktree, "passed", &"1".repeat(64));
    assert_carried_fence_custody(&turn, "ran a command there whose start TermAl was not told");
}

#[test]
fn contradictory_terminal_requires_explicit_command_match_for_sparse_followup_and_retires_live_owner()
 {
    let (turn, worktree) = ordinary_carried_turn("reported-start-contradict-sparse");
    let (project_id, binding, trace_template) = turn.record(|record| {
        (
            record.session.project_id.clone().unwrap(),
            record.engram.work_binding.clone().unwrap(),
            record.engram.unadmitted_active_turn.clone().unwrap(),
        )
    });

    // Part A: unbound OpenCode session — evicted start `"git status"` sees a
    // contradictory terminal `"touch evil.txt"`, then a sparse terminal (no
    // `rawInput`), then a positively matching terminal `"git status"`, then a
    // duplicate.
    let unbound = create_test_project_session(&turn.state, Agent::OpenCode, &project_id, &worktree);
    let unbound_rt = RuntimeToken::Acp("opencode-contradict-unbound-rt".to_owned());
    let unbound_state = Arc::new(Mutex::new(AcpRuntimeState {
        observation_turn_generation: Some(1),
        ..AcpRuntimeState::default()
    }));
    let (input_tx, _input_rx) = mpsc::channel();
    let _parked = phase_sync::ParkedProcess::spawn();
    let mut unbound_turn_state = AcpTurnState::default();
    let mut unbound_recorder = SessionRecorder::new(turn.state.clone(), unbound.clone());
    let send_unbound =
        |update: Value, acp_turn_state: &mut AcpTurnState, recorder: &mut SessionRecorder| {
            handle_acp_notification(
                "session/update",
                &json!({ "params": { "update": update } }),
                &turn.state,
                &unbound,
                &unbound_rt,
                &unbound_state,
                &input_tx,
                acp_turn_state,
                recorder,
                AcpAgent::OpenCode,
            )
            .unwrap();
        };
    {
        let mut inner = turn.state.inner.lock().unwrap();
        let index = inner.find_session_index(&unbound).unwrap();
        inner.sessions[index].active_turn_generation = 1;
        inner.sessions[index].runtime = SessionRuntime::Acp(AcpRuntimeHandle {
            runtime_id: "opencode-contradict-unbound-rt".to_owned(),
            agent: AcpAgent::OpenCode,
            input_tx: input_tx.clone(),
            #[cfg(windows)]
            process_tree: None,
            process: _parked.process.clone(),
            turn_lifecycle: Arc::new((Mutex::new(false), Condvar::new())),
        });
    }

    send_unbound(
        json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "oc-unbound-contradict",
            "kind": "execute",
            "title": "Run command",
            "status": "pending",
            "rawInput": { "command": "git status" },
        }),
        &mut unbound_turn_state,
        &mut unbound_recorder,
    );
    seed_running_worktrees_for_eviction(
        &turn.state,
        &unbound,
        &["oc-unbound-contradict"],
        "oc-unbound-evict-pad",
    );
    send_unbound(
        json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "oc-unbound-evict-trigger",
            "kind": "execute",
            "title": "Run command",
            "status": "pending",
            "rawInput": { "command": "git status" },
        }),
        &mut unbound_turn_state,
        &mut unbound_recorder,
    );

    // 1. Contradictory terminal B != A fences and latches
    //    `require_explicit_command_match`.
    ordinary_launch_gate(&turn, &worktree, false);
    send_unbound(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "oc-unbound-contradict",
            "kind": "execute",
            "status": "completed",
            "rawInput": { "command": "touch evil.txt" },
        }),
        &mut unbound_turn_state,
        &mut unbound_recorder,
    );
    finish_run(&worktree, "passed", &"a".repeat(64));
    assert_carried_fence_custody(&turn, "ran a command there whose start TermAl was not told");

    // 2. Subsequent sparse terminal (no `rawInput`) MUST also fence.
    reopen_peer_gate_turn(&turn);
    ordinary_launch_gate(&turn, &worktree, false);
    send_unbound(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "oc-unbound-contradict",
            "kind": "execute",
            "status": "completed",
        }),
        &mut unbound_turn_state,
        &mut unbound_recorder,
    );
    finish_run(&worktree, "passed", &"b".repeat(64));
    assert_carried_fence_custody(&turn, "ran a command there whose start TermAl was not told");

    // 3. Positively matching terminal naming A ("git status") still matches and
    //    settles once; a subsequent duplicate fences.
    reopen_peer_gate_turn(&turn);
    ordinary_launch_gate(&turn, &worktree, false);
    send_unbound(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "oc-unbound-contradict",
            "kind": "execute",
            "status": "completed",
            "rawInput": { "command": "git status" },
        }),
        &mut unbound_turn_state,
        &mut unbound_recorder,
    );
    assert_carried_gate_unfenced(&turn, &worktree);

    reopen_peer_gate_turn(&turn);
    ordinary_launch_gate(&turn, &worktree, false);
    send_unbound(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "oc-unbound-contradict",
            "kind": "execute",
            "status": "completed",
            "rawInput": { "command": "git status" },
        }),
        &mut unbound_turn_state,
        &mut unbound_recorder,
    );
    finish_run(&worktree, "passed", &"c".repeat(64));
    assert_carried_fence_custody(&turn, "ran a command there whose start TermAl was not told");

    // Part B: bound live OpenCode session — live start `"git status"` receives
    // a contradictory terminal `"touch evil.txt"` while still in
    // `running_command_worktrees`, retiring `LiveOwner` and latching
    // `require_explicit_command_match`.
    let bound = create_test_project_session(&turn.state, Agent::OpenCode, &project_id, &worktree);
    let bound_rt = RuntimeToken::Acp("opencode-contradict-bound-rt".to_owned());
    let bound_state = Arc::new(Mutex::new(AcpRuntimeState {
        observation_turn_generation: Some(1),
        ..AcpRuntimeState::default()
    }));
    let mut bound_turn_state = AcpTurnState::default();
    let mut bound_recorder = SessionRecorder::new(turn.state.clone(), bound.clone());
    let send_bound =
        |update: Value, acp_turn_state: &mut AcpTurnState, recorder: &mut SessionRecorder| {
            handle_acp_notification(
                "session/update",
                &json!({ "params": { "update": update } }),
                &turn.state,
                &bound,
                &bound_rt,
                &bound_state,
                &input_tx,
                acp_turn_state,
                recorder,
                AcpAgent::OpenCode,
            )
            .unwrap();
        };
    {
        let mut inner = turn.state.inner.lock().unwrap();
        let index = inner.find_session_index(&bound).unwrap();
        let mut bound_trace = trace_template;
        bound_trace.generation = 1;
        bound_trace.host_turn_ref = "bound-opencode-contradict-turn".to_owned();
        inner.sessions[index].active_turn_generation = 1;
        inner.sessions[index].engram.work_binding = Some(binding);
        inner.sessions[index].engram.unadmitted_active_turn = Some(bound_trace);
        inner.sessions[index].runtime = SessionRuntime::Acp(AcpRuntimeHandle {
            runtime_id: "opencode-contradict-bound-rt".to_owned(),
            agent: AcpAgent::OpenCode,
            input_tx: input_tx.clone(),
            #[cfg(windows)]
            process_tree: None,
            process: _parked.process.clone(),
            turn_lifecycle: Arc::new((Mutex::new(false), Condvar::new())),
        });
    }

    send_bound(
        json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "oc-bound-contradict",
            "kind": "execute",
            "title": "Run command",
            "status": "pending",
            "rawInput": { "command": "git status" },
        }),
        &mut bound_turn_state,
        &mut bound_recorder,
    );
    // Live contradictory terminal removes the live key, retires `LiveOwner`,
    // and latches `require_explicit_command_match`.
    send_bound(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "oc-bound-contradict",
            "kind": "execute",
            "status": "completed",
            "rawInput": { "command": "touch evil.txt" },
        }),
        &mut bound_turn_state,
        &mut bound_recorder,
    );
    {
        let inner = turn.state.inner.lock().unwrap();
        let index = inner.find_session_index(&bound).unwrap();
        assert!(
            !inner.sessions[index]
                .engram
                .running_command_worktrees
                .iter()
                .any(|(key, _)| key == "oc-bound-contradict"),
            "contradictory live terminal must remove running_command_worktrees entry"
        );
    }

    // Subsequent sparse terminal (no `rawInput`) MUST fence the peer gate.
    reopen_peer_gate_turn(&turn);
    ordinary_launch_gate(&turn, &worktree, false);
    send_bound(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "oc-bound-contradict",
            "kind": "execute",
            "status": "completed",
        }),
        &mut bound_turn_state,
        &mut bound_recorder,
    );
    finish_run(&worktree, "passed", &"d".repeat(64));
    assert_carried_fence_custody(&turn, "ran a command there whose start TermAl was not told");

    // Sparse `in_progress` after retired live ownership must mark the entry
    // Ambiguous without restoring a raw worktree slot; even a subsequent
    // matching `"git status"` terminal then fails closed.
    send_bound(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "oc-bound-contradict",
            "kind": "execute",
            "status": "in_progress",
        }),
        &mut bound_turn_state,
        &mut bound_recorder,
    );
    {
        let inner = turn.state.inner.lock().unwrap();
        let index = inner.find_session_index(&bound).unwrap();
        assert!(
            !inner.sessions[index]
                .engram
                .running_command_worktrees
                .iter()
                .any(|(key, _)| key == "oc-bound-contradict"),
            "sparse in_progress after retired live ownership must not restore running_command_worktrees"
        );
    }
    reopen_peer_gate_turn(&turn);
    ordinary_launch_gate(&turn, &worktree, false);
    send_bound(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "oc-bound-contradict",
            "kind": "execute",
            "status": "completed",
        }),
        &mut bound_turn_state,
        &mut bound_recorder,
    );
    finish_run(&worktree, "passed", &"e".repeat(64));
    assert_carried_fence_custody(&turn, "ran a command there whose start TermAl was not told");

    // Because `in_progress` marked the retired entry `Ambiguous`, even an
    // explicit `"git status"` terminal now fails closed.
    let mut inner = turn.state.inner.lock().unwrap();
    assert!(!inner.engram_reported_command_starts.observe_finish(
        &bound,
        Agent::OpenCode,
        Some(bound_rt),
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
    let worktree_a = turn_b.root.join(".worktrees").join("contradict-wt-a");
    fs::create_dir_all(&worktree_a).unwrap();
    fs::write(
        worktree_a.join(".git"),
        "gitdir: ../.git/worktrees/contradict-wt-a\n",
    )
    .unwrap();
    let other_c =
        create_test_project_session(&turn_b.state, Agent::OpenCode, &project_b, &worktree_a);
    let other_c_rt = RuntimeToken::Acp("opencode-contradict-uncovered-b-rt".to_owned());
    let other_c_state = Arc::new(Mutex::new(AcpRuntimeState {
        observation_turn_generation: Some(1),
        ..AcpRuntimeState::default()
    }));
    let mut other_c_turn_state = AcpTurnState::default();
    let mut other_c_recorder = SessionRecorder::new(turn_b.state.clone(), other_c.clone());
    let send_c =
        |update: Value, acp_turn_state: &mut AcpTurnState, recorder: &mut SessionRecorder| {
            handle_acp_notification(
                "session/update",
                &json!({ "params": { "update": update } }),
                &turn_b.state,
                &other_c,
                &other_c_rt,
                &other_c_state,
                &input_tx,
                acp_turn_state,
                recorder,
                AcpAgent::OpenCode,
            )
            .unwrap();
        };
    {
        let mut inner = turn_b.state.inner.lock().unwrap();
        let index = inner.find_session_index(&other_c).unwrap();
        inner.sessions[index].active_turn_generation = 1;
        inner.sessions[index].runtime = SessionRuntime::Acp(AcpRuntimeHandle {
            runtime_id: "opencode-contradict-uncovered-b-rt".to_owned(),
            agent: AcpAgent::OpenCode,
            input_tx: input_tx.clone(),
            #[cfg(windows)]
            process_tree: None,
            process: _parked.process.clone(),
            turn_lifecycle: Arc::new((Mutex::new(false), Condvar::new())),
        });
    }
    send_c(
        json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "oc-orig-at-a",
            "kind": "execute",
            "title": "Run command",
            "status": "in_progress",
            "rawInput": {
                "command": "touch original",
                "cwd": worktree_a.to_string_lossy(),
            },
        }),
        &mut other_c_turn_state,
        &mut other_c_recorder,
    );
    send_c(
        json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "oc-covered-at-b",
            "kind": "execute",
            "title": "Run command",
            "status": "in_progress",
            "rawInput": {
                "command": "touch covered",
                "cwd": worktree_b.to_string_lossy(),
            },
        }),
        &mut other_c_turn_state,
        &mut other_c_recorder,
    );
    // Drop live keys via turn rollover so both unsettled starts enter
    // `!live_in_collections`.
    {
        let mut inner = turn_b.state.inner.lock().unwrap();
        let index = inner.find_session_index(&other_c).unwrap();
        inner.sessions[index].active_turn_generation = 2;
        engram_note_turn_started(&mut inner, index);
    }
    other_c_state.lock().unwrap().observation_turn_generation = Some(2);

    // 1. Contradictory terminal `"touch other"` at previously uncovered B must
    //    fence B independently without marking B covered or enriching the
    //    unsettled `"touch original"` entry.
    ordinary_launch_gate(&turn_b, &worktree_b, false);
    send_c(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "oc-orig-at-a",
            "kind": "execute",
            "status": "completed",
            "rawInput": {
                "command": "touch other",
                "cwd": worktree_b.to_string_lossy(),
            },
        }),
        &mut other_c_turn_state,
        &mut other_c_recorder,
    );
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
                Some(&other_c_rt),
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
    send_c(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "oc-orig-at-a",
            "kind": "execute",
            "status": "completed",
            "rawInput": {
                "command": "touch original",
                "cwd": worktree_b.to_string_lossy(),
            },
        }),
        &mut other_c_turn_state,
        &mut other_c_recorder,
    );
    finish_run(&worktree_b, "passed", &"1".repeat(64));
    assert_carried_fence_custody(&turn_b, "ran a `touch` command there");

    // 3a. Control: genuinely covered `"touch covered"` started at B settles
    //     with no spurious fence on B.
    reopen_peer_gate_turn(&turn_b);
    ordinary_launch_gate(&turn_b, &worktree_b, false);
    send_c(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "oc-covered-at-b",
            "kind": "execute",
            "status": "completed",
            "rawInput": {
                "command": "touch covered",
                "cwd": worktree_b.to_string_lossy(),
            },
        }),
        &mut other_c_turn_state,
        &mut other_c_recorder,
    );
    assert_carried_gate_unfenced(&turn_b, &worktree_b);

    // 3b. Control: truly unreported start fences as unreported.
    reopen_peer_gate_turn(&turn);
    ordinary_launch_gate(&turn, &worktree, false);
    send_unbound(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "oc-never-started-control",
            "kind": "execute",
            "status": "completed",
            "rawInput": {
                "command": "touch unreported",
                "cwd": worktree.to_string_lossy(),
            },
        }),
        &mut unbound_turn_state,
        &mut unbound_recorder,
    );
    finish_run(&worktree, "passed", &"2".repeat(64));
    assert_carried_fence_custody(&turn, "whose start TermAl was not told");

    // 4. Part C (live ACP key): start `"touch live-orig"` at `worktree_a` and
    //    keep its raw key LIVE (`running_command_worktrees` still holds it).
    //    Deliver a contradictory terminal `"touch live-other"` naming `worktree_b`
    //    while still live: B MUST be fenced independently, B MUST NOT be marked
    //    covered on the unsettled original, and after opening a NEW peer gate in
    //    B, the positively matching terminal `"touch live-orig"` with `cwd: worktree_b`
    //    MUST fence B again.
    send_c(
        json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "oc-live-orig-at-a",
            "kind": "execute",
            "title": "Run command",
            "status": "in_progress",
            "rawInput": {
                "command": "touch live-orig",
                "cwd": worktree_a.to_string_lossy(),
            },
        }),
        &mut other_c_turn_state,
        &mut other_c_recorder,
    );
    {
        let inner = turn_b.state.inner.lock().unwrap();
        let index = inner.find_session_index(&other_c).unwrap();
        assert!(
            inner.sessions[index]
                .engram
                .running_command_worktrees
                .iter()
                .any(|(key, _)| key == "oc-live-orig-at-a"),
            "oc-live-orig-at-a must still be live before contradictory terminal"
        );
    }
    reopen_peer_gate_turn(&turn_b);
    ordinary_launch_gate(&turn_b, &worktree_b, false);
    send_c(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "oc-live-orig-at-a",
            "kind": "execute",
            "status": "completed",
            "rawInput": {
                "command": "touch live-other",
                "cwd": worktree_b.to_string_lossy(),
            },
        }),
        &mut other_c_turn_state,
        &mut other_c_recorder,
    );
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
                Some(&other_c_rt),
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
    send_c(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "oc-live-orig-at-a",
            "kind": "execute",
            "status": "completed",
            "rawInput": {
                "command": "touch live-orig",
                "cwd": worktree_b.to_string_lossy(),
            },
        }),
        &mut other_c_turn_state,
        &mut other_c_recorder,
    );
    finish_run(&worktree_b, "passed", &"4".repeat(64));
    assert_carried_fence_custody(&turn_b, "ran a `touch` command there");

    // 5. Control: valid missing-description enrichment on a live command still
    //    fills the command and records genuine coverage at B so its matching
    //    terminal settles cleanly without a spurious fence.
    send_c(
        json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "oc-live-fill-then-settle",
            "kind": "execute",
            "title": "Run command",
            "status": "in_progress",
            "rawInput": {
                "cwd": worktree_b.to_string_lossy(),
            },
        }),
        &mut other_c_turn_state,
        &mut other_c_recorder,
    );
    send_c(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "oc-live-fill-then-settle",
            "kind": "execute",
            "rawInput": {
                "command": "touch filled-at-b",
                "cwd": worktree_b.to_string_lossy(),
            },
        }),
        &mut other_c_turn_state,
        &mut other_c_recorder,
    );
    {
        let mut inner = turn_b.state.inner.lock().unwrap();
        let index = inner.find_session_index(&other_c).unwrap();
        inner.sessions[index].active_turn_generation = 3;
        engram_note_turn_started(&mut inner, index);
    }
    other_c_state.lock().unwrap().observation_turn_generation = Some(3);
    reopen_peer_gate_turn(&turn_b);
    ordinary_launch_gate(&turn_b, &worktree_b, false);
    send_c(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "oc-live-fill-then-settle",
            "kind": "execute",
            "status": "completed",
            "rawInput": {
                "command": "touch filled-at-b",
                "cwd": worktree_b.to_string_lossy(),
            },
        }),
        &mut other_c_turn_state,
        &mut other_c_recorder,
    );
    assert_carried_gate_unfenced(&turn_b, &worktree_b);
}

#[test]
fn opencode_late_cwd_after_live_key_loss_fences_new_worktree_and_allows_covered_location() {
    let (turn_b, worktree_b) = ordinary_carried_turn("reported-start-acp-late-cwd-b");
    let worktree_a = turn_b.root.join(".worktrees").join("wt-a");
    fs::create_dir_all(&worktree_a).unwrap();
    fs::write(worktree_a.join(".git"), "gitdir: ../.git/worktrees/wt-a\n").unwrap();
    let project_id = turn_b.record(|record| record.session.project_id.clone().unwrap());
    let other =
        create_test_project_session(&turn_b.state, Agent::OpenCode, &project_id, &worktree_b);
    let runtime_token = RuntimeToken::Acp("opencode-late-cwd-rt".to_owned());
    let runtime_state = Arc::new(Mutex::new(AcpRuntimeState {
        observation_turn_generation: Some(1),
        ..AcpRuntimeState::default()
    }));
    let (input_tx, _input_rx) = mpsc::channel();
    let _parked = phase_sync::ParkedProcess::spawn();
    let mut acp_turn_state = AcpTurnState::default();
    let mut recorder = SessionRecorder::new(turn_b.state.clone(), other.clone());
    let send_acp =
        |update: Value, acp_turn_state: &mut AcpTurnState, recorder: &mut SessionRecorder| {
            handle_acp_notification(
                "session/update",
                &json!({ "params": { "update": update } }),
                &turn_b.state,
                &other,
                &runtime_token,
                &runtime_state,
                &input_tx,
                acp_turn_state,
                recorder,
                AcpAgent::OpenCode,
            )
            .unwrap();
        };
    {
        let mut inner = turn_b.state.inner.lock().unwrap();
        let index = inner.find_session_index(&other).unwrap();
        inner.sessions[index].active_turn_generation = 1;
        inner.sessions[index].runtime = SessionRuntime::Acp(AcpRuntimeHandle {
            runtime_id: "opencode-late-cwd-rt".to_owned(),
            agent: AcpAgent::OpenCode,
            input_tx: input_tx.clone(),
            #[cfg(windows)]
            process_tree: None,
            process: _parked.process.clone(),
            turn_lifecycle: Arc::new((Mutex::new(false), Condvar::new())),
        });
    }

    // OpenCode session rooted in worktree B starts two commands placed in
    // worktree A ("oc-cwd-new-b" and "oc-cwd-sparse") and one command already
    // placed in worktree B ("oc-cwd-same-b").
    for (id, start_cwd) in [
        ("oc-cwd-new-b", &worktree_a),
        ("oc-cwd-same-b", &worktree_b),
        ("oc-cwd-sparse", &worktree_a),
    ] {
        send_acp(
            json!({
                "sessionUpdate": "tool_call",
                "toolCallId": id,
                "kind": "execute",
                "title": "Run command",
                "status": "in_progress",
                "rawInput": {
                    "command": "touch x",
                    "cwd": start_cwd.to_string_lossy(),
                },
            }),
            &mut acp_turn_state,
            &mut recorder,
        );
    }

    // Turn 2 clears all live keys so all three entries move to PriorTurn.
    {
        let mut inner = turn_b.state.inner.lock().unwrap();
        let index = inner.find_session_index(&other).unwrap();
        inner.sessions[index].active_turn_generation = 2;
        engram_note_turn_started(&mut inner, index);
    }
    runtime_state.lock().unwrap().observation_turn_generation = Some(2);

    // 1. Late terminal naming cwd B (not covered by start placement in A) MUST
    //    fence the peer carried gate running in B before Presence runs.
    ordinary_launch_gate(&turn_b, &worktree_b, false);
    send_acp(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "oc-cwd-new-b",
            "kind": "execute",
            "status": "completed",
            "rawInput": {
                "command": "touch x",
                "cwd": worktree_b.to_string_lossy(),
            },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
    finish_run(&worktree_b, "passed", &"1".repeat(64));
    assert_carried_fence_custody(&turn_b, "ran a `touch` command there");

    // 2. Late terminal naming the already-covered location B (covered at start)
    //    must NOT falsely fence the peer carried gate in B.
    reopen_peer_gate_turn(&turn_b);
    ordinary_launch_gate(&turn_b, &worktree_b, false);
    send_acp(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "oc-cwd-same-b",
            "kind": "execute",
            "status": "completed",
            "rawInput": {
                "command": "touch x",
                "cwd": worktree_b.to_string_lossy(),
            },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
    assert_carried_gate_unfenced(&turn_b, &worktree_b);

    // 3. Sparse late terminal (no cwd) inherits start cwd A and does NOT create
    //    a false fence in session workdir B.
    reopen_peer_gate_turn(&turn_b);
    ordinary_launch_gate(&turn_b, &worktree_b, false);
    send_acp(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "oc-cwd-sparse",
            "kind": "execute",
            "status": "completed",
            "rawInput": {
                "command": "touch x",
            },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
    assert_carried_gate_unfenced(&turn_b, &worktree_b);
}

#[test]
fn codex_web_search_excluded_from_shell_reported_starts_through_shared_router() {
    let (turn, worktree) = ordinary_carried_turn("reported-start-codex-websearch-kind");
    let project_id = turn.record(|record| record.session.project_id.clone().unwrap());
    let other = create_test_project_session(&turn.state, Agent::Codex, &project_id, &worktree);
    let runtime_id = "codex-websearch-kind-rt";
    let (input_tx, _input_rx) = mpsc::channel();
    let pending_requests = Arc::new(Mutex::new(HashMap::new()));
    let sessions: SharedCodexSessionMap = SharedCodexSessions::new();
    let thread_sessions: SharedCodexThreadMap = Arc::new(Mutex::new(HashMap::new()));
    let thread_id = "thread-websearch-kind";
    let _parked = phase_sync::ParkedProcess::spawn();
    {
        let mut inner = turn.state.inner.lock().unwrap();
        let index = inner.find_session_index(&other).unwrap();
        inner.sessions[index].active_turn_generation = 1;
        inner.sessions[index].runtime = SessionRuntime::Codex(CodexRuntimeHandle {
            runtime_id: runtime_id.to_owned(),
            input_tx: input_tx.clone(),
            process: _parked.process.clone(),
            shared_session: None,
        });
    }
    {
        let mut map = sessions.lock().unwrap();
        let entry = map.entry(other.clone()).or_default();
        entry.thread_id = Some(thread_id.to_owned());
        entry.turn_id = Some("turn-1".to_owned());
        entry.turn_started = true;
        entry.turn_id_provisional = false;
        entry.active_turn_generation = Some(1);
    }
    thread_sessions
        .lock()
        .unwrap()
        .insert(thread_id.to_owned(), other.clone());

    let dispatch = |message: Value| {
        handle_shared_codex_app_server_message(
            &message,
            &turn.state,
            runtime_id,
            &pending_requests,
            &sessions,
            &thread_sessions,
            &input_tx,
        )
        .unwrap();
    };

    // Turn 1 starts a webSearch ("ws-cross-1") and a real shell command
    // ("shell-keep-1").
    dispatch(json!({
        "method": "item/started",
        "params": {
            "threadId": thread_id,
            "turnId": "turn-1",
            "item": {
                "type": "webSearch",
                "id": "ws-cross-1",
                "query": "rust cargo",
            },
        },
    }));
    dispatch(json!({
        "method": "item/started",
        "params": {
            "threadId": thread_id,
            "turnId": "turn-1",
            "item": {
                "type": "commandExecution",
                "id": "shell-keep-1",
                "command": "git status",
            },
        },
    }));

    // Roll into Turn 2 so live keys are forgotten.
    {
        let mut inner = turn.state.inner.lock().unwrap();
        let index = inner.find_session_index(&other).unwrap();
        inner.sessions[index].active_turn_generation = 2;
        engram_note_turn_started(&mut inner, index);
    }
    {
        let mut map = sessions.lock().unwrap();
        let entry = map.get_mut(&other).unwrap();
        entry.turn_id = Some("turn-2".to_owned());
        entry.turn_started = true;
        entry.turn_id_provisional = false;
        entry.active_turn_generation = Some(2);
    }

    // 1. Turnless commandExecution reusing the webSearch ID with no shell start
    //    MUST fence the peer carried gate.
    ordinary_launch_gate(&turn, &worktree, false);
    dispatch(json!({
        "method": "item/completed",
        "params": {
            "threadId": thread_id,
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
    dispatch(json!({
        "method": "item/completed",
        "params": {
            "threadId": thread_id,
            "item": {
                "type": "webSearch",
                "id": "shell-keep-1",
                "query": "rust cargo",
            },
        },
    }));
    reopen_peer_gate_turn(&turn);
    ordinary_launch_gate(&turn, &worktree, false);
    dispatch(json!({
        "method": "item/completed",
        "params": {
            "threadId": thread_id,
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
    dispatch(json!({
        "method": "item/completed",
        "params": {
            "threadId": thread_id,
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
    let worktree_a = turn_child.root.join(".worktrees").join("wt-a-derived");
    fs::create_dir_all(&worktree_a).unwrap();
    fs::write(
        worktree_a.join(".git"),
        "gitdir: ../.git/worktrees/wt-a-derived\n",
    )
    .unwrap();
    let project_id = turn_child.record(|record| record.session.project_id.clone().unwrap());
    let other =
        create_test_project_session(&turn_child.state, Agent::OpenCode, &project_id, &worktree_a);
    let runtime_token = RuntimeToken::Acp("opencode-derived-child-rt".to_owned());
    let runtime_state = Arc::new(Mutex::new(AcpRuntimeState {
        observation_turn_generation: Some(1),
        ..AcpRuntimeState::default()
    }));
    let (input_tx, _input_rx) = mpsc::channel();
    let _parked = phase_sync::ParkedProcess::spawn();
    let mut acp_turn_state = AcpTurnState::default();
    let mut recorder = SessionRecorder::new(turn_child.state.clone(), other.clone());
    let send_acp =
        |update: Value, acp_turn_state: &mut AcpTurnState, recorder: &mut SessionRecorder| {
            handle_acp_notification(
                "session/update",
                &json!({ "params": { "update": update } }),
                &turn_child.state,
                &other,
                &runtime_token,
                &runtime_state,
                &input_tx,
                acp_turn_state,
                recorder,
                AcpAgent::OpenCode,
            )
            .unwrap();
        };
    {
        let mut inner = turn_child.state.inner.lock().unwrap();
        let index = inner.find_session_index(&other).unwrap();
        inner.sessions[index].active_turn_generation = 1;
        inner.sessions[index].runtime = SessionRuntime::Acp(AcpRuntimeHandle {
            runtime_id: "opencode-derived-child-rt".to_owned(),
            agent: AcpAgent::OpenCode,
            input_tx: input_tx.clone(),
            #[cfg(windows)]
            process_tree: None,
            process: _parked.process.clone(),
            turn_lifecycle: Arc::new((Mutex::new(false), Condvar::new())),
        });
    }

    // Start `cd <child_name> && touch marker` at `worktree_a`.
    let cmd = format!("cd {child_name} && touch marker");
    send_acp(
        json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "oc-derived-child",
            "kind": "execute",
            "title": "Run command",
            "status": "in_progress",
            "rawInput": {
                "command": cmd,
                "cwd": worktree_a.to_string_lossy(),
            },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );

    // Turn 2 clears live keys; peer gate opens in `worktree_child` (`base_b/child`).
    {
        let mut inner = turn_child.state.inner.lock().unwrap();
        let index = inner.find_session_index(&other).unwrap();
        inner.sessions[index].active_turn_generation = 2;
        engram_note_turn_started(&mut inner, index);
    }
    runtime_state.lock().unwrap().observation_turn_generation = Some(2);
    ordinary_launch_gate(&turn_child, &worktree_child, false);

    // Late cwd-only terminal (omitting `command`) names `base_b`; resolving the
    // retained `cd <child_name> && touch marker` command relative to `base_b`
    // MUST discover and fence `worktree_child` (`base_b/child`).
    send_acp(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "oc-derived-child",
            "kind": "execute",
            "status": "completed",
            "rawInput": {
                "cwd": base_b.to_string_lossy(),
            },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
    finish_run(&worktree_child, "passed", &"4".repeat(64));
    assert_carried_fence_custody(&turn_child, "ran a command there");
}

#[test]
fn opencode_late_command_without_cwd_ignores_later_unrelated_shell_move() {
    let (turn_b, worktree_b) = ordinary_carried_turn("reported-start-acp-shell-move-b");
    let worktree_a = turn_b.root.join(".worktrees").join("wt-a-shell");
    fs::create_dir_all(&worktree_a).unwrap();
    fs::write(
        worktree_a.join(".git"),
        "gitdir: ../.git/worktrees/wt-a-shell\n",
    )
    .unwrap();
    let project_id = turn_b.record(|record| record.session.project_id.clone().unwrap());
    let other =
        create_test_project_session(&turn_b.state, Agent::OpenCode, &project_id, &worktree_a);
    let runtime_token = RuntimeToken::Acp("opencode-shell-move-rt".to_owned());
    let runtime_state = Arc::new(Mutex::new(AcpRuntimeState {
        observation_turn_generation: Some(1),
        ..AcpRuntimeState::default()
    }));
    let (input_tx, _input_rx) = mpsc::channel();
    let _parked = phase_sync::ParkedProcess::spawn();
    let mut acp_turn_state = AcpTurnState::default();
    let mut recorder = SessionRecorder::new(turn_b.state.clone(), other.clone());
    let send_acp =
        |update: Value, acp_turn_state: &mut AcpTurnState, recorder: &mut SessionRecorder| {
            handle_acp_notification(
                "session/update",
                &json!({ "params": { "update": update } }),
                &turn_b.state,
                &other,
                &runtime_token,
                &runtime_state,
                &input_tx,
                acp_turn_state,
                recorder,
                AcpAgent::OpenCode,
            )
            .unwrap();
        };
    {
        let mut inner = turn_b.state.inner.lock().unwrap();
        let index = inner.find_session_index(&other).unwrap();
        inner.sessions[index].active_turn_generation = 1;
        inner.sessions[index].runtime = SessionRuntime::Acp(AcpRuntimeHandle {
            runtime_id: "opencode-shell-move-rt".to_owned(),
            agent: AcpAgent::OpenCode,
            input_tx: input_tx.clone(),
            #[cfg(windows)]
            process_tree: None,
            process: _parked.process.clone(),
            turn_lifecycle: Arc::new((Mutex::new(false), Condvar::new())),
        });
    }

    // Start two commands in session workdir A without an explicit cwd: one
    // carrying its command text at start and one omitting command text so a
    // late frame can introduce a new command line without cwd.
    send_acp(
        json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "oc-original-a",
            "kind": "execute",
            "title": "Run command",
            "status": "in_progress",
            "rawInput": { "command": "touch a.txt" },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
    send_acp(
        json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "oc-new-cmd-a",
            "kind": "execute",
            "title": "Run command",
            "status": "in_progress",
            "rawInput": {},
        }),
        &mut acp_turn_state,
        &mut recorder,
    );

    // Rollover clears live keys; an unrelated command moves the session's shell
    // to worktree B before a peer opens a carried gate in B.
    {
        let mut inner = turn_b.state.inner.lock().unwrap();
        let index = inner.find_session_index(&other).unwrap();
        inner.sessions[index].active_turn_generation = 2;
        engram_note_turn_started(&mut inner, index);
    }
    runtime_state.lock().unwrap().observation_turn_generation = Some(2);
    let cd_b = format!("cd {}", worktree_b.to_string_lossy());
    send_acp(
        json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "oc-move-shell-b",
            "kind": "execute",
            "title": "Move shell",
            "status": "in_progress",
            "rawInput": { "command": cd_b },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
    send_acp(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "oc-move-shell-b",
            "kind": "execute",
            "status": "completed",
            "rawInput": { "command": cd_b },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );

    // Peer opens carried gate in B; late terminals for both `oc-original-a`
    // (repeating its original command without cwd) and `oc-new-cmd-a`
    // (supplying a new command line without cwd) MUST resolve relative to
    // their retained start placement in A and MUST NOT falsely fence B.
    ordinary_launch_gate(&turn_b, &worktree_b, false);
    send_acp(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "oc-original-a",
            "kind": "execute",
            "status": "completed",
            "rawInput": { "command": "touch a.txt" },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
    send_acp(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "oc-new-cmd-a",
            "kind": "execute",
            "status": "completed",
            "rawInput": { "command": "touch b.txt" },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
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
    let worktree_a = turn_child.root.join(".worktrees").join("wt-a-split");
    fs::create_dir_all(&worktree_a).unwrap();
    fs::write(
        worktree_a.join(".git"),
        "gitdir: ../.git/worktrees/wt-a-split\n",
    )
    .unwrap();
    let project_id = turn_child.record(|record| record.session.project_id.clone().unwrap());
    let other =
        create_test_project_session(&turn_child.state, Agent::OpenCode, &project_id, &worktree_a);
    let runtime_token = RuntimeToken::Acp("opencode-split-late-rt".to_owned());
    let runtime_state = Arc::new(Mutex::new(AcpRuntimeState {
        observation_turn_generation: Some(1),
        ..AcpRuntimeState::default()
    }));
    let (input_tx, _input_rx) = mpsc::channel();
    let _parked = phase_sync::ParkedProcess::spawn();
    let mut acp_turn_state = AcpTurnState::default();
    let mut recorder = SessionRecorder::new(turn_child.state.clone(), other.clone());
    let send_acp =
        |update: Value, acp_turn_state: &mut AcpTurnState, recorder: &mut SessionRecorder| {
            handle_acp_notification(
                "session/update",
                &json!({ "params": { "update": update } }),
                &turn_child.state,
                &other,
                &runtime_token,
                &runtime_state,
                &input_tx,
                acp_turn_state,
                recorder,
                AcpAgent::OpenCode,
            )
            .unwrap();
        };
    {
        let mut inner = turn_child.state.inner.lock().unwrap();
        let index = inner.find_session_index(&other).unwrap();
        inner.sessions[index].active_turn_generation = 1;
        inner.sessions[index].runtime = SessionRuntime::Acp(AcpRuntimeHandle {
            runtime_id: "opencode-split-late-rt".to_owned(),
            agent: AcpAgent::OpenCode,
            input_tx: input_tx.clone(),
            #[cfg(windows)]
            process_tree: None,
            process: _parked.process.clone(),
            turn_lifecycle: Arc::new((Mutex::new(false), Condvar::new())),
        });
    }

    // Start in `worktree_a` WITHOUT command text.
    send_acp(
        json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "oc-split-late",
            "kind": "execute",
            "title": "Run command",
            "status": "in_progress",
            "rawInput": {
                "cwd": worktree_a.to_string_lossy(),
            },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );

    // Turn 2 rollover clears live keys.
    {
        let mut inner = turn_child.state.inner.lock().unwrap();
        let index = inner.find_session_index(&other).unwrap();
        inner.sessions[index].active_turn_generation = 2;
        engram_note_turn_started(&mut inner, index);
    }
    runtime_state.lock().unwrap().observation_turn_generation = Some(2);

    // Late statusless update supplies ONLY the command line (no `cwd`).
    let cmd = format!("cd {child_name} && touch marker");
    send_acp(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "oc-split-late",
            "kind": "execute",
            "rawInput": {
                "command": cmd,
            },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );

    // Peer opens carried gate in `worktree_child` (`base_b/<child_name>`).
    ordinary_launch_gate(&turn_child, &worktree_child, false);

    // Late cwd-only terminal names `base_b` (no `command`); resolving the
    // retained late placement command against `base_b` MUST discover and fence
    // `worktree_child`.
    send_acp(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "oc-split-late",
            "kind": "execute",
            "status": "completed",
            "rawInput": {
                "cwd": base_b.to_string_lossy(),
            },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
    finish_run(&worktree_child, "passed", &"4".repeat(64));
    assert_carried_fence_custody(&turn_child, "ran a command there");
}

#[test]
fn opencode_rollover_during_off_lock_resolution_does_not_fence_moved_shell() {
    let (turn_b, worktree_b) = ordinary_carried_turn("reported-start-acp-rollover-race-b");
    let worktree_a = turn_b.root.join(".worktrees").join("wt-a-race");
    fs::create_dir_all(&worktree_a).unwrap();
    fs::write(
        worktree_a.join(".git"),
        "gitdir: ../.git/worktrees/wt-a-race\n",
    )
    .unwrap();
    let project_id = turn_b.record(|record| record.session.project_id.clone().unwrap());
    let other =
        create_test_project_session(&turn_b.state, Agent::OpenCode, &project_id, &worktree_a);
    let runtime_token = RuntimeToken::Acp("opencode-rollover-race-rt".to_owned());
    let runtime_state = Arc::new(Mutex::new(AcpRuntimeState {
        observation_turn_generation: Some(1),
        ..AcpRuntimeState::default()
    }));
    let (input_tx, _input_rx) = mpsc::channel();
    let _parked = phase_sync::ParkedProcess::spawn();
    let mut acp_turn_state = AcpTurnState::default();
    let mut recorder = SessionRecorder::new(turn_b.state.clone(), other.clone());
    let send_acp =
        |update: Value, acp_turn_state: &mut AcpTurnState, recorder: &mut SessionRecorder| {
            handle_acp_notification(
                "session/update",
                &json!({ "params": { "update": update } }),
                &turn_b.state,
                &other,
                &runtime_token,
                &runtime_state,
                &input_tx,
                acp_turn_state,
                recorder,
                AcpAgent::OpenCode,
            )
            .unwrap();
        };
    {
        let mut inner = turn_b.state.inner.lock().unwrap();
        let index = inner.find_session_index(&other).unwrap();
        inner.sessions[index].active_turn_generation = 1;
        inner.sessions[index].runtime = SessionRuntime::Acp(AcpRuntimeHandle {
            runtime_id: "opencode-rollover-race-rt".to_owned(),
            agent: AcpAgent::OpenCode,
            input_tx: input_tx.clone(),
            #[cfg(windows)]
            process_tree: None,
            process: _parked.process.clone(),
            turn_lifecycle: Arc::new((Mutex::new(false), Condvar::new())),
        });
    }

    // Start `oc-race-a` in worktree A without an explicit cwd.
    send_acp(
        json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "oc-race-a",
            "kind": "execute",
            "title": "Run command",
            "status": "in_progress",
            "rawInput": { "command": "touch a.txt" },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );

    // While `oc-race-a` is still live in Turn 1, an unrelated command moves
    // the session's live shell position to worktree B.
    let cd_b = format!("cd {}", worktree_b.to_string_lossy());
    send_acp(
        json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "oc-race-move-b",
            "kind": "execute",
            "title": "Move shell",
            "status": "in_progress",
            "rawInput": { "command": cd_b },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
    send_acp(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "oc-race-move-b",
            "kind": "execute",
            "status": "completed",
            "rawInput": { "command": cd_b },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );

    // Peer opens carried gate in B. Inject a deterministic Turn 2 rollover
    // right between off-lock placement resolution (when `oc-race-a` was still
    // live and `worktrees` saw the moved shell B) and the final apply lock.
    ordinary_launch_gate(&turn_b, &worktree_b, false);
    let hook_fired = Arc::new(AtomicBool::new(false));
    let hook_fired_clone = hook_fired.clone();
    let state_clone = turn_b.state.clone();
    let other_clone = other.clone();
    let runtime_state_clone = runtime_state.clone();
    TEST_BEFORE_DESCRIBE_APPLY_LOCK.with(|slot| {
        *slot.borrow_mut() = Some(Box::new(move || {
            let mut inner = state_clone.inner.lock().unwrap();
            let index = inner.find_session_index(&other_clone).unwrap();
            inner.sessions[index].active_turn_generation = 2;
            engram_note_turn_started(&mut inner, index);
            runtime_state_clone
                .lock()
                .unwrap()
                .observation_turn_generation = Some(2);
            hook_fired_clone.store(true, Ordering::SeqCst);
        }));
    });

    send_acp(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "oc-race-a",
            "kind": "execute",
            "status": "completed",
            "rawInput": { "command": "touch a.txt" },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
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
    let worktree_b = turn_c.root.join(".worktrees").join("wt-b-own");
    fs::create_dir_all(&worktree_b).unwrap();
    fs::write(
        worktree_b.join(".git"),
        "gitdir: ../.git/worktrees/wt-b-own\n",
    )
    .unwrap();
    let (runtime_token, turn1_gen) = turn_c.record(|record| {
        (
            record
                .runtime
                .runtime_token()
                .expect("OpenCode carried turn should attach an ACP runtime"),
            record.active_turn_generation,
        )
    });
    let runtime_state = Arc::new(Mutex::new(AcpRuntimeState {
        observation_turn_generation: Some(turn1_gen),
        ..AcpRuntimeState::default()
    }));
    let (input_tx, _input_rx) = mpsc::channel();
    let mut acp_turn_state = AcpTurnState::default();
    let mut recorder = SessionRecorder::new(turn_c.state.clone(), turn_c.session_id.clone());
    let send_acp =
        |update: Value, acp_turn_state: &mut AcpTurnState, recorder: &mut SessionRecorder| {
            handle_acp_notification(
                "session/update",
                &json!({ "params": { "update": update } }),
                &turn_c.state,
                &turn_c.session_id,
                &runtime_token,
                &runtime_state,
                &input_tx,
                acp_turn_state,
                recorder,
                AcpAgent::OpenCode,
            )
            .unwrap();
        };

    // Start a command whose dynamic `cd "$TARGET"` marks placement `unplaced`.
    send_acp(
        json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "oc-unplaced-start",
            "kind": "execute",
            "title": "Run command",
            "status": "in_progress",
            "rawInput": { "command": "cd \"$TARGET\" && touch x" },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );

    // Move to Turn 2 (live key lost), then launch the session's own carried
    // gate in worktree C.
    let _ = turn_c.finish();
    turn_c.begin("Turn 2 for own carried gate.");
    let turn2_gen = turn_c.record(|record| record.active_turn_generation);
    runtime_state.lock().unwrap().observation_turn_generation = Some(turn2_gen);
    ordinary_launch_gate(&turn_c, &worktree_c, false);

    // Late cwd-only update names worktree B: `uncovered_worktrees = [B]` and
    // `uncovered_unplaced = false` (start was already unplaced), so the own
    // carried gate in C must remain unfenced.
    send_acp(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "oc-unplaced-start",
            "kind": "execute",
            "status": "completed",
            "rawInput": { "cwd": worktree_b.to_string_lossy() },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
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

#[test]
fn opencode_live_cwd_only_update_before_rollover_fences_derived_worktree_and_preserves_controls() {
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
    let worktree_a = turn_child.root.join(".worktrees").join("wt-a-live-cwd");
    fs::create_dir_all(&worktree_a).unwrap();
    fs::write(
        worktree_a.join(".git"),
        "gitdir: ../.git/worktrees/wt-a-live-cwd\n",
    )
    .unwrap();
    let project_id = turn_child.record(|record| record.session.project_id.clone().unwrap());
    let other =
        create_test_project_session(&turn_child.state, Agent::OpenCode, &project_id, &worktree_a);
    let runtime_token = RuntimeToken::Acp("opencode-live-cwd-rt".to_owned());
    let runtime_state = Arc::new(Mutex::new(AcpRuntimeState {
        observation_turn_generation: Some(1),
        ..AcpRuntimeState::default()
    }));
    let (input_tx, _input_rx) = mpsc::channel();
    let _parked = phase_sync::ParkedProcess::spawn();
    let mut acp_turn_state = AcpTurnState::default();
    let mut recorder = SessionRecorder::new(turn_child.state.clone(), other.clone());
    let send_acp =
        |update: Value, acp_turn_state: &mut AcpTurnState, recorder: &mut SessionRecorder| {
            handle_acp_notification(
                "session/update",
                &json!({ "params": { "update": update } }),
                &turn_child.state,
                &other,
                &runtime_token,
                &runtime_state,
                &input_tx,
                acp_turn_state,
                recorder,
                AcpAgent::OpenCode,
            )
            .unwrap();
        };
    {
        let mut inner = turn_child.state.inner.lock().unwrap();
        let index = inner.find_session_index(&other).unwrap();
        inner.sessions[index].active_turn_generation = 1;
        inner.sessions[index].runtime = SessionRuntime::Acp(AcpRuntimeHandle {
            runtime_id: "opencode-live-cwd-rt".to_owned(),
            agent: AcpAgent::OpenCode,
            input_tx: input_tx.clone(),
            #[cfg(windows)]
            process_tree: None,
            process: _parked.process.clone(),
            turn_lifecycle: Arc::new((Mutex::new(false), Condvar::new())),
        });
    }

    // Start `cd <child_name> && touch marker` in `worktree_a` while Turn 1 is live.
    let derived_cmd = format!("cd {child_name} && touch marker");
    send_acp(
        json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "oc-live-cwd-derived",
            "kind": "execute",
            "title": "Run command",
            "status": "in_progress",
            "rawInput": {
                "command": derived_cmd,
                "cwd": worktree_a.to_string_lossy(),
            },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );

    // Peer opens carried gate in independent `worktree_child` (`base_b/<child_name>`).
    // Before the cwd-only update, `worktree_child` is untouched and unfenced.
    ordinary_launch_gate(&turn_child, &worktree_child, false);
    turn_child.record(|record| {
        assert_eq!(record.engram.carried_checks.len(), 1);
        assert!(
            record.engram.carried_checks[0].fence.is_none(),
            "start in worktree_a must not pre-fence worktree_child"
        );
    });
    let expected_child_key = engram_worktree_root(&worktree_child);
    let expected_a_key = engram_worktree_root(&worktree_a);

    // While STILL LIVE in Turn 1, send statusless cwd-only update naming `base_b`
    // (no `command`). The host must merge `late_retained_worktrees` for this
    // confirmed open entry so `worktree_child` is fenced and tracked BEFORE rollover.
    send_acp(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "oc-live-cwd-derived",
            "kind": "execute",
            "rawInput": {
                "cwd": base_b.to_string_lossy(),
            },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );

    // Assert BEFORE rollover that `worktree_child` is already fenced AND active
    // execution tracking preserves both prior places and derived `worktree_child`
    // without duplicates.
    turn_child.record(|record| {
        assert_eq!(record.engram.carried_checks.len(), 1);
        let fence = record.engram.carried_checks[0].fence.as_deref();
        assert!(
            fence.is_some_and(|line| line.contains("ran a command there")),
            "live cwd-only update must fence derived worktree_child before rollover, got: {fence:?}"
        );
    });
    {
        let inner = turn_child.state.inner.lock().unwrap();
        let index = inner.find_session_index(&other).unwrap();
        let tracked = inner.sessions[index]
            .engram
            .running_command_worktrees
            .iter()
            .find(|(key, _)| key == "oc-live-cwd-derived")
            .map(|(_, wts)| wts.clone())
            .expect("oc-live-cwd-derived must stay tracked in running_command_worktrees");
        assert!(
            tracked.contains(&Some(expected_child_key.clone())),
            "active tracking must include derived worktree_child before rollover: {tracked:?}"
        );
        assert!(
            tracked.contains(&Some(expected_a_key.clone())),
            "active tracking must retain prior worktree_a: {tracked:?}"
        );
        let child_occurrences = tracked
            .iter()
            .filter(|wt| wt.as_deref() == Some(expected_child_key.as_str()))
            .count();
        assert_eq!(
            child_occurrences, 1,
            "merged active worktrees must not duplicate derived worktree_child: {tracked:?}"
        );
    }

    // Rollover to Turn 2 clears live keys, then terminal supplies only `command`
    // (no `cwd`). `worktree_child` must still complete fenced.
    {
        let mut inner = turn_child.state.inner.lock().unwrap();
        let index = inner.find_session_index(&other).unwrap();
        inner.sessions[index].active_turn_generation = 2;
        engram_note_turn_started(&mut inner, index);
    }
    runtime_state.lock().unwrap().observation_turn_generation = Some(2);
    send_acp(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "oc-live-cwd-derived",
            "kind": "execute",
            "status": "completed",
            "rawInput": {
                "command": derived_cmd,
            },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
    finish_run(&worktree_child, "passed", &"4".repeat(64));
    assert_carried_fence_custody(&turn_child, "ran a command there");

    // Positive control 1: live cwd-only update within `worktree_a` + rollover +
    // matching terminal leaves peer gate in `worktree_child` unfenced.
    reopen_peer_gate_turn(&turn_child);
    send_acp(
        json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "oc-live-match-a",
            "kind": "execute",
            "title": "Run command",
            "status": "in_progress",
            "rawInput": {
                "command": "touch ok-a",
                "cwd": worktree_a.to_string_lossy(),
            },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
    ordinary_launch_gate(&turn_child, &worktree_child, false);
    send_acp(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "oc-live-match-a",
            "kind": "execute",
            "rawInput": {
                "cwd": worktree_a.to_string_lossy(),
            },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
    {
        let mut inner = turn_child.state.inner.lock().unwrap();
        let index = inner.find_session_index(&other).unwrap();
        inner.sessions[index].active_turn_generation = 3;
        engram_note_turn_started(&mut inner, index);
    }
    runtime_state.lock().unwrap().observation_turn_generation = Some(3);
    send_acp(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "oc-live-match-a",
            "kind": "execute",
            "status": "completed",
            "rawInput": {
                "command": "touch ok-a",
            },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
    assert_carried_gate_unfenced(&turn_child, &worktree_child);

    // Positive control 2 & Negative control on a peer OpenCode session whose
    // workdir is `worktree_child` so `UnreportedCommand` overlaps `turn_child`:
    let other_child = create_test_project_session(
        &turn_child.state,
        Agent::OpenCode,
        &project_id,
        &worktree_child,
    );
    let ctrl_runtime_token = RuntimeToken::Acp("opencode-live-cwd-ctrl-rt".to_owned());
    let ctrl_runtime_state = Arc::new(Mutex::new(AcpRuntimeState {
        observation_turn_generation: Some(1),
        ..AcpRuntimeState::default()
    }));
    let (ctrl_input_tx, _ctrl_input_rx) = mpsc::channel();
    let _ctrl_parked = phase_sync::ParkedProcess::spawn();
    let mut ctrl_acp_turn_state = AcpTurnState::default();
    let mut ctrl_recorder = SessionRecorder::new(turn_child.state.clone(), other_child.clone());
    let send_ctrl_acp =
        |update: Value, acp_turn_state: &mut AcpTurnState, recorder: &mut SessionRecorder| {
            handle_acp_notification(
                "session/update",
                &json!({ "params": { "update": update } }),
                &turn_child.state,
                &other_child,
                &ctrl_runtime_token,
                &ctrl_runtime_state,
                &ctrl_input_tx,
                acp_turn_state,
                recorder,
                AcpAgent::OpenCode,
            )
            .unwrap();
        };
    {
        let mut inner = turn_child.state.inner.lock().unwrap();
        let index = inner.find_session_index(&other_child).unwrap();
        inner.sessions[index].active_turn_generation = 1;
        inner.sessions[index].runtime = SessionRuntime::Acp(AcpRuntimeHandle {
            runtime_id: "opencode-live-cwd-ctrl-rt".to_owned(),
            agent: AcpAgent::OpenCode,
            input_tx: ctrl_input_tx.clone(),
            #[cfg(windows)]
            process_tree: None,
            process: _ctrl_parked.process.clone(),
            turn_lifecycle: Arc::new((Mutex::new(false), Condvar::new())),
        });
    }

    // Positive control 2: reported start already covering `worktree_child` before
    // the peer gate opens settles cleanly across rollover without false fencing.
    reopen_peer_gate_turn(&turn_child);
    send_ctrl_acp(
        json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "oc-covered-child",
            "kind": "execute",
            "title": "Run command",
            "status": "in_progress",
            "rawInput": {
                "command": "touch ok-child",
                "cwd": worktree_child.to_string_lossy(),
            },
        }),
        &mut ctrl_acp_turn_state,
        &mut ctrl_recorder,
    );
    {
        let mut inner = turn_child.state.inner.lock().unwrap();
        let index = inner.find_session_index(&other_child).unwrap();
        inner.sessions[index].active_turn_generation = 2;
        engram_note_turn_started(&mut inner, index);
    }
    ctrl_runtime_state
        .lock()
        .unwrap()
        .observation_turn_generation = Some(2);
    ordinary_launch_gate(&turn_child, &worktree_child, false);
    send_ctrl_acp(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "oc-covered-child",
            "kind": "execute",
            "status": "completed",
            "rawInput": {
                "command": "touch ok-child",
                "cwd": worktree_child.to_string_lossy(),
            },
        }),
        &mut ctrl_acp_turn_state,
        &mut ctrl_recorder,
    );
    assert_carried_gate_unfenced(&turn_child, &worktree_child);

    // Negative control: truly unreported start in `worktree_child` still fences
    // with UnreportedCommand custody.
    reopen_peer_gate_turn(&turn_child);
    ordinary_launch_gate(&turn_child, &worktree_child, false);
    send_ctrl_acp(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "oc-never-started",
            "kind": "execute",
            "status": "completed",
            "rawInput": {
                "command": "touch unreported",
                "cwd": worktree_child.to_string_lossy(),
            },
        }),
        &mut ctrl_acp_turn_state,
        &mut ctrl_recorder,
    );
    finish_run(&worktree_child, "passed", &"5".repeat(64));
    assert_carried_fence_custody(
        &turn_child,
        "ran a command there whose start TermAl was not told",
    );

    // Uncertainty / successor guard control: if a conflicting start makes the
    // entry ambiguous between off-lock resolution and the final apply lock,
    // the old command's derived worktree must NOT be attributed to the key.
    reopen_peer_gate_turn(&turn_child);
    send_acp(
        json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "oc-uncertain-guard",
            "kind": "execute",
            "title": "Run command",
            "status": "in_progress",
            "rawInput": {
                "command": derived_cmd,
                "cwd": worktree_a.to_string_lossy(),
            },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
    ordinary_launch_gate(&turn_child, &worktree_child, false);
    let hook_fired = Arc::new(AtomicBool::new(false));
    let hook_fired_clone = hook_fired.clone();
    let state_clone = turn_child.state.clone();
    let other_clone = other.clone();
    let runtime_token_clone = runtime_token.clone();
    let worktree_a_clone = worktree_a.clone();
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
    send_acp(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "oc-uncertain-guard",
            "kind": "execute",
            "rawInput": {
                "cwd": base_b.to_string_lossy(),
            },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
    assert!(
        hook_fired.load(Ordering::SeqCst),
        "uncertainty guard hook must fire before final describe lock"
    );
    assert_carried_gate_unfenced(&turn_child, &worktree_child);

    // Scenario B (status-bearing ACP `in_progress` cwd-only update before rollover):
    // routes through `command_started_in_at`, must merge retained command-derived
    // `worktree_child` before rollover for both fencing and active tracking.
    {
        let mut inner = turn_child.state.inner.lock().unwrap();
        let index = inner.find_session_index(&other).unwrap();
        inner.sessions[index].active_turn_generation = 4;
        engram_note_turn_started(&mut inner, index);
    }
    runtime_state.lock().unwrap().observation_turn_generation = Some(4);
    reopen_peer_gate_turn(&turn_child);
    send_acp(
        json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "oc-live-in-progress-cwd",
            "kind": "execute",
            "title": "Run command",
            "status": "in_progress",
            "rawInput": {
                "command": derived_cmd,
                "cwd": worktree_a.to_string_lossy(),
            },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
    ordinary_launch_gate(&turn_child, &worktree_child, false);
    turn_child.record(|record| {
        assert!(
            record.engram.carried_checks[0].fence.is_none(),
            "start in worktree_a must not pre-fence worktree_child before in_progress cwd update"
        );
    });
    send_acp(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "oc-live-in-progress-cwd",
            "kind": "execute",
            "status": "in_progress",
            "rawInput": {
                "cwd": base_b.to_string_lossy(),
            },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
    turn_child.record(|record| {
        let fence = record.engram.carried_checks[0].fence.as_deref();
        assert!(
            fence.is_some_and(|line| line.contains("ran a command there")),
            "in_progress cwd-only update must fence derived worktree_child before rollover, got: {fence:?}"
        );
    });
    {
        let inner = turn_child.state.inner.lock().unwrap();
        let index = inner.find_session_index(&other).unwrap();
        let tracked = inner.sessions[index]
            .engram
            .running_command_worktrees
            .iter()
            .find(|(key, _)| key == "oc-live-in-progress-cwd")
            .map(|(_, wts)| wts.clone())
            .expect("oc-live-in-progress-cwd must stay tracked in running_command_worktrees");
        assert!(
            tracked.contains(&Some(expected_child_key.clone())),
            "active tracking must include derived worktree_child on in_progress cwd update: {tracked:?}"
        );
        assert!(
            tracked.contains(&Some(expected_a_key.clone())),
            "active tracking must retain prior worktree_a on in_progress cwd update: {tracked:?}"
        );
        assert_eq!(
            tracked
                .iter()
                .filter(|wt| wt.as_deref() == Some(expected_child_key.as_str()))
                .count(),
            1,
            "merged active worktrees must not duplicate derived worktree_child: {tracked:?}"
        );
    }
    {
        let mut inner = turn_child.state.inner.lock().unwrap();
        let index = inner.find_session_index(&other).unwrap();
        inner.sessions[index].active_turn_generation = 5;
        engram_note_turn_started(&mut inner, index);
    }
    runtime_state.lock().unwrap().observation_turn_generation = Some(5);
    send_acp(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "oc-live-in-progress-cwd",
            "kind": "execute",
            "status": "completed",
            "rawInput": {
                "command": derived_cmd,
            },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
    finish_run(&worktree_child, "passed", &"6".repeat(64));
    assert_carried_fence_custody(&turn_child, "ran a command there");

    // Scenario C (cwd-before-command order on unbound OpenCode session, statusless):
    // Start in `worktree_a` without command text, send statusless cwd-only update
    // naming `base_b`, then send statusless command-only update supplying `derived_cmd`.
    // Must resolve `derived_cmd` against retained `base_b` before rollover.
    reopen_peer_gate_turn(&turn_child);
    send_acp(
        json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "oc-live-cwd-then-cmd",
            "kind": "execute",
            "title": "Run command",
            "status": "in_progress",
            "rawInput": {
                "cwd": worktree_a.to_string_lossy(),
            },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
    send_acp(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "oc-live-cwd-then-cmd",
            "kind": "execute",
            "rawInput": {
                "cwd": base_b.to_string_lossy(),
            },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
    ordinary_launch_gate(&turn_child, &worktree_child, false);
    turn_child.record(|record| {
        assert!(
            record.engram.carried_checks[0].fence.is_none(),
            "cwd-only update to base_b without command must not pre-fence worktree_child"
        );
    });
    send_acp(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "oc-live-cwd-then-cmd",
            "kind": "execute",
            "rawInput": {
                "command": derived_cmd,
            },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
    turn_child.record(|record| {
        let fence = record.engram.carried_checks[0].fence.as_deref();
        assert!(
            fence.is_some_and(|line| line.contains("ran a `cd` command") && line.contains("there")),
            "live command-only update must use retained cwd base_b to fence worktree_child before rollover, got: {fence:?}"
        );
    });
    {
        let inner = turn_child.state.inner.lock().unwrap();
        let index = inner.find_session_index(&other).unwrap();
        let tracked = inner.sessions[index]
            .engram
            .running_command_worktrees
            .iter()
            .find(|(key, _)| key == "oc-live-cwd-then-cmd")
            .map(|(_, wts)| wts.clone())
            .expect("oc-live-cwd-then-cmd must stay tracked in running_command_worktrees");
        assert!(
            tracked.contains(&Some(expected_child_key.clone())),
            "active tracking must include derived worktree_child on command-only update: {tracked:?}"
        );
        assert!(
            tracked.contains(&Some(expected_a_key.clone())),
            "active tracking must retain prior worktree_a on command-only update: {tracked:?}"
        );
    }
    {
        let mut inner = turn_child.state.inner.lock().unwrap();
        let index = inner.find_session_index(&other).unwrap();
        inner.sessions[index].active_turn_generation = 6;
        engram_note_turn_started(&mut inner, index);
    }
    runtime_state.lock().unwrap().observation_turn_generation = Some(6);
    send_acp(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "oc-live-cwd-then-cmd",
            "kind": "execute",
            "status": "completed",
            "rawInput": {
                "command": derived_cmd,
            },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
    finish_run(&worktree_child, "passed", &"7".repeat(64));
    assert_carried_fence_custody(&turn_child, "ran a `cd` command");

    // Scenario D (cwd-before-command order via status-bearing `in_progress` updates
    // on unbound OpenCode session, plus Lock-2 uncertainty guard on `in_progress`):
    reopen_peer_gate_turn(&turn_child);
    send_acp(
        json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "oc-live-in-progress-cwd-then-cmd",
            "kind": "execute",
            "title": "Run command",
            "status": "in_progress",
            "rawInput": {
                "cwd": worktree_a.to_string_lossy(),
            },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
    send_acp(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "oc-live-in-progress-cwd-then-cmd",
            "kind": "execute",
            "status": "in_progress",
            "rawInput": {
                "cwd": base_b.to_string_lossy(),
            },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
    ordinary_launch_gate(&turn_child, &worktree_child, false);
    send_acp(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "oc-live-in-progress-cwd-then-cmd",
            "kind": "execute",
            "status": "in_progress",
            "rawInput": {
                "command": derived_cmd,
            },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
    turn_child.record(|record| {
        let fence = record.engram.carried_checks[0].fence.as_deref();
        assert!(
            fence.is_some_and(|line| line.contains("ran a `cd` command") && line.contains("there")),
            "in_progress command-only update must use retained cwd base_b to fence worktree_child before rollover, got: {fence:?}"
        );
    });
    {
        let inner = turn_child.state.inner.lock().unwrap();
        let index = inner.find_session_index(&other).unwrap();
        let tracked = inner.sessions[index]
            .engram
            .running_command_worktrees
            .iter()
            .find(|(key, _)| key == "oc-live-in-progress-cwd-then-cmd")
            .map(|(_, wts)| wts.clone())
            .expect(
                "oc-live-in-progress-cwd-then-cmd must stay tracked in running_command_worktrees",
            );
        assert!(
            tracked.contains(&Some(expected_child_key.clone())),
            "active tracking must include derived worktree_child on in_progress command-only update: {tracked:?}"
        );
        assert!(
            tracked.contains(&Some(expected_a_key.clone())),
            "active tracking must retain prior worktree_a on in_progress command-only update: {tracked:?}"
        );
    }
    {
        let mut inner = turn_child.state.inner.lock().unwrap();
        let index = inner.find_session_index(&other).unwrap();
        inner.sessions[index].active_turn_generation = 7;
        engram_note_turn_started(&mut inner, index);
    }
    runtime_state.lock().unwrap().observation_turn_generation = Some(7);
    send_acp(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "oc-live-in-progress-cwd-then-cmd",
            "kind": "execute",
            "status": "completed",
            "rawInput": {
                "command": derived_cmd,
            },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
    finish_run(&worktree_child, "passed", &"8".repeat(64));
    assert_carried_fence_custody(&turn_child, "ran a `cd` command");

    // Scenario E (worktree-evicted unbound OpenCode `in_progress` cwd-only
    // continuation): start pending `derived_cmd` in `worktree_a`, evict its
    // live worktree slot via pre-limit seeding + 1 real overflow frame, then
    // send status-bearing `in_progress` with only `cwd: base_b`. The host must
    // merge retained `worktree_child` when restoring the slot, fencing the peer
    // gate and tracking `worktree_child` before terminal delivery.
    reopen_peer_gate_turn(&turn_child);
    send_acp(
        json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "oc-evicted-in-progress-cwd",
            "kind": "execute",
            "title": "Run command",
            "status": "pending",
            "rawInput": {
                "command": derived_cmd,
                "cwd": worktree_a.to_string_lossy(),
            },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
    seed_running_worktrees_for_eviction(
        &turn_child.state,
        &other,
        &["oc-evicted-in-progress-cwd"],
        "oc-evicted-cwd-pad",
    );
    send_acp(
        json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "oc-evicted-cwd-trigger",
            "kind": "execute",
            "title": "Run command",
            "status": "pending",
            "rawInput": { "command": "git status" },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
    {
        let inner = turn_child.state.inner.lock().unwrap();
        let index = inner.find_session_index(&other).unwrap();
        assert!(
            !inner.sessions[index]
                .engram
                .running_command_worktrees
                .iter()
                .any(|(key, _)| key == "oc-evicted-in-progress-cwd"),
            "target must be evicted from running_command_worktrees before in_progress cwd update"
        );
    }
    ordinary_launch_gate(&turn_child, &worktree_child, false);
    send_acp(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "oc-evicted-in-progress-cwd",
            "kind": "execute",
            "status": "in_progress",
            "rawInput": {
                "cwd": base_b.to_string_lossy(),
            },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
    turn_child.record(|record| {
        let fence = record.engram.carried_checks[0].fence.as_deref();
        assert!(
            fence.is_some_and(|line| line.contains("ran a command there")),
            "evicted in_progress cwd-only update must fence derived worktree_child before terminal, got: {fence:?}"
        );
    });
    {
        let inner = turn_child.state.inner.lock().unwrap();
        let index = inner.find_session_index(&other).unwrap();
        let tracked = inner.sessions[index]
            .engram
            .running_command_worktrees
            .iter()
            .find(|(key, _)| key == "oc-evicted-in-progress-cwd")
            .map(|(_, wts)| wts.clone())
            .expect("evicted in_progress update must restore running_command_worktrees slot");
        assert!(
            tracked.contains(&Some(expected_child_key.clone())),
            "restored slot must track derived worktree_child before terminal: {tracked:?}"
        );
    }
    {
        let mut inner = turn_child.state.inner.lock().unwrap();
        let index = inner.find_session_index(&other).unwrap();
        inner.sessions[index].active_turn_generation = 8;
        engram_note_turn_started(&mut inner, index);
    }
    runtime_state.lock().unwrap().observation_turn_generation = Some(8);
    send_acp(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "oc-evicted-in-progress-cwd",
            "kind": "execute",
            "status": "completed",
            "rawInput": {
                "command": derived_cmd,
            },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
    finish_run(&worktree_child, "passed", &"9".repeat(64));
    assert_carried_fence_custody(&turn_child, "ran a command there");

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
        reopen_peer_gate_turn(&turn_child);
        send_acp(
            json!({
                "sessionUpdate": "tool_call",
                "toolCallId": id,
                "kind": "execute",
                "title": "Run command",
                "status": "pending",
                "rawInput": {
                    "command": "touch from-child",
                    "cwd": worktree_child.to_string_lossy(),
                },
            }),
            &mut acp_turn_state,
            &mut recorder,
        );
        seed_running_worktrees_for_eviction(&turn_child.state, &other, &[id], pad_prefix);
        send_acp(
            json!({
                "sessionUpdate": "tool_call",
                "toolCallId": trigger_id,
                "kind": "execute",
                "title": "Run command",
                "status": "pending",
                "rawInput": { "command": "git status" },
            }),
            &mut acp_turn_state,
            &mut recorder,
        );
        {
            let inner = turn_child.state.inner.lock().unwrap();
            let index = inner.find_session_index(&other).unwrap();
            assert!(
                !inner.sessions[index]
                    .engram
                    .running_command_worktrees
                    .iter()
                    .any(|(key, _)| key == id),
                "{id}: target must be evicted before in_progress reinstatement"
            );
        }
        // Peer check open BEFORE reinstatement must be fenced immediately on
        // reinstatement (before terminal).
        ordinary_launch_gate(&turn_child, &worktree_child, false);
        send_acp(in_progress_update, &mut acp_turn_state, &mut recorder);
        turn_child.record(|record| {
            let fence = record.engram.carried_checks[0].fence.as_deref();
            assert!(
                fence.is_some(),
                "{id}: evicted in_progress reinstatement must fence worktree_child before terminal, got: {fence:?}"
            );
        });
        {
            let inner = turn_child.state.inner.lock().unwrap();
            let index = inner.find_session_index(&other).unwrap();
            let tracked = inner.sessions[index]
                .engram
                .running_command_worktrees
                .iter()
                .find(|(key, _)| key == id)
                .map(|(_, wts)| wts.clone())
                .expect("evicted in_progress update must restore running_command_worktrees slot");
            assert!(
                tracked.contains(&Some(expected_child_key.clone())),
                "{id}: restored running_command_worktrees slot must include worktree_child before terminal: {tracked:?}"
            );
        }
        finish_run(&worktree_child, "passed", &run_sha_a.repeat(64));
        assert_carried_fence_custody(&turn_child, "ran a");
        // A NEW peer check launched on `worktree_child` while `other` is active
        // AFTER reinstatement (and BEFORE terminal) must be refused at launch
        // because `running_command_worktrees` now carries `worktree_child`.
        {
            let mut inner = turn_child.state.inner.lock().unwrap();
            let index = inner.find_session_index(&other).unwrap();
            inner.sessions[index].session.status = SessionStatus::Active;
            let peer_index = inner.find_session_index(&turn_child.session_id).unwrap();
            let cause = engram_other_writer_cause_cached(
                &mut inner,
                peer_index,
                &worktree_child.to_string_lossy(),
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
        send_acp(
            json!({
                "sessionUpdate": "tool_call_update",
                "toolCallId": id,
                "kind": "execute",
                "status": "completed",
                "rawInput": {
                    "command": "touch from-child",
                },
            }),
            &mut acp_turn_state,
            &mut recorder,
        );
    }

    // Lock-2 `acp_progress_uncertain == true` guard on status-bearing
    // `in_progress` cwd-only update: keep `runtime_state.observation_turn_generation`
    // at 8 (matching the still-`Open` entry) while advancing the session's
    // `active_turn_generation` to 9 between off-lock resolution and Lock 2, so
    // `confirm_live_continuation_target` returns false (`acp_progress_retained_confirmed
    // == false`) while `has_open_acp_progress_continuation_start` remains true
    // (`acp_progress_uncertain == true`). Lock 2 must neither merge the
    // invalidated snapshot nor mark `base_b` covered, so a subsequent retained
    // terminal naming `base_b` still fences `worktree_child`.
    reopen_peer_gate_turn(&turn_child);
    send_acp(
        json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "oc-in-progress-uncertain",
            "kind": "execute",
            "title": "Run command",
            "status": "in_progress",
            "rawInput": {
                "command": derived_cmd,
                "cwd": worktree_a.to_string_lossy(),
            },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
    ordinary_launch_gate(&turn_child, &worktree_child, false);
    let start_hook_fired = Arc::new(AtomicBool::new(false));
    let start_hook_fired_clone = start_hook_fired.clone();
    let state_clone = turn_child.state.clone();
    let other_clone = other.clone();
    TEST_ENGRAM_AFTER_START_RESOLUTION.with(|slot| {
        *slot.borrow_mut() = Some(Box::new(move || {
            let mut inner = state_clone.inner.lock().unwrap();
            let index = inner.find_session_index(&other_clone).unwrap();
            inner.sessions[index].active_turn_generation = 9;
            start_hook_fired_clone.store(true, Ordering::SeqCst);
        }));
    });
    send_acp(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "oc-in-progress-uncertain",
            "kind": "execute",
            "status": "in_progress",
            "rawInput": {
                "cwd": base_b.to_string_lossy(),
            },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
    assert!(
        start_hook_fired.load(Ordering::SeqCst),
        "start resolution uncertainty hook must fire before final start lock"
    );
    turn_child.record(|record| {
        assert_eq!(
            record.engram.carried_checks[0].fence, None,
            "uncertain in_progress cwd-only update must not merge invalidated snapshot"
        );
    });
    {
        let inner = turn_child.state.inner.lock().unwrap();
        let base_b_key = Some(engram_worktree_root(&base_b));
        assert_eq!(
            inner
                .engram_reported_command_starts
                .uncovered_write_worktrees(
                    &other,
                    Agent::OpenCode,
                    Some(&runtime_token),
                    "oc-in-progress-uncertain",
                    std::slice::from_ref(&base_b_key),
                    false,
                ),
            Some((vec![base_b_key], false)),
            "acp_progress_uncertain must suppress marking base_b covered"
        );
    }
    {
        let mut inner = turn_child.state.inner.lock().unwrap();
        let index = inner.find_session_index(&other).unwrap();
        engram_note_turn_started(&mut inner, index);
    }
    runtime_state.lock().unwrap().observation_turn_generation = Some(9);
    send_acp(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "oc-in-progress-uncertain",
            "kind": "execute",
            "status": "completed",
            "rawInput": {
                "cwd": base_b.to_string_lossy(),
            },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
    finish_run(&worktree_child, "passed", &"a".repeat(64));
    assert_carried_fence_custody(&turn_child, "ran a command there");
}

#[test]
fn opencode_evicted_overflowed_in_progress_reinstatement_preserves_wildcard_protection_and_controls()
 {
    let (turn_17, worktree_17) = ordinary_carried_turn("reported-start-acp-overflow-wt17");
    let project_id = turn_17.record(|record| record.session.project_id.clone().unwrap());
    let worktree_a = turn_17.root.join(".worktrees").join("wt-a-overflow");
    fs::create_dir_all(&worktree_a).unwrap();
    fs::write(
        worktree_a.join(".git"),
        "gitdir: ../.git/worktrees/wt-a-overflow\n",
    )
    .unwrap();
    let other =
        create_test_project_session(&turn_17.state, Agent::OpenCode, &project_id, &worktree_a);
    let runtime_token = RuntimeToken::Acp("opencode-overflow-reinstate-rt".to_owned());
    let runtime_state = Arc::new(Mutex::new(AcpRuntimeState {
        observation_turn_generation: Some(1),
        ..AcpRuntimeState::default()
    }));
    let (input_tx, _input_rx) = mpsc::channel();
    let _parked = phase_sync::ParkedProcess::spawn();
    let mut acp_turn_state = AcpTurnState::default();
    let mut recorder = SessionRecorder::new(turn_17.state.clone(), other.clone());
    let send_acp =
        |update: Value, acp_turn_state: &mut AcpTurnState, recorder: &mut SessionRecorder| {
            handle_acp_notification(
                "session/update",
                &json!({ "params": { "update": update } }),
                &turn_17.state,
                &other,
                &runtime_token,
                &runtime_state,
                &input_tx,
                acp_turn_state,
                recorder,
                AcpAgent::OpenCode,
            )
            .unwrap();
        };
    {
        let mut inner = turn_17.state.inner.lock().unwrap();
        let index = inner.find_session_index(&other).unwrap();
        inner.sessions[index].active_turn_generation = 1;
        inner.sessions[index].runtime = SessionRuntime::Acp(AcpRuntimeHandle {
            runtime_id: "opencode-overflow-reinstate-rt".to_owned(),
            agent: AcpAgent::OpenCode,
            input_tx: input_tx.clone(),
            #[cfg(windows)]
            process_tree: None,
            process: _parked.process.clone(),
            turn_lifecycle: Arc::new((Mutex::new(false), Condvar::new())),
        });
    }

    // 1. Control AT CAP (16 distinct worktrees, NOT overflowed): start at
    //    `worktree_a`, seed to exact cap (16), evict its live slot, then send
    //    status-only `in_progress`. An unrelated foreign worktree MUST NOT get
    //    spurious fencing or launch blocking.
    send_acp(
        json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "oc-at-cap",
            "kind": "execute",
            "title": "Run command",
            "status": "pending",
            "rawInput": {
                "command": "touch at-cap",
                "cwd": worktree_a.to_string_lossy(),
            },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
    {
        let mut inner = turn_17.state.inner.lock().unwrap();
        inner
            .engram_reported_command_starts
            .seed_protected_worktrees_to_cap(
                &other,
                Agent::OpenCode,
                Some(&runtime_token),
                "oc-at-cap",
                "at-cap",
            );
    }
    seed_running_worktrees_for_eviction(&turn_17.state, &other, &["oc-at-cap"], "oc-at-cap-pad");
    send_acp(
        json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "oc-at-cap-trigger",
            "kind": "execute",
            "title": "Run command",
            "status": "pending",
            "rawInput": { "command": "git status" },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
    ordinary_launch_gate(&turn_17, &worktree_17, false);
    send_acp(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "oc-at-cap",
            "kind": "execute",
            "status": "in_progress",
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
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
    send_acp(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "oc-at-cap",
            "kind": "execute",
            "status": "completed",
            "rawInput": { "command": "touch at-cap" },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );

    // 2. OVERFLOWED (`cap + 1` via ONE real handler event): start at
    //    `worktree_a`, seed to exact cap (16), then send ONE real statusless
    //    `cwd: worktree_17` update through `handle_acp_notification` so
    //    `worktree_17` crosses cap 16 and sets `protected_worktrees_overflowed`.
    send_acp(
        json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "oc-overflow-17",
            "kind": "execute",
            "title": "Run command",
            "status": "pending",
            "rawInput": {
                "command": "touch overflow-17",
                "cwd": worktree_a.to_string_lossy(),
            },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
    {
        let mut inner = turn_17.state.inner.lock().unwrap();
        inner
            .engram_reported_command_starts
            .seed_protected_worktrees_to_cap(
                &other,
                Agent::OpenCode,
                Some(&runtime_token),
                "oc-overflow-17",
                "overflow",
            );
    }
    // Cross the cap by ONE real handler event naming `worktree_17`.
    send_acp(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "oc-overflow-17",
            "kind": "execute",
            "rawInput": {
                "cwd": worktree_17.to_string_lossy(),
            },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
    // Evict its live worktree slot via pre-limit seeding + 1 real trigger frame.
    seed_running_worktrees_for_eviction(
        &turn_17.state,
        &other,
        &["oc-overflow-17"],
        "oc-overflow-pad",
    );
    send_acp(
        json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "oc-overflow-trigger",
            "kind": "execute",
            "title": "Run command",
            "status": "pending",
            "rawInput": { "command": "git status" },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
    {
        let inner = turn_17.state.inner.lock().unwrap();
        let index = inner.find_session_index(&other).unwrap();
        assert!(
            !inner.sessions[index]
                .engram
                .running_command_worktrees
                .iter()
                .any(|(key, _)| key == "oc-overflow-17"),
            "oc-overflow-17 must be evicted before status-only in_progress reinstatement"
        );
    }

    // 2a. Peer gate opened in omitted 17th worktree BEFORE reinstatement MUST
    //     be fenced immediately on status-only `in_progress` (before terminal).
    reopen_peer_gate_turn(&turn_17);
    ordinary_launch_gate(&turn_17, &worktree_17, false);
    send_acp(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "oc-overflow-17",
            "kind": "execute",
            "status": "in_progress",
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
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
    send_acp(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "oc-overflow-17",
            "kind": "execute",
            "rawInput": {
                "cwd": worktree_a.to_string_lossy(),
            },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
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
                    Some(&runtime_token),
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
    send_acp(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "oc-overflow-17",
            "kind": "execute",
            "status": "completed",
            "rawInput": {
                "command": "touch overflow-17",
            },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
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
    let (project_id, binding, trace_template) = turn_17.record(|record| {
        (
            record.session.project_id.clone().unwrap(),
            record.engram.work_binding.clone().unwrap(),
            record.engram.unadmitted_active_turn.clone().unwrap(),
        )
    });
    let worktree_a = turn_17.root.join(".worktrees").join("wt-a-statusless");
    fs::create_dir_all(&worktree_a).unwrap();
    fs::write(
        worktree_a.join(".git"),
        "gitdir: ../.git/worktrees/wt-a-statusless\n",
    )
    .unwrap();
    let other =
        create_test_project_session(&turn_17.state, Agent::OpenCode, &project_id, &worktree_a);
    let runtime_token = RuntimeToken::Acp("opencode-statusless-reinstate-rt".to_owned());
    let runtime_state = Arc::new(Mutex::new(AcpRuntimeState {
        observation_turn_generation: Some(1),
        ..AcpRuntimeState::default()
    }));
    let (input_tx, _input_rx) = mpsc::channel();
    let _parked = phase_sync::ParkedProcess::spawn();
    let mut acp_turn_state = AcpTurnState::default();
    let mut recorder = SessionRecorder::new(turn_17.state.clone(), other.clone());
    let send_acp =
        |update: Value, acp_turn_state: &mut AcpTurnState, recorder: &mut SessionRecorder| {
            handle_acp_notification(
                "session/update",
                &json!({ "params": { "update": update } }),
                &turn_17.state,
                &other,
                &runtime_token,
                &runtime_state,
                &input_tx,
                acp_turn_state,
                recorder,
                AcpAgent::OpenCode,
            )
            .unwrap();
        };
    {
        let mut inner = turn_17.state.inner.lock().unwrap();
        let index = inner.find_session_index(&other).unwrap();
        let mut other_trace = trace_template;
        other_trace.generation = 1;
        other_trace.host_turn_ref = "bound-opencode-statusless-turn".to_owned();
        if let Some(root) = other_trace
            .opening_root
            .as_mut()
            .and_then(|opening| opening.source_root.as_mut())
        {
            root.root = worktree_a.to_string_lossy().into_owned();
        }
        inner.sessions[index].engram.work_binding = Some(binding);
        inner.sessions[index].engram.unadmitted_active_turn = Some(other_trace);
        inner.sessions[index].active_turn_generation = 1;
        inner.sessions[index].runtime = SessionRuntime::Acp(AcpRuntimeHandle {
            runtime_id: "opencode-statusless-reinstate-rt".to_owned(),
            agent: AcpAgent::OpenCode,
            input_tx: input_tx.clone(),
            #[cfg(windows)]
            process_tree: None,
            process: _parked.process.clone(),
            turn_lifecycle: Arc::new((Mutex::new(false), Condvar::new())),
        });
    }

    // 1. Control AT CAP (16 distinct worktrees, NOT overflowed): statusless
    //    cwd-only update on an evicted bound command restores known worktrees
    //    without wildcard `None` and does not spuriously fence `worktree_17`.
    send_acp(
        json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "oc-sl-at-cap",
            "kind": "execute",
            "title": "Run command",
            "status": "pending",
            "rawInput": {
                "command": "touch sl-at-cap",
                "cwd": worktree_a.to_string_lossy(),
            },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
    {
        let mut inner = turn_17.state.inner.lock().unwrap();
        inner
            .engram_reported_command_starts
            .seed_protected_worktrees_to_cap(
                &other,
                Agent::OpenCode,
                Some(&runtime_token),
                "oc-sl-at-cap",
                "sl-at-cap",
            );
    }
    seed_running_worktrees_for_eviction(&turn_17.state, &other, &["oc-sl-at-cap"], "oc-sl-cap-pad");
    send_acp(
        json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "oc-sl-cap-trigger",
            "kind": "execute",
            "title": "Run command",
            "status": "pending",
            "rawInput": { "command": "git status" },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
    ordinary_launch_gate(&turn_17, &worktree_17, false);
    send_acp(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "oc-sl-at-cap",
            "kind": "execute",
            "rawInput": {
                "command": "touch sl-at-cap",
                "cwd": worktree_a.to_string_lossy(),
            },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
    turn_17.record(|record| {
        assert_eq!(
            record.engram.carried_checks[0].fence, None,
            "at-cap (non-overflowed) statusless reinstatement must not spuriously fence worktree_17"
        );
    });
    assert_carried_gate_unfenced(&turn_17, &worktree_17);
    {
        let inner = turn_17.state.inner.lock().unwrap();
        let index = inner.find_session_index(&other).unwrap();
        let tracked = inner.sessions[index]
            .engram
            .running_command_worktrees
            .iter()
            .find(|(key, _)| key == "oc-sl-at-cap")
            .map(|(_, wts)| wts.clone())
            .expect("at-cap statusless reinstatement should restore live worktrees");
        assert!(
            !tracked.contains(&None),
            "at-cap statusless reinstatement must not add wildcard None: {tracked:?}"
        );
        assert!(
            tracked.len() >= 16,
            "at-cap statusless reinstatement must restore retained known worktrees: {tracked:?}"
        );
    }
    send_acp(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "oc-sl-at-cap",
            "kind": "execute",
            "status": "completed",
            "rawInput": { "command": "touch sl-at-cap" },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );

    // 2. OVERFLOWED (17 worktrees, `worktree_17` omitted past cap): evict live
    //    slot while `running_command_keys` still holds `oc-sl-overflow-17`.
    send_acp(
        json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "oc-sl-overflow-17",
            "kind": "execute",
            "title": "Run command",
            "status": "pending",
            "rawInput": {
                "command": "touch sl-overflow-17",
                "cwd": worktree_a.to_string_lossy(),
            },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
    {
        let mut inner = turn_17.state.inner.lock().unwrap();
        inner
            .engram_reported_command_starts
            .seed_protected_worktrees_to_cap(
                &other,
                Agent::OpenCode,
                Some(&runtime_token),
                "oc-sl-overflow-17",
                "sl-overflow-17",
            );
    }
    send_acp(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "oc-sl-overflow-17",
            "kind": "execute",
            "rawInput": {
                "cwd": worktree_17.to_string_lossy(),
            },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
    seed_running_worktrees_for_eviction(
        &turn_17.state,
        &other,
        &["oc-sl-overflow-17"],
        "oc-sl-ovf-pad",
    );
    send_acp(
        json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "oc-sl-ovf-trigger",
            "kind": "execute",
            "title": "Run command",
            "status": "pending",
            "rawInput": { "command": "git status" },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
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
    send_acp(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "oc-sl-overflow-17",
            "kind": "execute",
            "rawInput": {
                "cwd": worktree_a.to_string_lossy(),
            },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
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
    send_acp(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "oc-sl-overflow-17",
            "kind": "execute",
            "status": "in_progress",
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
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

#[test]
fn contradictory_terminal_with_absolute_launcher_script_fences_target_and_preserves_unreported_control()
 {
    let (turn_b, worktree_b) = ordinary_carried_turn("reported-start-contra-launcher-b");
    let project_id = turn_b.record(|record| record.session.project_id.clone().unwrap());
    let worktree_a = turn_b.root.join(".worktrees").join("wt-a-contra-launcher");
    fs::create_dir_all(&worktree_a).unwrap();
    fs::write(
        worktree_a.join(".git"),
        "gitdir: ../.git/worktrees/wt-a-contra-launcher\n",
    )
    .unwrap();
    fs::create_dir_all(worktree_b.join("scripts")).unwrap();
    fs::write(
        worktree_b.join("scripts").join("test-launcher.mjs"),
        "// test launcher fixture\n",
    )
    .unwrap();

    let other =
        create_test_project_session(&turn_b.state, Agent::OpenCode, &project_id, &worktree_a);
    let runtime_token = RuntimeToken::Acp("opencode-contra-launcher-rt".to_owned());
    let runtime_state = Arc::new(Mutex::new(AcpRuntimeState {
        observation_turn_generation: Some(1),
        ..AcpRuntimeState::default()
    }));
    let (input_tx, _input_rx) = mpsc::channel();
    let _parked = phase_sync::ParkedProcess::spawn();
    let mut acp_turn_state = AcpTurnState::default();
    let mut recorder = SessionRecorder::new(turn_b.state.clone(), other.clone());
    let send_acp =
        |update: Value, acp_turn_state: &mut AcpTurnState, recorder: &mut SessionRecorder| {
            handle_acp_notification(
                "session/update",
                &json!({ "params": { "update": update } }),
                &turn_b.state,
                &other,
                &runtime_token,
                &runtime_state,
                &input_tx,
                acp_turn_state,
                recorder,
                AcpAgent::OpenCode,
            )
            .unwrap();
        };
    {
        let mut inner = turn_b.state.inner.lock().unwrap();
        let index = inner.find_session_index(&other).unwrap();
        inner.sessions[index].active_turn_generation = 1;
        inner.sessions[index].runtime = SessionRuntime::Acp(AcpRuntimeHandle {
            runtime_id: "opencode-contra-launcher-rt".to_owned(),
            agent: AcpAgent::OpenCode,
            input_tx: input_tx.clone(),
            #[cfg(windows)]
            process_tree: None,
            process: _parked.process.clone(),
            turn_lifecycle: Arc::new((Mutex::new(false), Condvar::new())),
        });
    }

    // Start two commands in worktree A, then roll to Turn 2 so both lose their
    // live keys while remaining unsettled in `engram_reported_command_starts`.
    send_acp(
        json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "oc-contra-launcher",
            "kind": "execute",
            "title": "Run command",
            "status": "in_progress",
            "rawInput": { "command": "touch a-orig.txt" },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
    send_acp(
        json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "oc-contra-plain",
            "kind": "execute",
            "title": "Run command",
            "status": "in_progress",
            "rawInput": { "command": "touch a-plain-orig.txt" },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
    {
        let mut inner = turn_b.state.inner.lock().unwrap();
        let index = inner.find_session_index(&other).unwrap();
        inner.sessions[index].active_turn_generation = 2;
        engram_note_turn_started(&mut inner, index);
        runtime_state.lock().unwrap().observation_turn_generation = Some(2);
    }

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
    send_acp(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "oc-contra-launcher",
            "kind": "execute",
            "status": "completed",
            "rawInput": { "command": launcher_cmd },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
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
                Some(&runtime_token),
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
                    Some(&runtime_token),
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
    send_acp(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "oc-contra-plain",
            "kind": "execute",
            "status": "completed",
            "rawInput": { "command": "touch a-plain-different.txt" },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
    assert_carried_gate_unfenced(&turn_b, &worktree_b);

    // 2. Controls on writer root A: (a) a contradictory launcher terminal
    //    targeting external B still preserves existing `UnreportedCommand`
    //    protection on writer root A; (b) a truly unreported terminal in A
    //    fences A with `UnreportedCommand`.
    let (turn_a, worktree_a_ctrl) = ordinary_carried_turn("reported-start-contra-launcher-ctrl-a");
    let project_a = turn_a.record(|record| record.session.project_id.clone().unwrap());
    let other_a =
        create_test_project_session(&turn_a.state, Agent::OpenCode, &project_a, &worktree_a_ctrl);
    let runtime_a = RuntimeToken::Acp("opencode-contra-launcher-a-rt".to_owned());
    let runtime_state_a = Arc::new(Mutex::new(AcpRuntimeState {
        observation_turn_generation: Some(1),
        ..AcpRuntimeState::default()
    }));
    let (input_tx_a, _input_rx_a) = mpsc::channel();
    let _parked_a = phase_sync::ParkedProcess::spawn();
    let mut acp_turn_state_a = AcpTurnState::default();
    let mut recorder_a = SessionRecorder::new(turn_a.state.clone(), other_a.clone());
    let send_acp_a =
        |update: Value, acp_turn_state: &mut AcpTurnState, recorder: &mut SessionRecorder| {
            handle_acp_notification(
                "session/update",
                &json!({ "params": { "update": update } }),
                &turn_a.state,
                &other_a,
                &runtime_a,
                &runtime_state_a,
                &input_tx_a,
                acp_turn_state,
                recorder,
                AcpAgent::OpenCode,
            )
            .unwrap();
        };
    {
        let mut inner = turn_a.state.inner.lock().unwrap();
        let index = inner.find_session_index(&other_a).unwrap();
        inner.sessions[index].active_turn_generation = 1;
        inner.sessions[index].runtime = SessionRuntime::Acp(AcpRuntimeHandle {
            runtime_id: "opencode-contra-launcher-a-rt".to_owned(),
            agent: AcpAgent::OpenCode,
            input_tx: input_tx_a.clone(),
            #[cfg(windows)]
            process_tree: None,
            process: _parked_a.process.clone(),
            turn_lifecycle: Arc::new((Mutex::new(false), Condvar::new())),
        });
    }
    send_acp_a(
        json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "oc-contra-a-keep",
            "kind": "execute",
            "title": "Run command",
            "status": "pending",
            "rawInput": { "command": "touch keep-a.txt" },
        }),
        &mut acp_turn_state_a,
        &mut recorder_a,
    );
    seed_running_worktrees_for_eviction(
        &turn_a.state,
        &other_a,
        &["oc-contra-a-keep"],
        "oc-contra-a-pad",
    );
    send_acp_a(
        json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "oc-contra-a-trigger",
            "kind": "execute",
            "title": "Run command",
            "status": "pending",
            "rawInput": { "command": "git status" },
        }),
        &mut acp_turn_state_a,
        &mut recorder_a,
    );
    ordinary_launch_gate(&turn_a, &worktree_a_ctrl, false);
    send_acp_a(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "oc-contra-a-keep",
            "kind": "execute",
            "status": "completed",
            "rawInput": { "command": launcher_cmd },
        }),
        &mut acp_turn_state_a,
        &mut recorder_a,
    );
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
    send_acp_a(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "oc-truly-unreported-control",
            "kind": "execute",
            "status": "completed",
            "rawInput": { "command": "touch unreported-a.txt" },
        }),
        &mut acp_turn_state_a,
        &mut recorder_a,
    );
    finish_run(&worktree_a_ctrl, "passed", &"2".repeat(64));
    assert_carried_fence_custody(&turn_a, "whose start TermAl was not told");
}

#[test]
fn bound_opencode_ambiguous_evicted_cwd_only_terminal_fences_writer_root_a() {
    let (turn_a, worktree_a) = ordinary_carried_turn("reported-start-bound-ambig-term-a");
    let (project_id, binding, trace_template) = turn_a.record(|record| {
        (
            record.session.project_id.clone().unwrap(),
            record.engram.work_binding.clone().unwrap(),
            record.engram.unadmitted_active_turn.clone().unwrap(),
        )
    });
    let worktree_b = turn_a.root.join(".worktrees").join("wt-b-ambig-term");
    fs::create_dir_all(&worktree_b).unwrap();
    fs::write(
        worktree_b.join(".git"),
        "gitdir: ../.git/worktrees/wt-b-ambig-term\n",
    )
    .unwrap();
    let other =
        create_test_project_session(&turn_a.state, Agent::OpenCode, &project_id, &worktree_a);
    let runtime_token = RuntimeToken::Acp("opencode-bound-ambig-term-rt".to_owned());
    let runtime_state = Arc::new(Mutex::new(AcpRuntimeState {
        observation_turn_generation: Some(1),
        ..AcpRuntimeState::default()
    }));
    let (input_tx, _input_rx) = mpsc::channel();
    let _parked = phase_sync::ParkedProcess::spawn();
    let mut acp_turn_state = AcpTurnState::default();
    let mut recorder = SessionRecorder::new(turn_a.state.clone(), other.clone());
    let send_acp =
        |update: Value, acp_turn_state: &mut AcpTurnState, recorder: &mut SessionRecorder| {
            handle_acp_notification(
                "session/update",
                &json!({ "params": { "update": update } }),
                &turn_a.state,
                &other,
                &runtime_token,
                &runtime_state,
                &input_tx,
                acp_turn_state,
                recorder,
                AcpAgent::OpenCode,
            )
            .unwrap();
        };
    {
        let mut inner = turn_a.state.inner.lock().unwrap();
        let index = inner.find_session_index(&other).unwrap();
        let mut other_trace = trace_template;
        other_trace.generation = 1;
        other_trace.host_turn_ref = "bound-opencode-ambig-term-turn".to_owned();
        if let Some(root) = other_trace
            .opening_root
            .as_mut()
            .and_then(|opening| opening.source_root.as_mut())
        {
            root.root = worktree_a.to_string_lossy().into_owned();
        }
        inner.sessions[index].engram.work_binding = Some(binding);
        inner.sessions[index].engram.unadmitted_active_turn = Some(other_trace);
        inner.sessions[index].active_turn_generation = 1;
        inner.sessions[index].runtime = SessionRuntime::Acp(AcpRuntimeHandle {
            runtime_id: "opencode-bound-ambig-term-rt".to_owned(),
            agent: AcpAgent::OpenCode,
            input_tx: input_tx.clone(),
            #[cfg(windows)]
            process_tree: None,
            process: _parked.process.clone(),
            turn_lifecycle: Arc::new((Mutex::new(false), Condvar::new())),
        });
    }

    // Start call in A, evict its worktree slot while bound key stays in
    // `running_command_keys`, then send a contradictory statusless update in B
    // which marks the retained start Ambiguous.
    send_acp(
        json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "oc-ambig-cwd-term",
            "kind": "execute",
            "title": "Run command",
            "status": "pending",
            "rawInput": {
                "command": "touch ambig-orig.txt",
                "cwd": worktree_a.to_string_lossy(),
            },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
    seed_running_worktrees_for_eviction(
        &turn_a.state,
        &other,
        &["oc-ambig-cwd-term"],
        "oc-ambig-pad",
    );
    send_acp(
        json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "oc-ambig-trigger",
            "kind": "execute",
            "title": "Run command",
            "status": "pending",
            "rawInput": { "command": "git status" },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
    send_acp(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "oc-ambig-cwd-term",
            "kind": "execute",
            "rawInput": {
                "command": "touch ambig-contradiction.txt",
                "cwd": worktree_b.to_string_lossy(),
            },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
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
                Some(&runtime_token),
                "oc-ambig-cwd-term",
            ),
            "contradictory statusless update must mark entry Ambiguous (not unsettled)"
        );
    }

    // Open peer carried gate on writer's session root A, then send a cwd-only
    // terminal pointing to B. The description must NOT recreate a raw worktree
    // slot or bypass UnreportedCommand on A.
    ordinary_launch_gate(&turn_a, &worktree_a, false);
    send_acp(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "oc-ambig-cwd-term",
            "kind": "execute",
            "status": "completed",
            "rawInput": {
                "cwd": worktree_b.to_string_lossy(),
            },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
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
    let (project_id, binding, trace_template) = turn_a.record(|record| {
        (
            record.session.project_id.clone().unwrap(),
            record.engram.work_binding.clone().unwrap(),
            record.engram.unadmitted_active_turn.clone().unwrap(),
        )
    });
    let worktree_b = turn_a.root.join(".worktrees").join("wt-b-evict-water");
    fs::create_dir_all(&worktree_b).unwrap();
    fs::write(
        worktree_b.join(".git"),
        "gitdir: ../.git/worktrees/wt-b-evict-water\n",
    )
    .unwrap();
    let other =
        create_test_project_session(&turn_a.state, Agent::OpenCode, &project_id, &worktree_a);
    let runtime_token = RuntimeToken::Acp("opencode-bound-evict-water-rt".to_owned());
    let runtime_state = Arc::new(Mutex::new(AcpRuntimeState {
        observation_turn_generation: Some(1),
        ..AcpRuntimeState::default()
    }));
    let (input_tx, _input_rx) = mpsc::channel();
    let _parked = phase_sync::ParkedProcess::spawn();
    let mut acp_turn_state = AcpTurnState::default();
    let mut recorder = SessionRecorder::new(turn_a.state.clone(), other.clone());
    let send_acp =
        |update: Value, acp_turn_state: &mut AcpTurnState, recorder: &mut SessionRecorder| {
            handle_acp_notification(
                "session/update",
                &json!({ "params": { "update": update } }),
                &turn_a.state,
                &other,
                &runtime_token,
                &runtime_state,
                &input_tx,
                acp_turn_state,
                recorder,
                AcpAgent::OpenCode,
            )
            .unwrap();
        };
    {
        let mut inner = turn_a.state.inner.lock().unwrap();
        let index = inner.find_session_index(&other).unwrap();
        let mut other_trace = trace_template;
        other_trace.generation = 1;
        other_trace.host_turn_ref = "bound-opencode-evict-water-turn-1".to_owned();
        if let Some(root) = other_trace
            .opening_root
            .as_mut()
            .and_then(|opening| opening.source_root.as_mut())
        {
            root.root = worktree_a.to_string_lossy().into_owned();
        }
        inner.sessions[index].engram.work_binding = Some(binding);
        inner.sessions[index].engram.unadmitted_active_turn = Some(other_trace);
        inner.sessions[index].active_turn_generation = 1;
        inner.sessions[index].runtime = SessionRuntime::Acp(AcpRuntimeHandle {
            runtime_id: "opencode-bound-evict-water-rt".to_owned(),
            agent: AcpAgent::OpenCode,
            input_tx: input_tx.clone(),
            #[cfg(windows)]
            process_tree: None,
            process: _parked.process.clone(),
            turn_lifecycle: Arc::new((Mutex::new(false), Condvar::new())),
        });
    }

    // Turn 1: start and settle "oc-water-reuse", then overflow the 512-entry
    // reported-start history cap so its tombstone is evicted (setting
    // max_evicted = Some(1)).
    send_acp(
        json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "oc-water-reuse",
            "kind": "execute",
            "status": "in_progress",
            "title": "Run command",
            "rawInput": { "command": "touch water-reuse.txt" },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
    send_acp(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "oc-water-reuse",
            "kind": "execute",
            "status": "completed",
            "title": "Run command",
            "rawInput": { "command": "touch water-reuse.txt" },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
    seed_reported_starts_to_limit_minus(
        &turn_a.state,
        &other,
        Agent::OpenCode,
        Some(runtime_token.clone()),
        1,
        1,
        "oc-water-seed",
    );
    for id in ["oc-water-fill-1", "oc-water-fill-2"] {
        send_acp(
            json!({
                "sessionUpdate": "tool_call",
                "toolCallId": id,
                "kind": "execute",
                "status": "in_progress",
                "title": "Run command",
                "rawInput": { "command": "git status" },
            }),
            &mut acp_turn_state,
            &mut recorder,
        );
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
    runtime_state.lock().unwrap().observation_turn_generation = Some(2);
    send_acp(
        json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "oc-water-reuse",
            "kind": "execute",
            "status": "pending",
            "title": "Run command",
            "rawInput": {
                "command": "touch water-reuse.txt",
                "cwd": worktree_a.to_string_lossy(),
            },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
    seed_running_worktrees_for_eviction(&turn_a.state, &other, &["oc-water-reuse"], "oc-water-pad");
    send_acp(
        json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "oc-water-trigger",
            "kind": "execute",
            "status": "pending",
            "title": "Run command",
            "rawInput": { "command": "git status" },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );

    // Delayed progress update under active eviction watermark must NOT restore
    // `running_command_worktrees` or mutate successor protection.
    send_acp(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "oc-water-reuse",
            "kind": "execute",
            "status": "in_progress",
            "rawInput": {
                "command": "touch water-reuse.txt",
                "cwd": worktree_b.to_string_lossy(),
            },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
    {
        let inner = turn_a.state.inner.lock().unwrap();
        let index = inner.find_session_index(&other).unwrap();
        assert!(
            !inner.sessions[index]
                .engram
                .running_command_worktrees
                .iter()
                .any(|(key, _)| key == "oc-water-reuse"),
            "delayed in_progress after history eviction must not reinstate raw worktree slot"
        );
    }

    // Open peer carried gate on writer's session root A, then deliver a delayed
    // terminal repeating the command with `cwd = worktree_b`. Because history
    // eviction requires post-eviction execution proof that ACP lacks, the
    // terminal description must NOT reinstate a raw slot or consume/enrich the
    // Turn-2 successor, and END must fence A via `UnreportedCommand`.
    ordinary_launch_gate(&turn_a, &worktree_a, false);
    send_acp(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "oc-water-reuse",
            "kind": "execute",
            "status": "completed",
            "rawInput": {
                "command": "touch water-reuse.txt",
                "cwd": worktree_b.to_string_lossy(),
            },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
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
                Some(&runtime_token),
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
                    Some(&runtime_token),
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
    let (project_id, binding, trace_template) = turn_a.record(|record| {
        (
            record.session.project_id.clone().unwrap(),
            record.engram.work_binding.clone().unwrap(),
            record.engram.unadmitted_active_turn.clone().unwrap(),
        )
    });
    let worktree_b = turn_a.root.join(".worktrees").join("wt-b-ambig-prog");
    fs::create_dir_all(&worktree_b).unwrap();
    fs::write(
        worktree_b.join(".git"),
        "gitdir: ../.git/worktrees/wt-b-ambig-prog\n",
    )
    .unwrap();
    let other =
        create_test_project_session(&turn_a.state, Agent::OpenCode, &project_id, &worktree_a);
    let peer_b = create_test_project_session(&turn_a.state, Agent::Codex, &project_id, &worktree_b);
    let runtime_token = RuntimeToken::Acp("opencode-bound-ambig-prog-rt".to_owned());
    let runtime_state = Arc::new(Mutex::new(AcpRuntimeState {
        observation_turn_generation: Some(1),
        ..AcpRuntimeState::default()
    }));
    let (input_tx, _input_rx) = mpsc::channel();
    let _parked = phase_sync::ParkedProcess::spawn();
    let mut acp_turn_state = AcpTurnState::default();
    let mut recorder = SessionRecorder::new(turn_a.state.clone(), other.clone());
    let send_acp =
        |update: Value, acp_turn_state: &mut AcpTurnState, recorder: &mut SessionRecorder| {
            handle_acp_notification(
                "session/update",
                &json!({ "params": { "update": update } }),
                &turn_a.state,
                &other,
                &runtime_token,
                &runtime_state,
                &input_tx,
                acp_turn_state,
                recorder,
                AcpAgent::OpenCode,
            )
            .unwrap();
        };
    {
        let mut inner = turn_a.state.inner.lock().unwrap();
        let index = inner.find_session_index(&other).unwrap();
        let mut other_trace = trace_template;
        other_trace.generation = 1;
        other_trace.host_turn_ref = "bound-opencode-ambig-prog-turn".to_owned();
        if let Some(root) = other_trace
            .opening_root
            .as_mut()
            .and_then(|opening| opening.source_root.as_mut())
        {
            root.root = worktree_a.to_string_lossy().into_owned();
        }
        inner.sessions[index].engram.work_binding = Some(binding);
        inner.sessions[index].engram.unadmitted_active_turn = Some(other_trace);
        inner.sessions[index].active_turn_generation = 1;
        inner.sessions[index].runtime = SessionRuntime::Acp(AcpRuntimeHandle {
            runtime_id: "opencode-bound-ambig-prog-rt".to_owned(),
            agent: AcpAgent::OpenCode,
            input_tx: input_tx.clone(),
            #[cfg(windows)]
            process_tree: None,
            process: _parked.process.clone(),
            turn_lifecycle: Arc::new((Mutex::new(false), Condvar::new())),
        });
    }

    // 1. Start call in A, evict its raw worktree slot while bound key stays in
    //    `running_command_keys`, then send a contradictory statusless update in
    //    B which transitions the retained start from `WorktreeEvicted` to `Ambiguous`.
    send_acp(
        json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "oc-ambig-prog",
            "kind": "execute",
            "title": "Run command",
            "status": "pending",
            "rawInput": {
                "command": "touch ambig-prog-orig.txt",
                "cwd": worktree_a.to_string_lossy(),
            },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
    seed_running_worktrees_for_eviction(
        &turn_a.state,
        &other,
        &["oc-ambig-prog"],
        "oc-ambig-prog-pad",
    );
    send_acp(
        json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "oc-ambig-prog-trigger",
            "kind": "execute",
            "title": "Run command",
            "status": "pending",
            "rawInput": { "command": "git status" },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
    send_acp(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "oc-ambig-prog",
            "kind": "execute",
            "rawInput": {
                "command": "touch ambig-prog-contradict.txt",
                "cwd": worktree_b.to_string_lossy(),
            },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );

    // 2. Open peer carried gate on writer's session root A (`turn_a`) AND an
    //    independent peer carried gate on B (`peer_b`).
    ordinary_launch_gate(&turn_a, &worktree_a, false);
    {
        let mut inner = turn_a.state.inner.lock().unwrap();
        let peer_a_index = inner.find_session_index(&turn_a.session_id).unwrap();
        let mut gate_b = inner.sessions[peer_a_index].engram.carried_checks[0].clone();
        gate_b.check.target.root = PathBuf::from(engram_worktree_root(&worktree_b));
        let peer_b_index = inner.find_session_index(&peer_b).unwrap();
        inner.sessions[peer_b_index]
            .engram
            .carried_checks
            .push(gate_b);
    }

    // 3. Deliver a status-bearing `cwd`-only `in_progress` update in B between
    //    the contradiction and the terminal. It must NOT restore a raw slot for
    //    `oc-ambig-prog`, while still fencing `peer_b` in B independently.
    send_acp(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "oc-ambig-prog",
            "kind": "execute",
            "status": "in_progress",
            "rawInput": {
                "cwd": worktree_b.to_string_lossy(),
            },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
    {
        let inner = turn_a.state.inner.lock().unwrap();
        let other_index = inner.find_session_index(&other).unwrap();
        assert!(
            !inner.sessions[other_index]
                .engram
                .running_command_worktrees
                .iter()
                .any(|(key, _)| key == "oc-ambig-prog"),
            "cwd-only in_progress after WorktreeEvicted -> Ambiguous must not restore raw worktree slot"
        );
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
    send_acp(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "oc-ambig-prog",
            "kind": "execute",
            "status": "completed",
            "rawInput": {
                "cwd": worktree_b.to_string_lossy(),
            },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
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
    let (project_id, binding, trace_template) = turn_a.record(|record| {
        (
            record.session.project_id.clone().unwrap(),
            record.engram.work_binding.clone().unwrap(),
            record.engram.unadmitted_active_turn.clone().unwrap(),
        )
    });
    let worktree_b = turn_a.root.join(".worktrees").join("wt-b-gem-cwd");
    let worktree_c = turn_a.root.join(".worktrees").join("wt-c-gem-cwd");
    for wt in [&worktree_b, &worktree_c] {
        fs::create_dir_all(wt).unwrap();
        let name = wt.file_name().unwrap().to_string_lossy();
        fs::write(
            wt.join(".git"),
            format!("gitdir: ../.git/worktrees/{name}\n"),
        )
        .unwrap();
    }
    let other = create_test_project_session(&turn_a.state, Agent::Gemini, &project_id, &worktree_a);
    let peer_c = create_test_project_session(&turn_a.state, Agent::Codex, &project_id, &worktree_c);
    let runtime_token = RuntimeToken::Acp("gemini-bound-cwd-rt".to_owned());
    let runtime_state = Arc::new(Mutex::new(AcpRuntimeState {
        observation_turn_generation: Some(1),
        gemini_prompt_active: true,
        current_session_id: Some("gem-bound-cwd-conv".to_owned()),
        ..AcpRuntimeState::default()
    }));
    let (input_tx, _input_rx) = mpsc::channel();
    let _parked = phase_sync::ParkedProcess::spawn();
    let mut acp_turn_state = AcpTurnState::default();
    let mut recorder = SessionRecorder::new(turn_a.state.clone(), other.clone());
    let send_gem =
        |update: Value, acp_turn_state: &mut AcpTurnState, recorder: &mut SessionRecorder| {
            handle_acp_notification(
                "session/update",
                &json!({ "params": { "sessionId": "gem-bound-cwd-conv", "update": update } }),
                &turn_a.state,
                &other,
                &runtime_token,
                &runtime_state,
                &input_tx,
                acp_turn_state,
                recorder,
                AcpAgent::Gemini,
            )
            .unwrap();
        };
    {
        let mut inner = turn_a.state.inner.lock().unwrap();
        let index = inner.find_session_index(&other).unwrap();
        let mut other_trace = trace_template;
        other_trace.generation = 1;
        other_trace.host_turn_ref = "bound-gemini-cwd-turn".to_owned();
        if let Some(root) = other_trace
            .opening_root
            .as_mut()
            .and_then(|opening| opening.source_root.as_mut())
        {
            root.root = worktree_a.to_string_lossy().into_owned();
        }
        inner.sessions[index].engram.work_binding = Some(binding);
        inner.sessions[index].engram.unadmitted_active_turn = Some(other_trace);
        inner.sessions[index].active_turn_generation = 1;
        inner.sessions[index].runtime = SessionRuntime::Acp(AcpRuntimeHandle {
            runtime_id: "gemini-bound-cwd-rt".to_owned(),
            agent: AcpAgent::Gemini,
            input_tx: input_tx.clone(),
            #[cfg(windows)]
            process_tree: None,
            process: _parked.process.clone(),
            turn_lifecycle: Arc::new((Mutex::new(false), Condvar::new())),
        });
    }

    // 1. Start two bound Gemini calls in B and evict their raw worktree slots
    //    while their bound keys remain in `running_command_keys`:
    //    - `gem-cwd-term`: will receive a conflicting `cwd`-only terminal in C.
    //    - `gem-cwd-start`: will receive a conflicting `in_progress` in C then terminal.
    for id in ["gem-cwd-term", "gem-cwd-start"] {
        send_gem(
            json!({
                "sessionUpdate": "tool_call",
                "toolCallId": id,
                "kind": "execute",
                "status": "in_progress",
                "title": "touch gem-orig.txt",
                "rawInput": {
                    "command": "touch gem-orig.txt",
                    "cwd": worktree_b.to_string_lossy(),
                },
            }),
            &mut acp_turn_state,
            &mut recorder,
        );
    }
    seed_running_worktrees_for_eviction(
        &turn_a.state,
        &other,
        &["gem-cwd-term", "gem-cwd-start"],
        "gem-cwd-pad",
    );
    for idx in 0..2 {
        send_gem(
            json!({
                "sessionUpdate": "tool_call",
                "toolCallId": format!("gem-cwd-trigger-{idx}"),
                "kind": "execute",
                "status": "in_progress",
                "title": "git status",
                "rawInput": { "command": "git status" },
            }),
            &mut acp_turn_state,
            &mut recorder,
        );
    }

    // 2. Open peer carried gate on writer's session root A (`turn_a`) AND an
    //    independent peer carried gate on C (`peer_c`).
    ordinary_launch_gate(&turn_a, &worktree_a, false);
    {
        let mut inner = turn_a.state.inner.lock().unwrap();
        let peer_a_index = inner.find_session_index(&turn_a.session_id).unwrap();
        let mut gate_c = inner.sessions[peer_a_index].engram.carried_checks[0].clone();
        gate_c.check.target.root = PathBuf::from(engram_worktree_root(&worktree_c));
        let peer_c_index = inner.find_session_index(&peer_c).unwrap();
        inner.sessions[peer_c_index]
            .engram
            .carried_checks
            .push(gate_c);
    }

    // 3. Deliver a `cwd`-only terminal for `gem-cwd-term` naming C: Gemini
    //    detects the cwd contradiction (`call.conflicted = true`) BEFORE
    //    `command_described_with_flush`. Description must NOT reinstate the raw
    //    slot or overwrite remembered cwd, must independently fence `peer_c` in
    //    C, and END must fence `turn_a` in A via `UnreportedCommand`.
    send_gem(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "gem-cwd-term",
            "kind": "execute",
            "status": "completed",
            "rawInput": {
                "cwd": worktree_c.to_string_lossy(),
            },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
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
                Some(&runtime_token),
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
                    Some(&runtime_token),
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
        let peer_a_index = inner.find_session_index(&turn_a.session_id).unwrap();
        let mut gate_c = inner.sessions[peer_a_index].engram.carried_checks[0].clone();
        gate_c.check.target.root = PathBuf::from(engram_worktree_root(&worktree_c));
        let peer_c_index = inner.find_session_index(&peer_c).unwrap();
        inner.sessions[peer_c_index].engram.carried_checks.clear();
        inner.sessions[peer_c_index]
            .engram
            .carried_checks
            .push(gate_c);
    }
    send_gem(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "gem-cwd-start",
            "kind": "execute",
            "status": "in_progress",
            "rawInput": {
                "cwd": worktree_c.to_string_lossy(),
            },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
    {
        let inner = turn_a.state.inner.lock().unwrap();
        let other_index = inner.find_session_index(&other).unwrap();
        assert!(
            !inner.sessions[other_index]
                .engram
                .running_command_worktrees
                .iter()
                .any(|(key, _)| key == "gem-cwd-start"),
            "conflicting Gemini in_progress must not reinstate raw worktree slot"
        );
        let peer_c_index = inner.find_session_index(&peer_c).unwrap();
        assert!(
            inner.sessions[peer_c_index].engram.carried_checks[0]
                .fence
                .is_some(),
            "conflicting Gemini in_progress in C must still fence peer gate in C independently"
        );
    }
    send_gem(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "gem-cwd-start",
            "kind": "execute",
            "status": "completed",
            "rawInput": {
                "cwd": worktree_c.to_string_lossy(),
            },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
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
    let (project_id, binding, trace_template) = turn_a.record(|record| {
        (
            record.session.project_id.clone().unwrap(),
            record.engram.work_binding.clone().unwrap(),
            record.engram.unadmitted_active_turn.clone().unwrap(),
        )
    });
    let worktree_b = turn_a.root.join(".worktrees").join("wt-b-kimi-first");
    fs::create_dir_all(&worktree_b).unwrap();
    fs::write(
        worktree_b.join(".git"),
        "gitdir: ../.git/worktrees/wt-b-kimi-first\n",
    )
    .unwrap();
    let other = create_test_project_session(&turn_a.state, Agent::Kimi, &project_id, &worktree_a);
    let runtime_token = RuntimeToken::Acp("kimi-bound-first-rt".to_owned());
    let runtime_state = Arc::new(Mutex::new(AcpRuntimeState {
        observation_turn_generation: Some(1),
        current_session_id: Some("kimi-bound-first-conv".to_owned()),
        ..AcpRuntimeState::default()
    }));
    let (input_tx, _input_rx) = mpsc::channel();
    let _parked = phase_sync::ParkedProcess::spawn();
    let mut acp_turn_state = AcpTurnState::default();
    let mut recorder = SessionRecorder::new(turn_a.state.clone(), other.clone());
    let send_kimi =
        |update: Value, acp_turn_state: &mut AcpTurnState, recorder: &mut SessionRecorder| {
            handle_acp_notification(
                "session/update",
                &json!({ "params": { "sessionId": "kimi-bound-first-conv", "update": update } }),
                &turn_a.state,
                &other,
                &runtime_token,
                &runtime_state,
                &input_tx,
                acp_turn_state,
                recorder,
                AcpAgent::Kimi,
            )
            .unwrap();
        };
    {
        let mut inner = turn_a.state.inner.lock().unwrap();
        let index = inner.find_session_index(&other).unwrap();
        let mut other_trace = trace_template;
        other_trace.generation = 1;
        other_trace.host_turn_ref = "bound-kimi-first-turn".to_owned();
        if let Some(root) = other_trace
            .opening_root
            .as_mut()
            .and_then(|opening| opening.source_root.as_mut())
        {
            root.root = worktree_a.to_string_lossy().into_owned();
        }
        inner.sessions[index].engram.work_binding = Some(binding);
        inner.sessions[index].engram.unadmitted_active_turn = Some(other_trace);
        inner.sessions[index].active_turn_generation = 1;
        inner.sessions[index].runtime = SessionRuntime::Acp(AcpRuntimeHandle {
            runtime_id: "kimi-bound-first-rt".to_owned(),
            agent: AcpAgent::Kimi,
            input_tx: input_tx.clone(),
            #[cfg(windows)]
            process_tree: None,
            process: _parked.process.clone(),
            turn_lifecycle: Arc::new((Mutex::new(false), Condvar::new())),
        });
    }

    // 1. Open peer carried gate on writer root A.
    ordinary_launch_gate(&turn_a, &worktree_a, false);

    // 2. Kimi pending placeholder -> first runnable dispatch with rawInput in B
    //    must be admitted exactly once (live worktree slot + running key) and
    //    complete with Presence without fencing A.
    send_kimi(
        json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "kimi-first-1",
            "title": "Bash",
            "kind": "execute",
            "status": "pending",
            "content": [{"type": "content", "content": {"type": "text", "text": ""}}],
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
    send_kimi(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "kimi-first-1",
            "title": "Running: echo ok",
            "kind": "execute",
            "status": "in_progress",
            "rawInput": {
                "command": "echo ok",
                "cwd": worktree_b.to_string_lossy(),
            },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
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
    send_kimi(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "kimi-first-1",
            "kind": "execute",
            "status": "completed",
            "rawOutput": "ok\n",
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
    turn_a.record(|record| {
        assert_eq!(
            record.engram.carried_checks[0].fence, None,
            "completed Kimi command in B after genuine first dispatch must not fence peer gate in A"
        );
    });

    // 3. An unannounced Kimi `tool_call_update` with NO prior `tool_call` pending
    //    placeholder must be refused and never enter `running_command_worktrees`.
    send_kimi(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "kimi-unannounced",
            "title": "Running: echo ghost",
            "kind": "execute",
            "status": "in_progress",
            "rawInput": {
                "command": "echo ghost",
                "cwd": worktree_b.to_string_lossy(),
            },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
    {
        let inner = turn_a.state.inner.lock().unwrap();
        let index = inner.find_session_index(&other).unwrap();
        assert!(
            !inner.sessions[index]
                .engram
                .running_command_worktrees
                .iter()
                .any(|(key, _)| key == "kimi-unannounced"),
            "unannounced Kimi tool_call_update without prior pending placeholder must be refused"
        );
    }

    // 4. A second Kimi call whose placeholder was consumed once, then evicted,
    //    must still refuse a contradictory follow-up `tool_call_update` and
    //    fence A via `UnreportedCommand` at terminal.
    send_kimi(
        json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "kimi-evicted-2",
            "title": "Bash",
            "kind": "execute",
            "status": "pending",
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
    send_kimi(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "kimi-evicted-2",
            "kind": "execute",
            "status": "in_progress",
            "rawInput": {
                "command": "echo original",
                "cwd": worktree_b.to_string_lossy(),
            },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
    seed_running_worktrees_for_eviction(&turn_a.state, &other, &["kimi-evicted-2"], "kimi-pad");
    send_kimi(
        json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "kimi-trigger-evict",
            "kind": "execute",
            "status": "in_progress",
            "rawInput": {
                "command": "git status",
                "cwd": worktree_b.to_string_lossy(),
            },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
    send_kimi(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "kimi-evicted-2",
            "kind": "execute",
            "status": "in_progress",
            "rawInput": {
                "command": "echo contradictory",
                "cwd": worktree_b.to_string_lossy(),
            },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
    {
        let inner = turn_a.state.inner.lock().unwrap();
        let index = inner.find_session_index(&other).unwrap();
        assert!(
            !inner.sessions[index]
                .engram
                .running_command_worktrees
                .iter()
                .any(|(key, _)| key == "kimi-evicted-2"),
            "contradictory post-eviction Kimi progress must be refused"
        );
    }
    send_kimi(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "kimi-evicted-2",
            "kind": "execute",
            "status": "completed",
            "rawOutput": "done\n",
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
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
    let (project_id, binding, trace_template) = turn_a.record(|record| {
        (
            record.session.project_id.clone().unwrap(),
            record.engram.work_binding.clone().unwrap(),
            record.engram.unadmitted_active_turn.clone().unwrap(),
        )
    });
    let worktree_b = turn_a.root.join(".worktrees").join("wt-b-gem-live");
    let worktree_c = turn_a.root.join(".worktrees").join("wt-c-gem-live");
    for wt in [&worktree_b, &worktree_c] {
        fs::create_dir_all(wt).unwrap();
        let name = wt.file_name().unwrap().to_string_lossy();
        fs::write(
            wt.join(".git"),
            format!("gitdir: ../.git/worktrees/{name}\n"),
        )
        .unwrap();
    }
    let other = create_test_project_session(&turn_a.state, Agent::Gemini, &project_id, &worktree_a);
    let peer_c = create_test_project_session(&turn_a.state, Agent::Codex, &project_id, &worktree_c);
    let runtime_token = RuntimeToken::Acp("gemini-live-conflict-rt".to_owned());
    let runtime_state = Arc::new(Mutex::new(AcpRuntimeState {
        observation_turn_generation: Some(1),
        gemini_prompt_active: true,
        current_session_id: Some("gem-live-conflict-conv".to_owned()),
        ..AcpRuntimeState::default()
    }));
    let (input_tx, _input_rx) = mpsc::channel();
    let _parked = phase_sync::ParkedProcess::spawn();
    let mut acp_turn_state = AcpTurnState::default();
    let mut recorder = SessionRecorder::new(turn_a.state.clone(), other.clone());
    let send_gem =
        |update: Value, acp_turn_state: &mut AcpTurnState, recorder: &mut SessionRecorder| {
            handle_acp_notification(
                "session/update",
                &json!({ "params": { "sessionId": "gem-live-conflict-conv", "update": update } }),
                &turn_a.state,
                &other,
                &runtime_token,
                &runtime_state,
                &input_tx,
                acp_turn_state,
                recorder,
                AcpAgent::Gemini,
            )
            .unwrap();
        };
    {
        let mut inner = turn_a.state.inner.lock().unwrap();
        let index = inner.find_session_index(&other).unwrap();
        let mut other_trace = trace_template;
        other_trace.generation = 1;
        other_trace.host_turn_ref = "bound-gemini-live-conflict-turn".to_owned();
        if let Some(root) = other_trace
            .opening_root
            .as_mut()
            .and_then(|opening| opening.source_root.as_mut())
        {
            root.root = worktree_a.to_string_lossy().into_owned();
        }
        inner.sessions[index].engram.work_binding = Some(binding);
        inner.sessions[index].engram.unadmitted_active_turn = Some(other_trace);
        inner.sessions[index].active_turn_generation = 1;
        inner.sessions[index].runtime = SessionRuntime::Acp(AcpRuntimeHandle {
            runtime_id: "gemini-live-conflict-rt".to_owned(),
            agent: AcpAgent::Gemini,
            input_tx: input_tx.clone(),
            #[cfg(windows)]
            process_tree: None,
            process: _parked.process.clone(),
            turn_lifecycle: Arc::new((Mutex::new(false), Condvar::new())),
        });
    }

    // 1. Open peer carried gates on A (`turn_a`) and C (`peer_c`).
    ordinary_launch_gate(&turn_a, &worktree_a, false);
    {
        let mut inner = turn_a.state.inner.lock().unwrap();
        let peer_a_index = inner.find_session_index(&turn_a.session_id).unwrap();
        let mut gate_c = inner.sessions[peer_a_index].engram.carried_checks[0].clone();
        gate_c.check.target.root = PathBuf::from(engram_worktree_root(&worktree_c));
        let peer_c_index = inner.find_session_index(&peer_c).unwrap();
        inner.sessions[peer_c_index]
            .engram
            .carried_checks
            .push(gate_c);
    }

    // 2. Non-conflicted live Gemini call in B completes cleanly with Presence
    //    (must NOT fence A or C).
    send_gem(
        json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "gem-clean-live",
            "kind": "execute",
            "status": "in_progress",
            "rawInput": {
                "command": "touch gem-clean.txt",
                "cwd": worktree_b.to_string_lossy(),
            },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
    send_gem(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "gem-clean-live",
            "kind": "execute",
            "status": "completed",
            "rawOutput": { "exit_code": 0, "output": "ok" },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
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
    send_gem(
        json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "gem-live-conflicted",
            "kind": "execute",
            "status": "in_progress",
            "rawInput": {
                "command": "touch gem-b.txt",
                "cwd": worktree_b.to_string_lossy(),
            },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
    send_gem(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "gem-live-conflicted",
            "kind": "execute",
            "status": "in_progress",
            "rawInput": {
                "command": "touch gem-c.txt",
                "cwd": worktree_c.to_string_lossy(),
            },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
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
                Some(&runtime_token),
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
    send_gem(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "gem-live-conflicted",
            "kind": "execute",
            "status": "completed",
            "rawInput": {
                "cwd": worktree_c.to_string_lossy(),
            },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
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
                Some(&runtime_token),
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
    send_gem(
        json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "gem-live-term-conflict",
            "kind": "execute",
            "status": "in_progress",
            "rawInput": {
                "command": "touch gem-b2.txt",
                "cwd": worktree_b.to_string_lossy(),
            },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
    send_gem(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "gem-live-term-conflict",
            "kind": "execute",
            "status": "completed",
            "rawInput": {
                "cwd": worktree_c.to_string_lossy(),
            },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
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
                Some(&runtime_token),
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
    let worktree_b = turn_a.root.join(".worktrees").join("wt-b-oc-ambig");
    fs::create_dir_all(&worktree_b).unwrap();
    fs::write(
        worktree_b.join(".git"),
        "gitdir: ../.git/worktrees/wt-b-oc-ambig\n",
    )
    .unwrap();
    let other =
        create_test_project_session(&turn_a.state, Agent::OpenCode, &project_id, &worktree_a);
    let peer_b = create_test_project_session(&turn_a.state, Agent::Codex, &project_id, &worktree_b);
    let runtime_token = RuntimeToken::Acp("opencode-unbound-ambig-rt".to_owned());
    let runtime_state = Arc::new(Mutex::new(AcpRuntimeState {
        observation_turn_generation: Some(1),
        current_session_id: Some("oc-unbound-ambig-conv".to_owned()),
        ..AcpRuntimeState::default()
    }));
    let (input_tx, _input_rx) = mpsc::channel();
    let _parked = phase_sync::ParkedProcess::spawn();
    let mut acp_turn_state = AcpTurnState::default();
    let mut recorder = SessionRecorder::new(turn_a.state.clone(), other.clone());
    let send_oc =
        |update: Value, acp_turn_state: &mut AcpTurnState, recorder: &mut SessionRecorder| {
            handle_acp_notification(
                "session/update",
                &json!({ "params": { "sessionId": "oc-unbound-ambig-conv", "update": update } }),
                &turn_a.state,
                &other,
                &runtime_token,
                &runtime_state,
                &input_tx,
                acp_turn_state,
                recorder,
                AcpAgent::OpenCode,
            )
            .unwrap();
        };
    {
        let mut inner = turn_a.state.inner.lock().unwrap();
        let index = inner.find_session_index(&other).unwrap();
        inner.sessions[index].active_turn_generation = 1;
        inner.sessions[index].runtime = SessionRuntime::Acp(AcpRuntimeHandle {
            runtime_id: "opencode-unbound-ambig-rt".to_owned(),
            agent: AcpAgent::OpenCode,
            input_tx: input_tx.clone(),
            #[cfg(windows)]
            process_tree: None,
            process: _parked.process.clone(),
            turn_lifecycle: Arc::new((Mutex::new(false), Condvar::new())),
        });
    }

    // 1. Start unbound OpenCode call in A, evict its slot, and make it Ambiguous.
    send_oc(
        json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "oc-unbound-ambig-1",
            "kind": "execute",
            "status": "in_progress",
            "rawInput": { "command": "echo orig" },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
    seed_running_worktrees_for_eviction(
        &turn_a.state,
        &other,
        &["oc-unbound-ambig-1"],
        "oc-ambig-pad",
    );
    send_oc(
        json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "oc-ambig-trigger",
            "kind": "execute",
            "status": "in_progress",
            "rawInput": { "command": "git status" },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
    send_oc(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "oc-unbound-ambig-1",
            "kind": "execute",
            "status": "in_progress",
            "rawInput": { "command": "echo contradictory" },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
    {
        let inner = turn_a.state.inner.lock().unwrap();
        assert!(
            !inner.engram_reported_command_starts.has_unsettled_entry(
                &other,
                Agent::OpenCode,
                Some(&runtime_token),
                "oc-unbound-ambig-1",
            ),
            "entry must be Ambiguous (not unsettled) before terminal"
        );
    }

    // 2. Open peer carried gates on A (`turn_a`) and B (`peer_b`).
    ordinary_launch_gate(&turn_a, &worktree_a, false);
    {
        let mut inner = turn_a.state.inner.lock().unwrap();
        let peer_a_index = inner.find_session_index(&turn_a.session_id).unwrap();
        let mut gate_b = inner.sessions[peer_a_index].engram.carried_checks[0].clone();
        gate_b.check.target.root = PathBuf::from(engram_worktree_root(&worktree_b));
        let peer_b_index = inner.find_session_index(&peer_b).unwrap();
        inner.sessions[peer_b_index]
            .engram
            .carried_checks
            .push(gate_b);
    }

    // 3. Deliver terminal with explicit `cwd: B` for the unbound Ambiguous key.
    //    Must fence BOTH peer B (explicit cwd) AND peer A (`UnreportedCommand`).
    send_oc(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "oc-unbound-ambig-1",
            "kind": "execute",
            "status": "completed",
            "rawInput": {
                "command": "touch out.txt",
                "cwd": worktree_b.to_string_lossy(),
            },
        }),
        &mut acp_turn_state,
        &mut recorder,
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
        let other_index = inner.find_session_index(&other).unwrap();
        assert!(
            !inner.sessions[other_index]
                .engram
                .running_command_worktrees
                .iter()
                .any(|(key, _)| key == "oc-unbound-ambig-1"),
            "unbound Ambiguous terminal must never restore a live worktree slot"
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
fn refused_ambiguous_acp_test_command_never_creates_enriches_or_passes_test_run_observation() {
    let (turn_a, worktree_a) = ordinary_carried_turn("reported-start-tr-refused-a");
    let project_id = turn_a.record(|record| record.session.project_id.clone().unwrap());
    let other =
        create_test_project_session(&turn_a.state, Agent::OpenCode, &project_id, &worktree_a);
    let runtime_token = RuntimeToken::Acp("opencode-tr-refused-rt".to_owned());
    let runtime_state = Arc::new(Mutex::new(AcpRuntimeState {
        observation_turn_generation: Some(1),
        current_session_id: Some("oc-tr-refused-conv".to_owned()),
        ..AcpRuntimeState::default()
    }));
    let (input_tx, _input_rx) = mpsc::channel();
    let _parked = phase_sync::ParkedProcess::spawn();
    let mut acp_turn_state = AcpTurnState::default();
    let mut recorder = SessionRecorder::new(turn_a.state.clone(), other.clone());
    let send_oc =
        |update: Value, acp_turn_state: &mut AcpTurnState, recorder: &mut SessionRecorder| {
            handle_acp_notification(
                "session/update",
                &json!({ "params": { "sessionId": "oc-tr-refused-conv", "update": update } }),
                &turn_a.state,
                &other,
                &runtime_token,
                &runtime_state,
                &input_tx,
                acp_turn_state,
                recorder,
                AcpAgent::OpenCode,
            )
            .unwrap();
        };
    {
        let mut inner = turn_a.state.inner.lock().unwrap();
        let index = inner.find_session_index(&other).unwrap();
        inner.sessions[index].active_turn_generation = 1;
        inner.sessions[index].runtime = SessionRuntime::Acp(AcpRuntimeHandle {
            runtime_id: "opencode-tr-refused-rt".to_owned(),
            agent: AcpAgent::OpenCode,
            input_tx: input_tx.clone(),
            #[cfg(windows)]
            process_tree: None,
            process: _parked.process.clone(),
            turn_lifecycle: Arc::new((Mutex::new(false), Condvar::new())),
        });
    }

    // Case 1: Non-test start -> slot eviction -> Ambiguous -> refused in_progress
    // carrying a recognized foreground test + completed exit 0 must create ZERO
    // Test Runs observations.
    send_oc(
        json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "oc-tr-1",
            "kind": "execute",
            "status": "in_progress",
            "rawInput": { "command": "echo harmless" },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
    seed_running_worktrees_for_eviction(&turn_a.state, &other, &["oc-tr-1"], "oc-tr-pad1");
    send_oc(
        json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "oc-tr-evict1",
            "kind": "execute",
            "status": "in_progress",
            "rawInput": { "command": "git status" },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
    send_oc(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "oc-tr-1",
            "kind": "execute",
            "status": "in_progress",
            "rawInput": { "command": "cargo test --lib" },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
    send_oc(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "oc-tr-1",
            "kind": "execute",
            "status": "completed",
            "rawInput": { "command": "cargo test --lib" },
            "rawOutput": { "exitCode": 0, "output": "test result: ok. 1 passed; 0 failed" },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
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
    send_oc(
        json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "oc-tr-2",
            "kind": "execute",
            "status": "pending",
            "title": "shell",
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
    seed_running_worktrees_for_eviction(&turn_a.state, &other, &["oc-tr-2"], "oc-tr-pad2");
    send_oc(
        json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "oc-tr-evict2",
            "kind": "execute",
            "status": "in_progress",
            "rawInput": { "command": "git status" },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
    // Duplicate `tool_call` (create) on evicted `oc-tr-2` is refused and marks it Ambiguous.
    send_oc(
        json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "oc-tr-2",
            "kind": "execute",
            "status": "in_progress",
            "rawInput": { "command": "cargo test --lib" },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
    send_oc(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "oc-tr-2",
            "kind": "execute",
            "status": "completed",
            "rawInput": { "command": "cargo test --lib" },
            "rawOutput": { "exitCode": 0, "output": "test result: ok. 1 passed; 0 failed" },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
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
    send_oc(
        json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "oc-tr-3",
            "kind": "execute",
            "status": "in_progress",
            "rawInput": { "command": "cargo test --lib" },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
    seed_running_worktrees_for_eviction(&turn_a.state, &other, &["oc-tr-3"], "oc-tr-pad3");
    send_oc(
        json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "oc-tr-evict3",
            "kind": "execute",
            "status": "in_progress",
            "rawInput": { "command": "git status" },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
    send_oc(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "oc-tr-3",
            "kind": "execute",
            "status": "in_progress",
            "rawInput": { "command": "echo contradictory" },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
    send_oc(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "oc-tr-3",
            "kind": "execute",
            "status": "completed",
            "rawInput": { "command": "cargo test --lib" },
            "rawOutput": { "exitCode": 0, "output": "test result: ok. 1 passed; 0 failed" },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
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
    send_oc(
        json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "oc-tr-4",
            "kind": "execute",
            "status": "in_progress",
            "rawInput": { "command": "echo before-interleave" },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
    {
        let state_for_hook = turn_a.state.clone();
        let other_for_hook = other.clone();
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
    send_oc(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "oc-tr-4",
            "kind": "execute",
            "status": "in_progress",
            "rawInput": { "command": "cargo test --lib" },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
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
    send_oc(
        json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "oc-tr-5",
            "kind": "execute",
            "status": "in_progress",
            "rawInput": { "command": "echo live-original" },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
    send_oc(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "oc-tr-5",
            "kind": "execute",
            "status": "in_progress",
            "rawInput": { "command": "cargo test --lib" },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
    send_oc(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "oc-tr-5",
            "kind": "execute",
            "status": "completed",
            "rawInput": { "command": "cargo test --lib" },
            "rawOutput": { "exitCode": 0, "output": "test result: ok. 1 passed; 0 failed" },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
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
fn kimi_prompt_reply_clears_pending_placeholder_before_late_update_and_allows_next_prompt() {
    let (turn_a, worktree_a) = ordinary_carried_turn("reported-start-kimi-prompt-reply-a");
    let project_id = turn_a.record(|record| record.session.project_id.clone().unwrap());
    let worktree_b = turn_a.root.join(".worktrees").join("wt-b-kimi-reply");
    fs::create_dir_all(&worktree_b).unwrap();
    fs::write(
        worktree_b.join(".git"),
        "gitdir: ../.git/worktrees/wt-b-kimi-reply\n",
    )
    .unwrap();
    let other = create_test_project_session(&turn_a.state, Agent::Kimi, &project_id, &worktree_a);
    let runtime_token = RuntimeToken::Acp("kimi-prompt-reply-rt".to_owned());
    let runtime_state = Arc::new(Mutex::new(AcpRuntimeState {
        observation_turn_generation: Some(1),
        current_session_id: Some("kimi-prompt-reply-conv".to_owned()),
        ..AcpRuntimeState::default()
    }));
    let pending: AcpPendingRequestMap = Arc::new(Mutex::new(HashMap::new()));
    let (input_tx, _input_rx) = mpsc::channel();
    let _parked = phase_sync::ParkedProcess::spawn();
    let mut acp_turn_state = AcpTurnState::default();
    let mut recorder = SessionRecorder::new(turn_a.state.clone(), other.clone());
    let deliver =
        |frame: Value, acp_turn_state: &mut AcpTurnState, recorder: &mut SessionRecorder| {
            handle_acp_message(
                &frame,
                &turn_a.state,
                &other,
                &runtime_token,
                &pending,
                &runtime_state,
                &input_tx,
                acp_turn_state,
                recorder,
                AcpAgent::Kimi,
            )
            .unwrap();
        };
    {
        let mut inner = turn_a.state.inner.lock().unwrap();
        let index = inner.find_session_index(&other).unwrap();
        inner.sessions[index].active_turn_generation = 1;
        inner.sessions[index].runtime = SessionRuntime::Acp(AcpRuntimeHandle {
            runtime_id: "kimi-prompt-reply-rt".to_owned(),
            agent: AcpAgent::Kimi,
            input_tx: input_tx.clone(),
            #[cfg(windows)]
            process_tree: None,
            process: _parked.process.clone(),
            turn_lifecycle: Arc::new((Mutex::new(false), Condvar::new())),
        });
    }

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
            &mut acp_turn_state,
            &mut recorder,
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
        deliver(reply, &mut acp_turn_state, &mut recorder);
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
            &mut acp_turn_state,
            &mut recorder,
        );
        let inner = turn_a.state.inner.lock().unwrap();
        let index = inner.find_session_index(&other).unwrap();
        assert!(
            !inner.sessions[index]
                .engram
                .running_command_worktrees
                .iter()
                .any(|(key, _)| key == call_id),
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
    runtime_state.lock().unwrap().observation_turn_generation = Some(2);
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
        &mut acp_turn_state,
        &mut recorder,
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
        &mut acp_turn_state,
        &mut recorder,
    );
    {
        let inner = turn_a.state.inner.lock().unwrap();
        let index = inner.find_session_index(&other).unwrap();
        assert!(
            inner.sessions[index]
                .engram
                .running_command_worktrees
                .iter()
                .any(|(key, _)| key == "kimi-next-prompt-1"),
            "distinct next Kimi prompt must still admit its genuine first dispatch"
        );
    }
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
        &mut acp_turn_state,
        &mut recorder,
    );
    turn_a.record(|record| {
        assert_eq!(
            record.engram.carried_checks[0].fence, None,
            "completed next-prompt Kimi call in B must keep Presence and leave A unfenced"
        );
    });
}

#[test]
fn refused_acp_start_still_marks_same_session_open_turn_check_overlapped() {
    let _placement = TestTempRootDirectoryScope::repository_local();
    let turn = EOCheckedTurn::start_named_for("reported-start-own-check-overlap", Agent::Kimi);
    let worktree_a = PathBuf::from(
        turn.record(|record| record.engram.observed_source_root().unwrap().root.clone()),
    );
    let runtime_token = RuntimeToken::Acp("kimi-own-overlap-rt".to_owned());
    let runtime_state = Arc::new(Mutex::new(AcpRuntimeState {
        observation_turn_generation: Some(1),
        current_session_id: Some("kimi-own-overlap-conv".to_owned()),
        ..AcpRuntimeState::default()
    }));
    let (input_tx, _input_rx) = mpsc::channel();
    let _parked = phase_sync::ParkedProcess::spawn();
    let mut acp_turn_state = AcpTurnState::default();
    let mut recorder = turn.recorder();
    let send_kimi =
        |update: Value, acp_turn_state: &mut AcpTurnState, recorder: &mut SessionRecorder| {
            handle_acp_notification(
                "session/update",
                &json!({ "params": { "sessionId": "kimi-own-overlap-conv", "update": update } }),
                &turn.state,
                &turn.session_id,
                &runtime_token,
                &runtime_state,
                &input_tx,
                acp_turn_state,
                recorder,
                AcpAgent::Kimi,
            )
            .unwrap();
        };
    {
        let mut inner = turn.state.inner.lock().unwrap();
        let index = inner.find_session_index(&turn.session_id).unwrap();
        inner.sessions[index].active_turn_generation = 1;
        inner.sessions[index].runtime = SessionRuntime::Acp(AcpRuntimeHandle {
            runtime_id: "kimi-own-overlap-rt".to_owned(),
            agent: AcpAgent::Kimi,
            input_tx: input_tx.clone(),
            #[cfg(windows)]
            process_tree: None,
            process: _parked.process.clone(),
            turn_lifecycle: Arc::new((Mutex::new(false), Condvar::new())),
        });
    }

    // 1. Start a genuine recognized test check in worktree A.
    send_kimi(
        json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "own-check-1",
            "title": "Bash",
            "kind": "execute",
            "status": "pending",
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
    send_kimi(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "own-check-1",
            "kind": "execute",
            "status": "in_progress",
            "rawInput": {
                "command": "cargo test --lib",
                "cwd": worktree_a.to_string_lossy(),
            },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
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
    send_kimi(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "refused-writer-1",
            "kind": "execute",
            "status": "in_progress",
            "rawInput": {
                "command": "touch dirty.txt",
                "cwd": worktree_a.to_string_lossy(),
            },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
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
fn conflicting_gemini_shell_move_preserves_original_pending_dir_for_later_cwdless_command() {
    let (turn_a, worktree_a) = ordinary_carried_turn("reported-start-gem-shell-move-a");
    let project_id = turn_a.record(|record| record.session.project_id.clone().unwrap());
    let worktree_b = turn_a.root.join(".worktrees").join("wt-b-gem-shell");
    let worktree_c = turn_a.root.join(".worktrees").join("wt-c-gem-shell");
    for wt in [&worktree_b, &worktree_c] {
        fs::create_dir_all(wt).unwrap();
        let name = wt.file_name().unwrap().to_string_lossy();
        fs::write(
            wt.join(".git"),
            format!("gitdir: ../.git/worktrees/{name}\n"),
        )
        .unwrap();
    }
    let other = create_test_project_session(&turn_a.state, Agent::Gemini, &project_id, &worktree_a);
    let peer_b = create_test_project_session(&turn_a.state, Agent::Codex, &project_id, &worktree_b);
    let peer_c = create_test_project_session(&turn_a.state, Agent::Codex, &project_id, &worktree_c);
    let runtime_token = RuntimeToken::Acp("gemini-shell-move-rt".to_owned());
    let runtime_state = Arc::new(Mutex::new(AcpRuntimeState {
        observation_turn_generation: Some(1),
        gemini_prompt_active: true,
        current_session_id: Some("gem-shell-move-conv".to_owned()),
        ..AcpRuntimeState::default()
    }));
    let (input_tx, _input_rx) = mpsc::channel();
    let _parked = phase_sync::ParkedProcess::spawn();
    let mut acp_turn_state = AcpTurnState::default();
    let mut recorder = SessionRecorder::new(turn_a.state.clone(), other.clone());
    let send_gem =
        |update: Value, acp_turn_state: &mut AcpTurnState, recorder: &mut SessionRecorder| {
            handle_acp_notification(
                "session/update",
                &json!({ "params": { "sessionId": "gem-shell-move-conv", "update": update } }),
                &turn_a.state,
                &other,
                &runtime_token,
                &runtime_state,
                &input_tx,
                acp_turn_state,
                recorder,
                AcpAgent::Gemini,
            )
            .unwrap();
        };
    {
        let mut inner = turn_a.state.inner.lock().unwrap();
        let index = inner.find_session_index(&other).unwrap();
        inner.sessions[index].active_turn_generation = 1;
        inner.sessions[index].runtime = SessionRuntime::Acp(AcpRuntimeHandle {
            runtime_id: "gemini-shell-move-rt".to_owned(),
            agent: AcpAgent::Gemini,
            input_tx: input_tx.clone(),
            #[cfg(windows)]
            process_tree: None,
            process: _parked.process.clone(),
            turn_lifecycle: Arc::new((Mutex::new(false), Condvar::new())),
        });
    }

    // 1. Start a cwd-less Gemini call moving shell to B, then deliver a
    //    conflicting same-ID progress moving shell to C, then conflicted END.
    send_gem(
        json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "gem-shell-1",
            "kind": "execute",
            "status": "in_progress",
            "rawInput": {
                "command": format!("cd \"{}\" && echo b", worktree_b.to_string_lossy()),
            },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
    send_gem(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "gem-shell-1",
            "kind": "execute",
            "status": "in_progress",
            "rawInput": {
                "command": format!("cd \"{}\" && echo c", worktree_c.to_string_lossy()),
            },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
    send_gem(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "gem-shell-1",
            "kind": "execute",
            "status": "completed",
            "rawOutput": { "exit_code": 0, "output": "ok" },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );

    // 2. Open fresh peer carried gates on B and C and run a subsequent
    //    cwd-less command; BOTH B and C must remain protected.
    ordinary_launch_gate(&turn_a, &worktree_a, false);
    {
        let mut inner = turn_a.state.inner.lock().unwrap();
        let peer_a_index = inner.find_session_index(&turn_a.session_id).unwrap();
        let template = inner.sessions[peer_a_index].engram.carried_checks[0].clone();
        let mut gate_b = template.clone();
        gate_b.check.target.root = PathBuf::from(engram_worktree_root(&worktree_b));
        let mut gate_c = template;
        gate_c.check.target.root = PathBuf::from(engram_worktree_root(&worktree_c));
        let peer_b_index = inner.find_session_index(&peer_b).unwrap();
        inner.sessions[peer_b_index]
            .engram
            .carried_checks
            .push(gate_b);
        let peer_c_index = inner.find_session_index(&peer_c).unwrap();
        inner.sessions[peer_c_index]
            .engram
            .carried_checks
            .push(gate_c);
    }
    send_gem(
        json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "gem-shell-after",
            "kind": "execute",
            "status": "in_progress",
            "rawInput": { "command": "touch probe.txt" },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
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

#[test]
fn ambiguous_acp_completion_never_reports_passed_in_ordinary_trace_or_active_check() {
    let (turn_a, worktree_a) = ordinary_carried_turn("reported-start-ambig-ordinary-a");
    let (project_id, binding, trace_template) = turn_a.record(|record| {
        (
            record.session.project_id.clone().unwrap(),
            record.engram.work_binding.clone().unwrap(),
            record.engram.unadmitted_active_turn.clone().unwrap(),
        )
    });
    let other =
        create_test_project_session(&turn_a.state, Agent::OpenCode, &project_id, &worktree_a);
    let runtime_token = RuntimeToken::Acp("opencode-ambig-ordinary-rt".to_owned());
    let runtime_state = Arc::new(Mutex::new(AcpRuntimeState {
        observation_turn_generation: Some(1),
        current_session_id: Some("oc-ambig-ordinary-conv".to_owned()),
        ..AcpRuntimeState::default()
    }));
    let (input_tx, _input_rx) = mpsc::channel();
    let _parked = phase_sync::ParkedProcess::spawn();
    let mut acp_turn_state = AcpTurnState::default();
    let mut recorder = SessionRecorder::new(turn_a.state.clone(), other.clone());
    let send_oc =
        |update: Value, acp_turn_state: &mut AcpTurnState, recorder: &mut SessionRecorder| {
            handle_acp_notification(
                "session/update",
                &json!({ "params": { "sessionId": "oc-ambig-ordinary-conv", "update": update } }),
                &turn_a.state,
                &other,
                &runtime_token,
                &runtime_state,
                &input_tx,
                acp_turn_state,
                recorder,
                AcpAgent::OpenCode,
            )
            .unwrap();
        };
    {
        let mut inner = turn_a.state.inner.lock().unwrap();
        let index = inner.find_session_index(&other).unwrap();
        let mut other_trace = trace_template;
        other_trace.generation = 1;
        other_trace.host_turn_ref = "bound-oc-ambig-ordinary-turn".to_owned();
        if let Some(root) = other_trace
            .opening_root
            .as_mut()
            .and_then(|opening| opening.source_root.as_mut())
        {
            root.root = worktree_a.to_string_lossy().into_owned();
        }
        inner.sessions[index].engram.work_binding = Some(binding);
        inner.sessions[index].engram.unadmitted_active_turn = Some(other_trace);
        inner.sessions[index].active_turn_generation = 1;
        inner.sessions[index].runtime = SessionRuntime::Acp(AcpRuntimeHandle {
            runtime_id: "opencode-ambig-ordinary-rt".to_owned(),
            agent: AcpAgent::OpenCode,
            input_tx: input_tx.clone(),
            #[cfg(windows)]
            process_tree: None,
            process: _parked.process.clone(),
            turn_lifecycle: Arc::new((Mutex::new(false), Condvar::new())),
        });
    }

    // 1. Start OpenCode `cargo test --lib`, evict its worktree slot, mark it
    //    Ambiguous via contradictory progress, then deliver exitCode 0 + passing stdout.
    send_oc(
        json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "oc-ambig-pass",
            "kind": "execute",
            "status": "in_progress",
            "rawInput": {
                "command": "cargo test --lib",
                "cwd": worktree_a.to_string_lossy(),
            },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
    seed_running_worktrees_for_eviction(
        &turn_a.state,
        &other,
        &["oc-ambig-pass"],
        "oc-ambig-pass-pad",
    );
    send_oc(
        json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "oc-ambig-pass-evict",
            "kind": "execute",
            "status": "in_progress",
            "rawInput": { "command": "git status" },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
    send_oc(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "oc-ambig-pass",
            "kind": "execute",
            "status": "in_progress",
            "rawInput": { "command": "echo contradictory" },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
    send_oc(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "oc-ambig-pass",
            "kind": "execute",
            "status": "completed",
            "rawInput": { "command": "cargo test --lib" },
            "rawOutput": {
                "exitCode": 0,
                "output": "running 1 test\ntest result: ok. 1 passed; 0 failed\n",
            },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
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
    send_oc(
        json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "oc-clean-pass",
            "kind": "execute",
            "status": "in_progress",
            "rawInput": {
                "command": "cargo test --lib",
                "cwd": worktree_a.to_string_lossy(),
            },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
    send_oc(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "oc-clean-pass",
            "kind": "execute",
            "status": "completed",
            "rawOutput": {
                "exitCode": 0,
                "output": "running 1 test\ntest result: ok. 1 passed; 0 failed\n",
            },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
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
    let runtime_token = RuntimeToken::Acp("opencode-launcher-plan-rt".to_owned());
    let runtime_state = Arc::new(Mutex::new(AcpRuntimeState {
        observation_turn_generation: Some(1),
        current_session_id: Some("oc-launcher-plan-conv".to_owned()),
        ..AcpRuntimeState::default()
    }));
    let (input_tx, _input_rx) = mpsc::channel();
    let _parked = phase_sync::ParkedProcess::spawn();
    let mut acp_turn_state = AcpTurnState::default();
    let mut recorder = turn.recorder();
    let send_oc =
        |update: Value, acp_turn_state: &mut AcpTurnState, recorder: &mut SessionRecorder| {
            handle_acp_notification(
                "session/update",
                &json!({ "params": { "sessionId": "oc-launcher-plan-conv", "update": update } }),
                &turn.state,
                &turn.session_id,
                &runtime_token,
                &runtime_state,
                &input_tx,
                acp_turn_state,
                recorder,
                AcpAgent::OpenCode,
            )
            .unwrap();
        };
    {
        let mut inner = turn.state.inner.lock().unwrap();
        let index = inner.find_session_index(&turn.session_id).unwrap();
        inner.sessions[index].active_turn_generation = 1;
        inner.sessions[index].runtime = SessionRuntime::Acp(AcpRuntimeHandle {
            runtime_id: "opencode-launcher-plan-rt".to_owned(),
            agent: AcpAgent::OpenCode,
            input_tx: input_tx.clone(),
            #[cfg(windows)]
            process_tree: None,
            process: _parked.process.clone(),
            turn_lifecycle: Arc::new((Mutex::new(false), Condvar::new())),
        });
    }

    const LAUNCH: &str = "node scripts/test-launcher.mjs focused --input commit --detach --notify coordinator -- cargo test --lib";
    const FOCUSED_ARGV: [&str; 3] = ["cargo", "test", "--lib"];

    // Register a detached plain worker in the same worktree while the pending
    // unclassified start is open, then settle it before the real launcher starts.
    let plain_run = format!("test-{}", Uuid::new_v4());
    let plain_dir = EngramHost::run_artifact_directory(&worktree_a)
        .unwrap()
        .join(&plain_run);
    fs::create_dir_all(&plain_dir).unwrap();
    let plain_started = test_run_timestamp();
    fs::write(
        plain_dir.join("request.json"),
        serde_json::to_vec(&json!({
            "runId": plain_run,
            "root": worktree_a,
            "owner": writer,
            "creatorPid": std::process::id(),
            "started": plain_started,
            "full": false,
            "detached": true,
            "stages": [{"name": "focused", "command": FOCUSED_ARGV[0], "args": &FOCUSED_ARGV[1..]}],
        }))
        .unwrap(),
    )
    .unwrap();
    let ack = turn
        .state
        .register_test_run(
            &writer,
            RegisterTestRunRequest {
                run_id: plain_run.clone(),
                run_directory: test_run_display_path(&plain_dir),
            },
        )
        .unwrap();
    assert!(ack.registered);

    // 1. Start an unclassified pending OpenCode call while the plain worker is
    //    active, settle the plain worker, evict the pending call's worktree slot,
    //    then send a refused duplicate `tool_call` (create) carrying `LAUNCH`
    //    AND a refused statusless `tool_call_update` carrying `LAUNCH`.
    send_oc(
        json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "oc-launch-pending",
            "kind": "execute",
            "status": "pending",
            "title": "shell",
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
    fs::write(
        plain_dir.join("results.json"),
        json!({
            "runId": plain_run,
            "state": "passed",
            "started": plain_started,
            "ended": test_run_timestamp(),
            "exitCode": 0,
            "stages": [{"name": "focused", "state": "passed", "code": 0, "cleanup": {"state": "reaped"}}],
        })
        .to_string(),
    )
    .unwrap();
    turn.state.refresh_test_runs_with(&|_, _| true, &|_, _| {});

    seed_running_worktrees_for_eviction(
        &turn.state,
        &turn.session_id,
        &["oc-launch-pending"],
        "oc-launch-pad",
    );
    send_oc(
        json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "oc-launch-evict",
            "kind": "execute",
            "status": "in_progress",
            "rawInput": { "command": "git status" },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
    send_oc(
        json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "oc-launch-pending",
            "kind": "execute",
            "status": "in_progress",
            "rawInput": { "command": LAUNCH },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
    send_oc(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "oc-launch-pending",
            "kind": "execute",
            "rawInput": { "command": LAUNCH },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );

    // 2. Now start a genuine launcher call AFTER the plain worker settled and
    //    POST its registration. If either refused frame polluted the earlier
    //    unclassified start's shared LauncherPlan, admission sees two possible
    //    matching launches (one overlapped by the earlier plain worker) and
    //    rejects this genuine POST with 409 "ambiguous launcher identity".
    send_oc(
        json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "oc-launch-real",
            "kind": "execute",
            "status": "in_progress",
            "rawInput": {
                "command": LAUNCH,
                "cwd": test_run_display_path(&worktree_a),
            },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
    let real_run = format!("test-{}", Uuid::new_v4());
    let real_dir = plain_dir.with_file_name(&real_run);
    fs::create_dir(&real_dir).unwrap();
    fs::write(
        real_dir.join("request.json"),
        json!({
            "runId": real_run,
            "owner": turn.session_id,
            "root": worktree_a,
            "creatorPid": std::process::id(),
            "started": test_run_timestamp(),
            "input": "commit",
            "full": false,
            "detached": true,
            "notifyTo": "coordinator",
            "stages": [{"name": "focused", "command": FOCUSED_ARGV[0], "args": &FOCUSED_ARGV[1..]}],
        })
        .to_string(),
    )
    .unwrap();
    let app = app_router(turn.state.clone());
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let request = Request::builder()
        .method("POST")
        .uri(format!("/api/sessions/{}/test-runs", turn.session_id))
        .header("content-type", "application/json")
        .body(Body::from(
            json!({
                "runId": real_run,
                "runDirectory": test_run_display_path(&real_dir),
            })
            .to_string(),
        ))
        .unwrap();
    let (status, body) = rt.block_on(request_json::<Value>(&app, request));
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
    let runtime_token = RuntimeToken::Acp("gemini-evict-fresh-rt".to_owned());
    let runtime_state = Arc::new(Mutex::new(AcpRuntimeState {
        observation_turn_generation: Some(1),
        current_session_id: Some("gem-evict-fresh-conv".to_owned()),
        gemini_prompt_active: true,
        ..AcpRuntimeState::default()
    }));
    let (input_tx, _input_rx) = mpsc::channel();
    let _parked = phase_sync::ParkedProcess::spawn();
    let mut acp_turn_state = AcpTurnState::default();
    let mut recorder = turn.recorder();
    {
        let mut inner = turn.state.inner.lock().unwrap();
        let index = inner.find_session_index(&turn.session_id).unwrap();
        inner.sessions[index].active_turn_generation = 1;
        inner.sessions[index].runtime = SessionRuntime::Acp(AcpRuntimeHandle {
            runtime_id: "gemini-evict-fresh-rt".to_owned(),
            agent: AcpAgent::Gemini,
            input_tx: input_tx.clone(),
            #[cfg(windows)]
            process_tree: None,
            process: _parked.process.clone(),
            turn_lifecycle: Arc::new((Mutex::new(false), Condvar::new())),
        });
    }
    let send_gem =
        |update: Value, acp_turn_state: &mut AcpTurnState, recorder: &mut SessionRecorder| {
            handle_acp_notification(
                "session/update",
                &json!({ "params": { "sessionId": "gem-evict-fresh-conv", "update": update } }),
                &turn.state,
                &turn.session_id,
                &runtime_token,
                &runtime_state,
                &input_tx,
                acp_turn_state,
                recorder,
                AcpAgent::Gemini,
            )
            .unwrap();
        };

    // Cross the reported-start history cap for this runtime so the eviction
    // watermark is populated for unrelated earlier IDs.
    seed_reported_starts_to_limit_minus(
        &turn.state,
        &turn.session_id,
        Agent::Gemini,
        Some(runtime_token.clone()),
        1,
        1,
        "gem-evict-seed",
    );
    let cwd = test_run_display_path(&worktree_a);
    for id in ["gem-evict-limit", "gem-evict-overflow"] {
        send_gem(
            json!({
                "sessionUpdate": "tool_call",
                "toolCallId": id,
                "title": "Run command",
                "kind": "execute",
                "status": "in_progress",
                "rawInput": { "cwd": cwd, "CommandLine": "git status" },
            }),
            &mut acp_turn_state,
            &mut recorder,
        );
        send_gem(
            json!({
                "sessionUpdate": "tool_call_update",
                "toolCallId": id,
                "title": "Run command",
                "kind": "execute",
                "status": "completed",
                "rawOutput": { "exit_code": 0, "stdout": "ok\n" },
            }),
            &mut acp_turn_state,
            &mut recorder,
        );
    }

    const LAUNCH: &str = "node scripts/test-launcher.mjs focused --input commit --detach --notify coordinator -- cargo test --lib";
    const FOCUSED_ARGV: [&str; 3] = ["cargo", "test", "--lib"];

    let plain_run = format!("test-{}", Uuid::new_v4());
    let plain_dir = EngramHost::run_artifact_directory(&worktree_a)
        .unwrap()
        .join(&plain_run);
    fs::create_dir_all(&plain_dir).unwrap();
    let plain_started = test_run_timestamp();
    fs::write(
        plain_dir.join("request.json"),
        serde_json::to_vec(&json!({
            "runId": plain_run,
            "root": worktree_a,
            "owner": writer,
            "creatorPid": std::process::id(),
            "started": plain_started,
            "full": false,
            "detached": true,
            "stages": [{"name": "focused", "command": FOCUSED_ARGV[0], "args": &FOCUSED_ARGV[1..]}],
        }))
        .unwrap(),
    )
    .unwrap();
    let ack = turn
        .state
        .register_test_run(
            &writer,
            RegisterTestRunRequest {
                run_id: plain_run.clone(),
                run_directory: test_run_display_path(&plain_dir),
            },
        )
        .unwrap();
    assert!(ack.registered);

    let make_post_request = |argv: &[&str]| {
        let run = format!("test-{}", Uuid::new_v4());
        let dir = plain_dir.with_file_name(&run);
        fs::create_dir(&dir).unwrap();
        fs::write(
            dir.join("request.json"),
            json!({
                "runId": run,
                "owner": turn.session_id,
                "root": worktree_a,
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
    };
    let app = app_router(turn.state.clone());
    let rt = std::rc::Rc::new(
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap(),
    );
    let (flush_run, flush_dir) = make_post_request(&FOCUSED_ARGV);

    send_gem(
        json!({ "sessionUpdate": "agent_thought_chunk", "content": { "text": "Preparing" } }),
        &mut acp_turn_state,
        &mut recorder,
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
                fs::write(
                    plain_dir.join("results.json"),
                    json!({
                        "runId": plain_run,
                        "state": "passed",
                        "started": plain_started,
                        "ended": test_run_timestamp(),
                        "exitCode": 0,
                        "stages": [{"name": "focused", "state": "passed", "code": 0, "cleanup": {"state": "reaped"}}],
                    })
                    .to_string(),
                )
                .unwrap();
                turn.state.refresh_test_runs_with(&|_, _| true, &|_, _| {});

                let req = Request::builder()
                    .method("POST")
                    .uri(format!("/api/sessions/{}/test-runs", turn.session_id))
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({
                            "runId": flush_run,
                            "runDirectory": test_run_display_path(&flush_dir),
                        })
                        .to_string(),
                    ))
                    .unwrap();
                let (status, body) = rt.block_on(request_json::<Value>(&app, req));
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

    send_gem(
        json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "fresh-after-evict",
            "title": "Run command",
            "kind": "execute",
            "status": "in_progress",
            "rawInput": { "cwd": cwd, "CommandLine": LAUNCH },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
    assert!(TEST_ACP_AFTER_THINKING_FLUSH.with(|slot| slot.borrow_mut().take().is_none()));

    // Positive control: cancel the overlapped launch and start a clean fresh
    // launcher after the plain worker has already settled -> POST succeeds.
    send_gem(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "fresh-after-evict",
            "status": "cancelled",
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
    send_gem(
        json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "fresh-clean-after-evict",
            "title": "Run command",
            "kind": "execute",
            "status": "in_progress",
            "rawInput": { "cwd": cwd, "CommandLine": LAUNCH },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
    let (clean_run, clean_dir) = make_post_request(&FOCUSED_ARGV);
    let req = Request::builder()
        .method("POST")
        .uri(format!("/api/sessions/{}/test-runs", turn.session_id))
        .header("content-type", "application/json")
        .body(Body::from(
            json!({
                "runId": clean_run,
                "runDirectory": test_run_display_path(&clean_dir),
            })
            .to_string(),
        ))
        .unwrap();
    let (status, body) = rt.block_on(request_json::<Value>(&app, req));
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
    let runtime_token = RuntimeToken::Acp("gemini-provisional-plan-rt".to_owned());
    let runtime_state = Arc::new(Mutex::new(AcpRuntimeState {
        observation_turn_generation: Some(1),
        current_session_id: Some("gem-provisional-conv".to_owned()),
        gemini_prompt_active: true,
        ..AcpRuntimeState::default()
    }));
    let (input_tx, _input_rx) = mpsc::channel();
    let _parked = phase_sync::ParkedProcess::spawn();
    let mut acp_turn_state = AcpTurnState::default();
    let mut recorder = turn.recorder();
    {
        let mut inner = turn.state.inner.lock().unwrap();
        let index = inner.find_session_index(&turn.session_id).unwrap();
        inner.sessions[index].active_turn_generation = 1;
        inner.sessions[index].runtime = SessionRuntime::Acp(AcpRuntimeHandle {
            runtime_id: "gemini-provisional-plan-rt".to_owned(),
            agent: AcpAgent::Gemini,
            input_tx: input_tx.clone(),
            #[cfg(windows)]
            process_tree: None,
            process: _parked.process.clone(),
            turn_lifecycle: Arc::new((Mutex::new(false), Condvar::new())),
        });
    }
    let send_gem =
        |update: Value, acp_turn_state: &mut AcpTurnState, recorder: &mut SessionRecorder| {
            handle_acp_notification(
                "session/update",
                &json!({ "params": { "sessionId": "gem-provisional-conv", "update": update } }),
                &turn.state,
                &turn.session_id,
                &runtime_token,
                &runtime_state,
                &input_tx,
                acp_turn_state,
                recorder,
                AcpAgent::Gemini,
            )
            .unwrap();
        };

    const LAUNCH: &str = "node scripts/test-launcher.mjs focused --input commit --detach --notify coordinator -- cargo test --lib";
    const FOCUSED_ARGV: [&str; 3] = ["cargo", "test", "--lib"];
    const OTHER_ARGV: [&str; 3] = ["cargo", "test", "--bins"];
    let cwd = test_run_display_path(&worktree_a);

    let register_and_settle_plain_worker =
        |pending_call_id: &str,
         acp_turn_state: &mut AcpTurnState,
         recorder: &mut SessionRecorder| {
            let plain_run = format!("test-{}", Uuid::new_v4());
            let plain_dir = EngramHost::run_artifact_directory(&worktree_a)
                .unwrap()
                .join(&plain_run);
            fs::create_dir_all(&plain_dir).unwrap();
            let plain_started = test_run_timestamp();
            fs::write(
            plain_dir.join("request.json"),
            serde_json::to_vec(&json!({
                "runId": plain_run,
                "root": worktree_a,
                "owner": writer,
                "creatorPid": std::process::id(),
                "started": plain_started,
                "full": false,
                "detached": true,
                "stages": [{"name": "focused", "command": FOCUSED_ARGV[0], "args": &FOCUSED_ARGV[1..]}],
            }))
            .unwrap(),
        )
        .unwrap();
            let ack = turn
                .state
                .register_test_run(
                    &writer,
                    RegisterTestRunRequest {
                        run_id: plain_run.clone(),
                        run_directory: test_run_display_path(&plain_dir),
                    },
                )
                .unwrap();
            assert!(ack.registered);

            send_gem(
                json!({
                    "sessionUpdate": "tool_call",
                    "toolCallId": pending_call_id,
                    "title": "Run command",
                    "kind": "execute",
                    "status": "pending",
                    "rawInput": { "cwd": cwd },
                }),
                acp_turn_state,
                recorder,
            );

            fs::write(
            plain_dir.join("results.json"),
            json!({
                "runId": plain_run,
                "state": "passed",
                "started": plain_started,
                "ended": test_run_timestamp(),
                "exitCode": 0,
                "stages": [{"name": "focused", "state": "passed", "code": 0, "cleanup": {"state": "reaped"}}],
            })
            .to_string(),
        )
        .unwrap();
            turn.state.refresh_test_runs_with(&|_, _| true, &|_, _| {});
            plain_dir
        };

    let make_post = |base_dir: &FsPath, argv: &[&str]| {
        let run = format!("test-{}", Uuid::new_v4());
        let dir = base_dir.with_file_name(&run);
        fs::create_dir(&dir).unwrap();
        fs::write(
            dir.join("request.json"),
            json!({
                "runId": run,
                "owner": turn.session_id,
                "root": worktree_a,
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
    };
    let app = app_router(turn.state.clone());
    let rt = std::rc::Rc::new(
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap(),
    );
    let post_run_json = |run: &str, dir: &FsPath| {
        let req = Request::builder()
            .method("POST")
            .uri(format!("/api/sessions/{}/test-runs", turn.session_id))
            .header("content-type", "application/json")
            .body(Body::from(
                json!({
                    "runId": run,
                    "runDirectory": test_run_display_path(dir),
                })
                .to_string(),
            ))
            .unwrap();
        rt.block_on(request_json::<Value>(&app, req))
    };

    // Subcase A: A genuine launcher ("real-launcher-1") already runs cleanly
    // (no plain-worker overlap) while a separate overlapped pending start
    // ("tentative-pending") enters a thinking flush with the same LAUNCH text.
    // During flush, the genuine launcher's POST must NOT receive a synthetic
    // 409 "ambiguous launcher identity" from the provisional second frame.
    // Then a turn rollover invalidates the provisional frame (even while a
    // lingering CheckStartExposure Arc survives), and a next-turn genuine
    // launcher POST also succeeds cleanly.
    let base_dir =
        register_and_settle_plain_worker("tentative-pending", &mut acp_turn_state, &mut recorder);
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
    send_gem(
        json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "real-launcher-1",
            "title": "Run command",
            "kind": "execute",
            "status": "in_progress",
            "rawInput": { "cwd": cwd, "CommandLine": LAUNCH },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
    let (real_run_1, real_dir_1) = make_post(&base_dir, &FOCUSED_ARGV);
    send_gem(
        json!({ "sessionUpdate": "agent_thought_chunk", "content": { "text": "Flushing" } }),
        &mut acp_turn_state,
        &mut recorder,
    );
    {
        let turn = turn.clone();
        let app = app.clone();
        let rt = rt.clone();
        let runtime_state = runtime_state.clone();
        let real_run_1 = real_run_1.clone();
        let real_dir_1 = real_dir_1.clone();
        TEST_ACP_AFTER_THINKING_FLUSH.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move || {
                let req = Request::builder()
                    .method("POST")
                    .uri(format!("/api/sessions/{}/test-runs", turn.session_id))
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({
                            "runId": real_run_1,
                            "runDirectory": test_run_display_path(&real_dir_1),
                        })
                        .to_string(),
                    ))
                    .unwrap();
                let (status, body) = rt.block_on(request_json::<Value>(&app, req));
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
    send_gem(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "tentative-pending",
            "title": "Run command",
            "kind": "execute",
            "status": "in_progress",
            "rawInput": { "cwd": cwd, "CommandLine": LAUNCH },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
    assert!(TEST_ACP_AFTER_THINKING_FLUSH.with(|slot| slot.borrow_mut().take().is_none()));
    // Finish Turn 1's `real-launcher-1` before starting Turn 2's genuine launcher
    // while keeping `lingering_arc` alive across the rollover and POST.
    let turn1_provenance = EngramObservationProvenance::Runtime {
        token: runtime_token.clone(),
        turn_generation: 1,
    };
    turn.state.engram_host().command_finished_reported(
        &turn.session_id,
        &turn1_provenance,
        Some(&turn1_provenance),
        Some(&runtime_token),
        "real-launcher-1",
        Some("real-launcher-1"),
        LAUNCH,
        Some(LAUNCH),
        false,
        "",
        Some(EngramCommandExit::Unknown),
        false,
    );
    send_gem(
        json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "real-launcher-2",
            "title": "Run command",
            "kind": "execute",
            "status": "in_progress",
            "rawInput": { "cwd": cwd, "CommandLine": LAUNCH },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
    let (real_run_2, real_dir_2) = make_post(&base_dir, &FOCUSED_ARGV);
    let (status, body) = post_run_json(&real_run_2, &real_dir_2);
    assert_eq!(
        status,
        StatusCode::CREATED,
        "next-turn genuine launcher POST must succeed after provisional frame rollover even with lingering Arc: {body}"
    );
    drop(lingering_arc);
    send_gem(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "real-launcher-2",
            "status": "cancelled",
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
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
    let base_dir_b =
        register_and_settle_plain_worker("flush-err-pending", &mut acp_turn_state, &mut recorder);
    let (blocked_run, blocked_dir) = make_post(&base_dir_b, &FOCUSED_ARGV);
    let (other_run, other_dir) = make_post(&base_dir_b, &OTHER_ARGV);
    let obs_provenance = EngramObservationProvenance::Runtime {
        token: runtime_token.clone(),
        turn_generation: 2,
    };
    let flush_result = turn.state.engram_host().command_described_with_flush(
        &turn.session_id,
        &obs_provenance,
        Some(&obs_provenance),
        Some(&runtime_token),
        "flush-err-pending",
        Some("flush-err-pending"),
        false,
        Some(LAUNCH),
        Some(&cwd),
        || {
            let (status, body) = post_run_json(&blocked_run, &blocked_dir);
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
            let (other_status, other_body) = post_run_json(&other_run, &other_dir);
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
    let (retry_status, retry_body) = post_run_json(&blocked_run, &blocked_dir);
    assert_eq!(
        retry_status,
        StatusCode::CREATED,
        "retrying the same blocked POST immediately after flush error with zero candidates must succeed once Drop removes the provisional guard: {retry_body}"
    );

    send_gem(
        json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "real-after-flush-err",
            "title": "Run command",
            "kind": "execute",
            "status": "in_progress",
            "rawInput": { "cwd": cwd, "CommandLine": LAUNCH },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
    let (after_err_run, after_err_dir) = make_post(&base_dir_b, &FOCUSED_ARGV);
    let (status, body) = post_run_json(&after_err_run, &after_err_dir);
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
    let runtime_token = RuntimeToken::Acp("gemini-evicted-provisional-rt".to_owned());
    let runtime_state = Arc::new(Mutex::new(AcpRuntimeState {
        observation_turn_generation: Some(1),
        current_session_id: Some("gem-evicted-provisional-conv".to_owned()),
        gemini_prompt_active: true,
        ..AcpRuntimeState::default()
    }));
    let (input_tx, _input_rx) = mpsc::channel();
    let _parked = phase_sync::ParkedProcess::spawn();
    let mut acp_turn_state = AcpTurnState::default();
    let mut recorder = turn.recorder();
    {
        let mut inner = turn.state.inner.lock().unwrap();
        let index = inner.find_session_index(&turn.session_id).unwrap();
        inner.sessions[index].active_turn_generation = 1;
        inner.sessions[index].runtime = SessionRuntime::Acp(AcpRuntimeHandle {
            runtime_id: "gemini-evicted-provisional-rt".to_owned(),
            agent: AcpAgent::Gemini,
            input_tx: input_tx.clone(),
            #[cfg(windows)]
            process_tree: None,
            process: _parked.process.clone(),
            turn_lifecycle: Arc::new((Mutex::new(false), Condvar::new())),
        });
    }
    let send_gem =
        |update: Value, acp_turn_state: &mut AcpTurnState, recorder: &mut SessionRecorder| {
            handle_acp_notification(
            "session/update",
            &json!({ "params": { "sessionId": "gem-evicted-provisional-conv", "update": update } }),
            &turn.state,
            &turn.session_id,
            &runtime_token,
            &runtime_state,
            &input_tx,
            acp_turn_state,
            recorder,
            AcpAgent::Gemini,
        )
        .unwrap();
        };

    const LAUNCH: &str = "node scripts/test-launcher.mjs focused --input commit --detach --notify coordinator -- cargo test --lib";
    const FOCUSED_ARGV: [&str; 3] = ["cargo", "test", "--lib"];
    const OTHER_ARGV: [&str; 3] = ["cargo", "test", "--bins"];
    let cwd = test_run_display_path(&worktree_a);

    let app = app_router(turn.state.clone());
    let rt = std::rc::Rc::new(
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap(),
    );
    let register_plain_worker_local = || {
        let plain_run = format!("test-{}", Uuid::new_v4());
        let plain_dir = EngramHost::run_artifact_directory(&worktree_a)
            .unwrap()
            .join(&plain_run);
        fs::create_dir_all(&plain_dir).unwrap();
        let plain_started = test_run_timestamp();
        fs::write(
            plain_dir.join("request.json"),
            serde_json::to_vec(&json!({
                "runId": plain_run,
                "root": worktree_a,
                "owner": writer,
                "creatorPid": std::process::id(),
                "started": plain_started,
                "full": false,
                "detached": true,
                "stages": [{"name": "focused", "command": FOCUSED_ARGV[0], "args": &FOCUSED_ARGV[1..]}],
            }))
            .unwrap(),
        )
        .unwrap();
        let ack = turn
            .state
            .register_test_run(
                &writer,
                RegisterTestRunRequest {
                    run_id: plain_run.clone(),
                    run_directory: test_run_display_path(&plain_dir),
                },
            )
            .unwrap();
        assert!(ack.registered);
        (plain_run, plain_dir, plain_started)
    };
    let settle_plain_worker_local = |plain_run: &str, plain_dir: &FsPath, plain_started: &str| {
        fs::write(
            plain_dir.join("results.json"),
            json!({
                "runId": plain_run,
                "state": "passed",
                "started": plain_started,
                "ended": test_run_timestamp(),
                "exitCode": 0,
                "stages": [{"name": "focused", "state": "passed", "code": 0, "cleanup": {"state": "reaped"}}],
            })
            .to_string(),
        )
        .unwrap();
        turn.state.refresh_test_runs_with(&|_, _| true, &|_, _| {});
    };
    let make_post = |base_dir: &FsPath, argv: &[&str]| {
        let run = format!("test-{}", Uuid::new_v4());
        let dir = base_dir.with_file_name(&run);
        fs::create_dir(&dir).unwrap();
        fs::write(
            dir.join("request.json"),
            json!({
                "runId": run,
                "owner": turn.session_id,
                "root": worktree_a,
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
    };

    // Path A: Gemini `pending` -> ordinary 64-slot worktree eviction (history
    // preserved) -> matching `in_progress` carrying `LAUNCH`. When the plain
    // worker settles during the thinking flush, a matching POST MUST receive
    // 409 "detached plain worker" (not 201 and not ambiguous), while a
    // different argv still gets 201.
    let (plain_run_a, plain_dir_a, plain_started_a) = register_plain_worker_local();
    send_gem(
        json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "evicted-prog-1",
            "title": "Run command",
            "kind": "execute",
            "status": "pending",
            "rawInput": { "cwd": cwd },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
    seed_running_worktrees_for_eviction(
        &turn.state,
        &turn.session_id,
        &["evicted-prog-1"],
        "evict-prog-pad",
    );
    send_gem(
        json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "evict-prog-push",
            "title": "Run command",
            "kind": "execute",
            "status": "in_progress",
            "rawInput": { "cwd": cwd, "CommandLine": "git status" },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
    turn.record(|record| {
        assert!(
            !record
                .engram
                .running_command_worktrees
                .iter()
                .any(|(key, _)| key == "evicted-prog-1"),
            "evicted-prog-1 must be evicted from running_command_worktrees before in_progress"
        );
    });
    let (prog_run, prog_dir) = make_post(&plain_dir_a, &FOCUSED_ARGV);
    let (prog_other_run, prog_other_dir) = make_post(&plain_dir_a, &OTHER_ARGV);
    send_gem(
        json!({ "sessionUpdate": "agent_thought_chunk", "content": { "text": "Flushing A" } }),
        &mut acp_turn_state,
        &mut recorder,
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
                fs::write(
                    plain_dir_a.join("results.json"),
                    json!({
                        "runId": plain_run_a,
                        "state": "passed",
                        "started": plain_started_a,
                        "ended": test_run_timestamp(),
                        "exitCode": 0,
                        "stages": [{"name": "focused", "state": "passed", "code": 0, "cleanup": {"state": "reaped"}}],
                    })
                    .to_string(),
                )
                .unwrap();
                turn.state.refresh_test_runs_with(&|_, _| true, &|_, _| {});

                let req = Request::builder()
                    .method("POST")
                    .uri(format!("/api/sessions/{}/test-runs", turn.session_id))
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({
                            "runId": prog_run,
                            "runDirectory": test_run_display_path(&prog_dir),
                        })
                        .to_string(),
                    ))
                    .unwrap();
                let (status, body) = rt.block_on(request_json::<Value>(&app, req));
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

                let other_req = Request::builder()
                    .method("POST")
                    .uri(format!("/api/sessions/{}/test-runs", turn.session_id))
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({
                            "runId": prog_other_run,
                            "runDirectory": test_run_display_path(&prog_other_dir),
                        })
                        .to_string(),
                    ))
                    .unwrap();
                let (other_status, other_body) = rt.block_on(request_json::<Value>(&app, other_req));
                assert_eq!(
                    other_status,
                    StatusCode::CREATED,
                    "WorktreeEvicted in_progress provisional guard must not block a different argv: {other_body}"
                );
            }));
        });
    }
    send_gem(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "evicted-prog-1",
            "title": "Run command",
            "kind": "execute",
            "status": "in_progress",
            "rawInput": { "cwd": cwd, "CommandLine": LAUNCH },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
    assert!(TEST_ACP_AFTER_THINKING_FLUSH.with(|slot| slot.borrow_mut().take().is_none()));
    // Clean up Path A before Path B so `pending_launcher_outputs` is empty.
    send_gem(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "evicted-prog-1",
            "status": "cancelled",
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
    turn.record(|record| {
        assert!(
            record.pending_launcher_outputs.is_empty(),
            "Path B precondition: no open launcher may remain after Path A cancellation"
        );
    });

    // Path B: Gemini `pending` -> ordinary 64-slot worktree eviction (history
    // preserved) -> statusless description (`tool_call_update` without status)
    // carrying `LAUNCH`. Matching POST during flush MUST receive 409
    // "detached plain worker" (not 201 and not ambiguous), while a different
    // argv receives 201.
    let (plain_run_b, plain_dir_b, plain_started_b) = register_plain_worker_local();
    send_gem(
        json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "evicted-desc-1",
            "title": "Run command",
            "kind": "execute",
            "status": "pending",
            "rawInput": { "cwd": cwd },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
    settle_plain_worker_local(&plain_run_b, &plain_dir_b, &plain_started_b);
    seed_running_worktrees_for_eviction(
        &turn.state,
        &turn.session_id,
        &["evicted-desc-1"],
        "evict-desc-pad",
    );
    send_gem(
        json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "evict-desc-push",
            "title": "Run command",
            "kind": "execute",
            "status": "in_progress",
            "rawInput": { "cwd": cwd, "CommandLine": "git status" },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
    turn.record(|record| {
        assert!(
            !record
                .engram
                .running_command_worktrees
                .iter()
                .any(|(key, _)| key == "evicted-desc-1"),
            "evicted-desc-1 must be evicted from running_command_worktrees before statusless description"
        );
    });
    let (desc_run, desc_dir) = make_post(&plain_dir_b, &FOCUSED_ARGV);
    let (desc_other_run, desc_other_dir) = make_post(&plain_dir_b, &OTHER_ARGV);
    send_gem(
        json!({ "sessionUpdate": "agent_thought_chunk", "content": { "text": "Flushing B" } }),
        &mut acp_turn_state,
        &mut recorder,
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
                let req = Request::builder()
                    .method("POST")
                    .uri(format!("/api/sessions/{}/test-runs", turn.session_id))
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({
                            "runId": desc_run,
                            "runDirectory": test_run_display_path(&desc_dir),
                        })
                        .to_string(),
                    ))
                    .unwrap();
                let (status, body) = rt.block_on(request_json::<Value>(&app, req));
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

                let other_req = Request::builder()
                    .method("POST")
                    .uri(format!("/api/sessions/{}/test-runs", turn.session_id))
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({
                            "runId": desc_other_run,
                            "runDirectory": test_run_display_path(&desc_other_dir),
                        })
                        .to_string(),
                    ))
                    .unwrap();
                let (other_status, other_body) = rt.block_on(request_json::<Value>(&app, other_req));
                assert_eq!(
                    other_status,
                    StatusCode::CREATED,
                    "WorktreeEvicted description provisional guard must not block a different argv: {other_body}"
                );
            }));
        });
    }
    send_gem(
        json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "evicted-desc-1",
            "title": "Run command",
            "kind": "execute",
            "rawInput": { "cwd": cwd, "CommandLine": LAUNCH },
        }),
        &mut acp_turn_state,
        &mut recorder,
    );
    assert!(TEST_ACP_AFTER_THINKING_FLUSH.with(|slot| slot.borrow_mut().take().is_none()));
}
