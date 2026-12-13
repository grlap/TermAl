// Owns the witnesses that a held verification receipt no launch observation
// can carry any longer becomes final as unassociated
// (`engram_verification_record_unassociable_locked`,
// src/engram/verification_record/settle.rs). Each one is driven through the
// registered committed-run fixture of its parent module
// (engram_registered_launcher_closures.rs) and the production completion: a
// launch row still open keeps the receipt held, and the outcome follows the
// rows, never a timer. It does not own the run wait's prompt text
// (src/tests/test_run_waits/verification_records.rs) or the settling paths
// that carry the run's artifact, which the parent module covers. New module.
use super::*;

const FULL_COMMAND: &str = "node scripts/test-launcher.mjs full --input commit";

/// The run's terminal results and Engram's answer to its record, completed by
/// the production settlement, as `RegisteredLauncherTurn::receive_until_with`
/// does, but with no assumption about where the receipt ends.
fn complete(
    fixture: &RegisteredLauncherTurn,
) -> (
    EngramVerificationRecordReceipt,
    EngramVerificationRecordSettlement,
) {
    let registration = fixture
        .turn
        .state
        .inner
        .lock()
        .unwrap()
        .test_run_registrations[&fixture.run_id]
        .clone();
    let source = fixture.source_id.as_ref().expect("committed fixture");
    let head = source["commit"].as_str().unwrap();
    let at = test_run_timestamp();
    fs::write(
        fixture.directory.join("results.json"),
        serde_json::to_vec(&json!({
            "runId": fixture.run_id, "state": "passed", "started": fixture.started, "ended": at,
            "exitCode": 0, "sourceIdBefore": source, "sourceIdAfter": source,
            "stages": [{"name": "focused", "state": "passed", "code": 0, "started": at, "ended": at}],
            "input": {"kind": "commit", "commit": head, "cleanBefore": true,
                "after": {"commit": head, "clean": true, "paths": []}, "outcome": "clean",
                "eligible": true}
        }))
        .unwrap(),
    )
    .unwrap();
    let EngramVerificationRecordPrepared::Ready(frozen) =
        engram_verification_record_prepare(&registration)
    else {
        panic!("clean committed fixture is ready");
    };
    let receipt = EngramVerificationRecordReceipt {
        operation: "0123456789abcdef0123456789abcdef".into(),
        producer: "0123456789abcdef0123456789abcdef".into(),
        verifications: vec![EngramVerificationRecordVerification {
            stage: "focused".into(),
            record_id: "fedcba9876543210fedcba9876543210".into(),
        }],
        run_outcome: frozen.body.run.outcome,
    };
    let settlement = fixture
        .turn
        .state
        .complete_engram_verification_record_until(
            &registration,
            &frozen.body,
            &receipt,
            std::time::Instant::now() + DEADLOCK_GUARD,
        );
    fixture.wait_for_received_notices();
    (receipt, settlement)
}

/// The producer's next look at the run's held receipt: prepared from the
/// registration as it stands, then completed from the receipt alone.
fn look_again(fixture: &RegisteredLauncherTurn) -> EngramVerificationRecordSettlement {
    let registration = registration(fixture);
    let EngramVerificationRecordPrepared::ReceiptHeld { frozen, receipt } =
        engram_verification_record_prepare(&registration)
    else {
        panic!("the held receipt is looked at again");
    };
    fixture
        .turn
        .state
        .complete_engram_verification_record(&registration, &frozen.body, &receipt)
}

fn registration(fixture: &RegisteredLauncherTurn) -> TestRunRegistration {
    fixture
        .turn
        .state
        .inner
        .lock()
        .unwrap()
        .test_run_registrations[&fixture.run_id]
        .clone()
}

fn held_unassociated(fixture: &RegisteredLauncherTurn) -> bool {
    fixture
        .turn
        .state
        .inner
        .lock()
        .unwrap()
        .test_run_unassociated_receipts
        .contains_key(&fixture.run_id)
}

