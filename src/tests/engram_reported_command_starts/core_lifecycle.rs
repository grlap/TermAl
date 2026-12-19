// Core explicit-ID reported command start invariants: abandon, eviction,
// turn-boundary retention, ID-less/blank/colliding/foreign/ambient guards,
// credit isolation, session removal, and post-eviction turn proof.
use super::*;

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