/// What the run's final receipt is: its reason, once it is unassociated, after
/// checking that it is the same receipt and digest the host held and that the
/// host never looks at it again.
fn assert_final_unassociated(
    fixture: &RegisteredLauncherTurn,
    receipt: &EngramVerificationRecordReceipt,
    held_digest: &str,
) -> String {
    let registration = registration(fixture);
    let Some(TestRunVerificationAck::Unassociated {
        receipt: kept,
        body_digest,
        reason,
    }) = registration.verification_record.clone()
    else {
        panic!(
            "final as unassociated: {:?}",
            registration.verification_record
        );
    };
    assert_eq!(&kept, receipt);
    assert_eq!(
        body_digest, held_digest,
        "the receipt stays bound to its body"
    );
    assert!(
        !held_unassociated(fixture),
        "no longer held for a later look"
    );
    assert!(matches!(
        engram_verification_record_prepare(&registration),
        EngramVerificationRecordPrepared::Finished
    ));
    // The exact run read shows the final state and its reason, with the
    // records Engram received.
    let view =
        test_run_verification_read(&fixture.turn.state.inner.lock().unwrap(), &fixture.run_id)
            .unwrap()
            .verification_record
            .expect("the host holds an answer for the run");
    assert_eq!(view.state, "unassociated");
    assert_eq!(view.detail.as_deref(), Some(reason.as_str()));
    assert_eq!(
        view.record_ids,
        vec!["fedcba9876543210fedcba9876543210".to_owned()]
    );
    // The launcher summary's copy says the same.
    assert!(matches!(
        engram_verification_record_progress(&fixture.directory),
        Some(EngramVerificationRecordProgress::Unassociated { reason: copied, .. }) if copied == reason
    ));
    // No host check credit is told for it.
    assert!(
        ReceivedCheckNotice::read(
            &registration,
            std::time::Instant::now() + phase_sync::BEYOND_DEADLOCK_GUARD
        )
        .is_none()
    );
    reason
}

fn held_digest(fixture: &RegisteredLauncherTurn) -> String {
    let Some(TestRunVerificationAck::Received { body_digest, .. }) =
        registration(fixture).verification_record
    else {
        panic!("the receipt is held, not settled");
    };
    body_digest
}

#[test]
fn a_held_receipt_stays_held_while_its_launch_runs_and_is_final_once_it_ends_without_the_run() {
    let _placement = TestTempRootDirectoryScope::repository_local();
    let mut fixture = RegisteredLauncherTurn::committed();
    // The launch is still running: its row may yet carry the run's locator.
    let (receipt, settlement) = complete(&fixture);
    assert_eq!(settlement, EngramVerificationRecordSettlement::NoLaunchRow);
    let digest = held_digest(&fixture);
    assert!(held_unassociated(&fixture));
    assert_eq!(
        look_again(&fixture),
        EngramVerificationRecordSettlement::NoLaunchRow
    );
    // The launch ends, and its reply named no run directory: no row of the
    // session in the run's worktree can carry the records any longer.
    fixture
        .recorder
        .command_completed_with_exit(
            KEY,
            &fixture.command,
            "launcher output without its run locator",
            CommandStatus::Success,
            EngramCommandExit::Code(0),
        )
        .unwrap();
    let cwd = registration(&fixture).worktree;
    fixture
        .recorder
        .command_started_in("unrelated", "cargo test", Some("cargo test"), Some(&cwd))
        .unwrap();
    let EngramVerificationRecordSettlement::Unassociated { reason } = look_again(&fixture) else {
        panic!("final once no launch observation can carry the records");
    };
    assert!(reason.contains("none is still open"), "{reason}");
    assert_eq!(
        assert_final_unassociated(&fixture, &receipt, &digest),
        reason
    );
}

fn outstanding_background_launch() -> RegisteredLauncherTurn {
    // A session launches the full gate in the background: the launch's only
    // result says it is running and names no run directory.
    let turn = RegisteredLauncherTurn::committed_turn("unassociated-background");
    let token = turn.record(|record| record.runtime.runtime_token().expect("runtime"));
    let generation = turn.record(|record| record.active_turn_generation);
    let cwd = turn.record(|record| record.engram.observed_source_root().unwrap().root.clone());
    let mut recorder = turn.recorder();
    recorder
        .command_started_in(KEY, FULL_COMMAND, Some(FULL_COMMAND), Some(&cwd))
        .unwrap();
    let mut fixture = RegisteredLauncherTurn::after_start_with_input(turn, recorder, true);
    fixture
        .recorder
        .command_completed_with_exit(
            KEY,
            FULL_COMMAND,
            "Command running in background with ID: b-unassociated.",
            CommandStatus::Success,
            EngramCommandExit::NotFinished,
        )
        .unwrap();
    fixture.turn.record_mut(|record| {
        record.claude_outstanding.register(ClaudeOutstandingEntry {
            token: token.clone(),
            key: KEY.to_owned(),
            origin: ClaudeWorkOrigin::Attempt {
                turn_generation: generation,
            },
            background: true,
            nested: false,
            self_gate: true,
            locations: Vec::new(),
            registered_at: 0,
        });
    });
    let launch_only = fixture
        .turn
        .state
        .inner
        .lock()
        .unwrap()
        .test_run_observations
        .values()
        .any(|row| {
            row.tool_identity == sha256_hex(KEY.as_bytes())
                && row.launch_only
                && row.artifact.is_none()
        });
    assert!(
        launch_only,
        "the background launch acknowledged only the launch"
    );
    fixture
}

#[test]
fn a_claude_background_launch_keeps_its_receipt_held_until_the_task_ends_then_makes_it_final() {
    let _placement = TestTempRootDirectoryScope::repository_local();
    let fixture = outstanding_background_launch();
    let token = fixture
        .turn
        .record(|record| record.runtime.runtime_token().unwrap());
    // The run finished, but Claude has not said its background task ended.
    let (receipt, settlement) = complete(&fixture);
    assert_eq!(settlement, EngramVerificationRecordSettlement::NoLaunchRow);
    let digest = held_digest(&fixture);
    // Claude's terminal notice for the task, read and settled as the frame
    // reader does: its row still names no run directory.
    let ended = claude_frame_work(
        &json!({"type": "system", "subtype": "task_notification", "task_id": "b-unassociated",
            "tool_use_id": KEY, "status": "completed"}),
        false,
    );
    fixture
        .turn
        .state
        .settle_claude_frame(&fixture.turn.session_id, &token, &ended);
    let EngramVerificationRecordSettlement::Unassociated { reason } = look_again(&fixture) else {
        panic!("final once the background task ended");
    };
    assert!(reason.contains("background task"), "{reason}");
    assert_eq!(
        assert_final_unassociated(&fixture, &receipt, &digest),
        reason
    );
}

#[test]
fn a_replaced_runtime_cannot_attach_its_still_outstanding_background_launch() {
    let _placement = TestTempRootDirectoryScope::repository_local();
    let fixture = outstanding_background_launch();
    let (receipt, settlement) = complete(&fixture);
    assert_eq!(settlement, EngramVerificationRecordSettlement::NoLaunchRow);
    let digest = held_digest(&fixture);
    let (successor, _commands) = test_claude_runtime_handle("background-successor");
    fixture
        .turn
        .record_mut(|record| record.runtime = SessionRuntime::Claude(successor));

    let EngramVerificationRecordSettlement::Unassociated { reason } = look_again(&fixture) else {
        panic!("a retained entry from a replaced runtime cannot hold the receipt");
    };
    assert!(reason.contains("earlier runtime"), "{reason}");
    assert_eq!(
        assert_final_unassociated(&fixture, &receipt, &digest),
        reason
    );
    assert!(fixture.turn.record(|record| {
        record
            .claude_outstanding
            .entries
            .iter()
            .any(|entry| entry.key == KEY)
    }));
}

#[test]
fn a_launch_row_of_an_earlier_runtime_can_carry_nothing_so_the_receipt_is_final() {
    let _placement = TestTempRootDirectoryScope::repository_local();
    let fixture = RegisteredLauncherTurn::committed();
    // The session's runtime was replaced while its launch was still open: no
    // frame of the earlier runtime is applied any more.
    let (handle, _commands) = test_claude_runtime_handle("unassociated-successor");
    fixture
        .turn
        .record_mut(|record| record.runtime = SessionRuntime::Claude(handle));
    let (receipt, settlement) = complete(&fixture);
    let EngramVerificationRecordSettlement::Unassociated { reason } = settlement else {
        panic!("final: no row of the current runtime can carry the records");
    };
    assert!(reason.contains("earlier runtime"), "{reason}");
    let digest = registration(&fixture)
        .verification_record
        .and_then(|ack| ack.body_digest().map(str::to_owned))
        .unwrap();
    assert_final_unassociated(&fixture, &receipt, &digest);
}

#[test]
fn a_launch_that_names_the_run_still_settles() {
    let _placement = TestTempRootDirectoryScope::repository_local();
    let mut fixture = RegisteredLauncherTurn::committed();
    fixture.background_reply();
    fixture.finish();
    let (_, settlement) = complete(&fixture);
    assert_eq!(settlement, EngramVerificationRecordSettlement::Settled);
    assert!(matches!(
        registration(&fixture).verification_record,
        Some(TestRunVerificationAck::Settled { .. })
    ));
}

#[test]
fn a_late_provider_result_keeps_its_receipt_through_end_and_locator_processing() {
    let _placement = TestTempRootDirectoryScope::repository_local();
    let fixture = RegisteredLauncherTurn::committed();
    let state = &fixture.turn.state;
    let (receipt, initial) = complete(&fixture);
    assert_eq!(initial, EngramVerificationRecordSettlement::NoLaunchRow);
    let row = {
        let inner = state.inner.lock().unwrap();
        inner
            .test_run_observations
            .values()
            .find(|row| row.tool_identity == sha256_hex(KEY.as_bytes()))
            .unwrap()
            .clone()
    };
    state
        .interrupt_test_run_monitoring(
            &row.execution_id,
            InterruptTestRunMonitoringRequest {
                owner_session_id: fixture.turn.session_id.clone(),
                started_at: row.summary.started_at.unwrap(),
                reason: "operator stopped watching".into(),
            },
        )
        .unwrap();
    assert_eq!(
        look_again(&fixture),
        EngramVerificationRecordSettlement::NoLaunchRow
    );
    state.note_engram_reported_end_with_settlement(
        &fixture.turn.session_id,
        KEY,
        &fixture.command,
        &format!("RUN {}", test_run_display_path(&fixture.directory)),
        EngramCommandExit::Code(0),
        || {
            state.engram_verification_records_tick();
            assert!(matches!(
                registration(&fixture).verification_record,
                Some(TestRunVerificationAck::Received { .. })
            ));
        },
    );
    assert_eq!(
        look_again(&fixture),
        EngramVerificationRecordSettlement::Settled
    );
    assert!(
        matches!(registration(&fixture).verification_record, Some(TestRunVerificationAck::Settled{receipt: kept,..}) if kept == receipt)
    );
}

#[test]
fn a_stopped_runtime_releases_the_background_receipt_and_repairs_its_failed_summary_write() {
    let _placement = TestTempRootDirectoryScope::repository_local();
    let fixture = outstanding_background_launch();
    let (receipt, _) = complete(&fixture);
    let digest = held_digest(&fixture);
    fixture.turn.record_mut(|record| record.clear_runtime());
    let mirror = fixture
        .directory
        .join(ENGRAM_VERIFICATION_RECORD_STATE_FILE);
    fs::remove_file(&mirror).unwrap();
    fs::create_dir(&mirror).unwrap();
    assert!(matches!(
        look_again(&fixture),
        EngramVerificationRecordSettlement::Unassociated { .. }
    ));
    fs::remove_dir(&mirror).unwrap();
    fixture.turn.state.engram_verification_records_tick();
    assert_final_unassociated(&fixture, &receipt, &digest);
}

#[test]
fn a_held_receipt_stays_final_after_its_run_directory_disappears() {
    let _placement = TestTempRootDirectoryScope::repository_local();
    let fixture = RegisteredLauncherTurn::committed();
    let (receipt, _) = complete(&fixture);
    let digest = held_digest(&fixture);
    let state = &fixture.turn.state;
    let body = fixture.directory.join(ENGRAM_VERIFICATION_RECORD_BODY_FILE);
    fs::rename(&body, body.with_extension("archived")).unwrap();
    assert!(matches!(
        engram_verification_record_prepare(&registration(&fixture)),
        EngramVerificationRecordPrepared::Pending(EngramVerificationRecordPending::BodyUnreadable)
    ));

    let archived = fixture.directory.with_extension("archived");
    fs::rename(&fixture.directory, &archived).unwrap();

    let mut cursor = EngramVerificationRecordCursor::default();
    assert_eq!(
        state.engram_verification_records_tick_from(DEADLOCK_GUARD, &|| false, &mut cursor),
        1
    );
    let ack = registration(&fixture).verification_record.unwrap();
    assert!(matches!(
        &ack,
        TestRunVerificationAck::Unassociated {
            receipt: kept,
            body_digest,
            reason,
        } if kept == &receipt && body_digest == &digest && reason.contains("run directory")
    ));
    assert!(!fixture.directory.exists());
    // A fresh cursor has no backoff and would look immediately if the run
    // were still eligible for periodic verification.
    assert_eq!(
        state.engram_verification_records_tick_within(DEADLOCK_GUARD, &|| false),
        0
    );

    let loaded = load_state(state.persistence_path.as_path())
        .unwrap()
        .unwrap();
    assert_eq!(
        loaded.test_run_registrations[&fixture.run_id].verification_record,
        Some(ack)
    );
    assert!(
        !loaded
            .test_run_unmirrored_settlements
            .contains(&fixture.run_id)
    );
}

#[test]
fn an_unassociated_receipt_stays_final_across_a_restart() {
    let _placement = TestTempRootDirectoryScope::repository_local();
    let mut fixture = RegisteredLauncherTurn::committed();
    let (receipt, _) = complete(&fixture);
    let digest = held_digest(&fixture);
    fixture
        .recorder
        .command_completed_with_exit(
            KEY,
            &fixture.command,
            "launcher output without its run locator",
            CommandStatus::Success,
            EngramCommandExit::Code(0),
        )
        .unwrap();
    let EngramVerificationRecordSettlement::Unassociated { reason } = look_again(&fixture) else {
        panic!("final once its launch ended without the run");
    };
    // The registration as persisted reads back to the same final state, and a
    // restarted producer's look finds nothing to do.
    let loaded = load_state(fixture.turn.state.persistence_path.as_path())
        .unwrap()
        .unwrap();
    assert!(
        loaded
            .test_run_unmirrored_settlements
            .contains(&fixture.run_id)
    );
    let restored = &loaded.test_run_registrations[&fixture.run_id];
    assert_eq!(
        restored.verification_record,
        Some(TestRunVerificationAck::Unassociated {
            receipt,
            body_digest: digest,
            reason,
        })
    );
    assert!(matches!(
        engram_verification_record_prepare(restored),
        EngramVerificationRecordPrepared::Finished
    ));
}

#[test]
fn a_finished_acp_turn_clears_orphaned_unclassified_command_and_settles_received_receipt() {
    let _placement = TestTempRootDirectoryScope::repository_local();
    let turn = RegisteredLauncherTurn::committed_turn("unassociated-acp-turn-end");
    let (runtime, _runtime_rx) = test_acp_runtime_handle(AcpAgent::Gemini, "acp-unassociated-rt");
    let token = RuntimeToken::Acp(runtime.runtime_id.clone());
    let input_tx = runtime.input_tx.clone();
    turn.record_mut(|record| {
        record.session.agent = Agent::Gemini;
        record.session.status = SessionStatus::Active;
        record.runtime = SessionRuntime::Acp(runtime);
    });
    let mut turn_state = AcpTurnState::default();
    let mut recorder = turn.recorder();
    // Simulate a Gemini ACP tool call with no `/rawInput/command` that never
    // emits a terminal `tool_call_update` before the turn finishes.
    handle_acp_session_update(
        &json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "orphaned-acp-tool",
            "status": "in_progress",
            "title": "Run command",
            "kind": "execute"
        }),
        &turn.state,
        &turn.session_id,
        &input_tx,
        &mut turn_state,
        &mut recorder,
        AcpAgent::Gemini,
    )
    .unwrap();
    assert_eq!(
        turn.state
            .inner
            .lock()
            .unwrap()
            .test_runs
            .unclassified_commands
            .len(),
        1
    );
    let fixture = RegisteredLauncherTurn::after_start_with_stage(
        turn,
        recorder,
        true,
        &["node", "--test", "scripts/test-launcher.test.mjs"],
        DETACHED_COMMAND,
    );

    // While the ACP turn is still active, the open unclassified tool call keeps
    // the held receipt in `Received` (`NoLaunchRow`).
    let (receipt, settlement) = complete(&fixture);
    assert_eq!(settlement, EngramVerificationRecordSettlement::NoLaunchRow);
    let digest = held_digest(&fixture);
    assert!(held_unassociated(&fixture));

    // Finishing the ACP turn (without restarting the runtime or server) clears
    // that turn's orphaned `unclassified_commands` entry and lets the held
    // receipt transition cleanly to `Unassociated`.
    fixture
        .turn
        .state
        .finish_turn_ok_if_runtime_matches(&fixture.turn.session_id, &token)
        .unwrap();
    assert!(
        fixture
            .turn
            .state
            .inner
            .lock()
            .unwrap()
            .test_runs
            .unclassified_commands
            .is_empty(),
        "finishing the turn must drop its orphaned unclassified_commands entries"
    );
    let EngramVerificationRecordSettlement::Unassociated { reason } = look_again(&fixture) else {
        panic!("held receipt must become final unassociated after its ACP turn finishes");
    };
    assert_eq!(
        assert_final_unassociated(&fixture, &receipt, &digest),
        reason
    );
}

#[test]
fn an_unclassified_command_from_an_earlier_turn_or_idle_session_never_holds_a_received_receipt() {
    let _placement = TestTempRootDirectoryScope::repository_local();
    let turn = RegisteredLauncherTurn::committed_turn("unassociated-stale-unclassified");
    let (runtime, _runtime_rx) = test_acp_runtime_handle(AcpAgent::Gemini, "acp-stale-rt");
    let input_tx = runtime.input_tx.clone();
    turn.record_mut(|record| {
        record.session.agent = Agent::Gemini;
        record.session.status = SessionStatus::Active;
        record.runtime = SessionRuntime::Acp(runtime);
    });
    let mut turn_state = AcpTurnState::default();
    let mut recorder = turn.recorder();
    handle_acp_session_update(
        &json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "earlier-turn-tool",
            "status": "in_progress",
            "title": "Read file",
            "kind": "read"
        }),
        &turn.state,
        &turn.session_id,
        &input_tx,
        &mut turn_state,
        &mut recorder,
        AcpAgent::Gemini,
    )
    .unwrap();
    let fixture = RegisteredLauncherTurn::after_start_with_stage(
        turn,
        recorder,
        true,
        &["node", "--test", "scripts/test-launcher.test.mjs"],
        DETACHED_COMMAND,
    );
    let (receipt, settlement) = complete(&fixture);
    assert_eq!(settlement, EngramVerificationRecordSettlement::NoLaunchRow);
    let digest = held_digest(&fixture);

    // Defense in depth: even if an unclassified entry somehow remained in the
    // map after the session moved to Idle, it cannot hold the receipt forever.
    fixture
        .turn
        .record_mut(|record| record.session.status = SessionStatus::Idle);
    let reg = registration(&fixture);
    assert!(
        engram_verification_record_unassociable_locked(
            &fixture.turn.state.inner.lock().unwrap(),
            &reg,
        )
        .is_some(),
        "an idle session cannot hold a receipt on an unclassified command placeholder"
    );

    // Defense in depth: even while Active in a newer turn generation, an
    // unpruned placeholder from an earlier generation cannot hold the receipt.
    {
        let mut inner = fixture.turn.state.inner.lock().unwrap();
        let index = inner.find_session_index(&fixture.turn.session_id).unwrap();
        inner.sessions[index].session.status = SessionStatus::Active;
        inner.sessions[index].active_turn_generation += 1;
        assert_eq!(
            inner.test_runs.unclassified_commands.len(),
            1,
            "stale placeholder should still be present before turn-start pruning"
        );
        assert!(
            engram_verification_record_unassociable_locked(&inner, &reg).is_some(),
            "an earlier-generation placeholder must not hold a receipt in a newer active turn"
        );
        engram_note_turn_started(&mut inner, index);
        assert!(
            inner.test_runs.unclassified_commands.is_empty(),
            "engram_note_turn_started must prune earlier turns' unclassified_commands"
        );
    }

    let EngramVerificationRecordSettlement::Unassociated { reason } = look_again(&fixture) else {
        panic!("held receipt must become final unassociated once no live turn command remains");
    };
    assert_eq!(
        assert_final_unassociated(&fixture, &receipt, &digest),
        reason
    );
}

#[test]
fn a_failed_acp_turn_clears_orphaned_unclassified_command_and_settles_received_receipt() {
    let _placement = TestTempRootDirectoryScope::repository_local();
    let turn = RegisteredLauncherTurn::committed_turn("unassociated-acp-turn-fail");
    let (runtime, _runtime_rx) =
        test_acp_runtime_handle(AcpAgent::Gemini, "acp-unassociated-fail-rt");
    let token = RuntimeToken::Acp(runtime.runtime_id.clone());
    let input_tx = runtime.input_tx.clone();
    turn.record_mut(|record| {
        record.session.agent = Agent::Gemini;
        record.session.status = SessionStatus::Active;
        record.runtime = SessionRuntime::Acp(runtime);
    });
    let mut turn_state = AcpTurnState::default();
    let mut recorder = turn.recorder();
    handle_acp_session_update(
        &json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "failed-turn-orphaned-acp-tool",
            "status": "in_progress",
            "title": "Run command",
            "kind": "execute"
        }),
        &turn.state,
        &turn.session_id,
        &input_tx,
        &mut turn_state,
        &mut recorder,
        AcpAgent::Gemini,
    )
    .unwrap();
    let fixture = RegisteredLauncherTurn::after_start_with_stage(
        turn,
        recorder,
        true,
        &["node", "--test", "scripts/test-launcher.test.mjs"],
        DETACHED_COMMAND,
    );

    let (receipt, settlement) = complete(&fixture);
    assert_eq!(settlement, EngramVerificationRecordSettlement::NoLaunchRow);
    let digest = held_digest(&fixture);

    // Ending the ACP turn via the error path must also prune its orphaned
    // unclassified placeholder and let the held receipt settle to Unassociated.
    fixture
        .turn
        .state
        .fail_turn_if_runtime_matches(&fixture.turn.session_id, &token, "acp turn failed")
        .unwrap();
    assert!(
        fixture
            .turn
            .state
            .inner
            .lock()
            .unwrap()
            .test_runs
            .unclassified_commands
            .is_empty(),
        "failing the turn must drop its orphaned unclassified_commands entries"
    );
    let EngramVerificationRecordSettlement::Unassociated { reason } = look_again(&fixture) else {
        panic!("held receipt must become final unassociated after its ACP turn fails");
    };
    assert_eq!(
        assert_final_unassociated(&fixture, &receipt, &digest),
        reason
    );
}

#[test]
fn a_first_frame_terminal_acp_tool_call_cannot_open_a_retroactive_measured_check() {
    let _placement = TestTempRootDirectoryScope::repository_local();
    let turn = RegisteredLauncherTurn::committed_turn("acp-first-frame-terminal-no-check");
    let (runtime, _runtime_rx) =
        test_acp_runtime_handle(AcpAgent::Gemini, "acp-terminal-no-check-rt");
    let input_tx = runtime.input_tx.clone();
    let named_root =
        turn.record(|record| record.engram.observed_source_root().unwrap().root.clone());
    turn.record_mut(|record| {
        record.session.agent = Agent::Gemini;
        record.session.status = SessionStatus::Active;
        record.runtime = SessionRuntime::Acp(runtime);
    });
    let mut turn_state = AcpTurnState::default();
    let mut recorder = turn.recorder();

    // A first-frame terminal tool_call carrying a recognizable test command in
    // the named root must record the terminal card without synthesizing a
    // post-execution start, opening a measured check, or recording a launch
    // observation row.
    handle_acp_session_update(
        &json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "retroactive-cargo-test",
            "status": "completed",
            "title": "cargo test",
            "kind": "execute",
            "rawInput": { "command": "cargo test", "cwd": named_root },
            "rawOutput": { "exitCode": 0, "stdout": "ok" }
        }),
        &turn.state,
        &turn.session_id,
        &input_tx,
        &mut turn_state,
        &mut recorder,
        AcpAgent::Gemini,
    )
    .unwrap();

    // Start capture inserts `active_turn_checks` and `test_run_observations`
    // synchronously inside `handle_acp_session_update`; assert directly without
    // waiting on snapshot timers.
    {
        let inner = turn.state.inner.lock().unwrap();
        let index = inner.find_session_index(&turn.session_id).unwrap();
        let record = &inner.sessions[index];
        assert!(
            record.engram.active_turn_checks.is_empty(),
            "first-frame terminal tool_call must not open a retroactive measured check: {:?}",
            record.engram.active_turn_checks
        );
        assert!(
            inner.test_runs.unclassified_commands.is_empty(),
            "first-frame terminal tool_call must not leak into unclassified_commands"
        );
        assert!(
            inner.test_run_observations.is_empty(),
            "first-frame terminal tool_call must not create an observed command start"
        );
        assert!(
            record.session.messages.iter().any(|message| matches!(
                message,
                Message::Command {
                    command,
                    status: CommandStatus::Success,
                    ..
                } if command == "cargo test"
            )),
            "first-frame terminal tool_call should still record its terminal command card"
        );
    }

    // Positive control: an `in_progress` tool_call with the exact same command
    // and named-root `cwd` opens both a measured check and a test observation
    // row synchronously, and a subsequent `cancelled` update closes both with
    // an `Unknown` exit outcome.
    handle_acp_session_update(
        &json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "started-cargo-test",
            "status": "in_progress",
            "title": "cargo test",
            "kind": "execute",
            "rawInput": { "command": "cargo test", "cwd": named_root }
        }),
        &turn.state,
        &turn.session_id,
        &input_tx,
        &mut turn_state,
        &mut recorder,
        AcpAgent::Gemini,
    )
    .unwrap();
    {
        let inner = turn.state.inner.lock().unwrap();
        let index = inner.find_session_index(&turn.session_id).unwrap();
        let checks = &inner.sessions[index].engram.active_turn_checks;
        assert_eq!(
            checks.len(),
            1,
            "in_progress cargo test in the named root must open a measured check"
        );
        assert_eq!(checks[0].key, "started-cargo-test");
        assert!(checks[0].end.is_none());
        assert_eq!(inner.test_run_observations.len(), 1);
        assert!(
            inner
                .test_run_observations
                .values()
                .all(|row| row.summary.ended_at.is_none())
        );
    }

    handle_acp_session_update(
        &json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "started-cargo-test",
            "status": "cancelled",
            "title": "cargo test",
            "kind": "execute",
            "rawInput": { "command": "cargo test", "cwd": named_root }
        }),
        &turn.state,
        &turn.session_id,
        &input_tx,
        &mut turn_state,
        &mut recorder,
        AcpAgent::Gemini,
    )
    .unwrap();
    {
        let inner = turn.state.inner.lock().unwrap();
        let index = inner.find_session_index(&turn.session_id).unwrap();
        let checks = &inner.sessions[index].engram.active_turn_checks;
        assert_eq!(checks.len(), 1);
        let end = checks[0]
            .end
            .as_ref()
            .expect("cancelled tool_call_update must close the open measured check");
        assert_eq!(end.exit, EngramCommandExit::Unknown);
        assert!(
            inner
                .test_run_observations
                .values()
                .all(|row| row.summary.ended_at.is_some()),
            "cancelled tool_call_update must close the observed test row"
        );
    }
}
