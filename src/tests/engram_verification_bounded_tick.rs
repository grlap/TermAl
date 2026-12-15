// Deterministic operation-count and recovery tests for bounded
// `termal-engram-verification-records` ticking and mirror repair.
use super::*;

fn add_launch_observation(fixture: &RunFixture, run: &RecordRun) {
    let (execution_id, row) = launch_row(run);
    fixture
        .state
        .inner
        .lock()
        .unwrap()
        .test_run_observations
        .insert(execution_id, row);
}

fn seed_passive_history(fixture: &RunFixture, session: &str) {
    let receipt: EngramVerificationRecordReceipt =
        serde_json::from_value(receipt_for("failed")).expect("receipt parses");
    let digest = "0".repeat(64);
    let cases: [(&str, bool, Option<TestRunVerificationAck>); 5] = [
        (
            "test-passive-settled-1",
            true,
            Some(TestRunVerificationAck::Settled {
                receipt: receipt.clone(),
                body_digest: digest.clone(),
            }),
        ),
        (
            "test-passive-settled-2",
            true,
            Some(TestRunVerificationAck::Settled {
                receipt: receipt.clone(),
                body_digest: digest.clone(),
            }),
        ),
        (
            "test-passive-unassociated",
            true,
            Some(TestRunVerificationAck::Unassociated {
                receipt: receipt.clone(),
                body_digest: digest.clone(),
                reason: "launch ended without run".to_owned(),
            }),
        ),
        (
            "test-passive-rejected",
            true,
            Some(TestRunVerificationAck::Rejected {
                detail: "refused".to_owned(),
                producer_body_digest: None,
            }),
        ),
        ("test-passive-unbound", false, None),
    ];
    for (run_id, bound, ack) in cases {
        let mut run = record_run(
            fixture,
            run_id,
            commit_request(&fixture.root),
            commit_results(),
        );
        initiated_by(&mut run, session);
        if !bound {
            run.registration.work_binding = None;
            run.registration.named_root = None;
            run.registration.authority_store = None;
        }
        run.registration.verification_record = ack;
        register(fixture, &[&run]);
        // Remove passive directories so any stray disk probe would also be obvious.
        fs::remove_dir_all(&run.run_dir).unwrap();
    }
}

#[test]
fn idle_and_pending_ticks_visit_only_indexed_pending_registrations() {
    let mut fixture = RunFixture::new("verification-bounded-pending-index");
    synchronous_persistence(&mut fixture);
    let clock = fixture.state.select_test_scripted_engram_budget_clock();
    let (session, transport) = engram_session(&fixture, true);
    seed_passive_history(&fixture, &session);

    {
        let inner = fixture.state.inner.lock().unwrap();
        assert_eq!(
            inner.test_run_registrations.index(),
            &inner.test_run_registrations.rebuilt_index()
        );
        assert!(
            !inner
                .test_run_registrations
                .index()
                .has_pending_verification_runs()
        );
    }

    let mut cursor = EngramVerificationRecordCursor::default();
    reset_engram_verification_tick_counters();
    assert_eq!(pass_with(&fixture, &mut cursor), 0);
    assert_eq!(
        engram_verification_tick_counters(),
        (0, 0, 0),
        "idle tick with only passive settled/unassociated/rejected/unbound history must visit 0 registrations, clone 0 snapshots, and perform 0 disk probes"
    );

    // Adding one pending bound run visits only that single run, never passive history.
    let mut pending = record_run(
        &fixture,
        "test-active-pending-one",
        commit_request(&fixture.root),
        commit_results(),
    );
    initiated_by(&mut pending, &session);
    register(&fixture, &[&pending]);
    add_launch_observation(&fixture, &pending);

    transport.script(Ok(work_supported(&session)));
    transport.script(Err(EngramTransportError::remote(EngramControlErrorBody {
        code: "busy".to_owned(),
        message: "busy from Engram".to_owned(),
    })));
    reset_engram_verification_tick_counters();
    assert_eq!(pass_with(&fixture, &mut cursor), 1);
    assert_eq!(
        engram_verification_tick_counters(),
        (1, 1, 1),
        "tick must visit and clone only the 1 indexed pending registration and probe only its directory"
    );

    // While backed off, the tick still visits only the 1 indexed entry and does 0 clones and 0 disk probes.
    reset_engram_verification_tick_counters();
    assert_eq!(pass_with(&fixture, &mut cursor), 0);
    assert_eq!(
        engram_verification_tick_counters(),
        (1, 0, 0),
        "backed-off run must perform 0 clones and 0 disk probes"
    );

    // Once backoff expires and the run settles, it leaves the pending index immediately.
    clock.advance(ENGRAM_VERIFICATION_RECORD_BACKOFF_START);
    transport.script(Ok(work_supported(&session)));
    transport.script(Ok(receipt_for("failed")));
    reset_engram_verification_tick_counters();
    assert_eq!(pass_with(&fixture, &mut cursor), 1);
    assert_eq!(engram_verification_tick_counters(), (1, 1, 1));

    {
        let inner = fixture.state.inner.lock().unwrap();
        let row = &inner.test_run_registrations[&pending.registration.run_id];
        assert!(matches!(
            row.verification_record,
            Some(TestRunVerificationAck::Settled { .. })
        ));
        assert!(inner.test_run_unmirrored_settlements.is_empty());
        assert_eq!(
            inner.test_run_registrations.index(),
            &inner.test_run_registrations.rebuilt_index()
        );
    }

    // Subsequent tick does 0 visits, 0 clones, and 0 probes.
    reset_engram_verification_tick_counters();
    assert_eq!(pass_with(&fixture, &mut cursor), 0);
    assert_eq!(engram_verification_tick_counters(), (0, 0, 0));

    // Reloading state rebuilds the pending index identically (0 pending runs).
    let loaded = load_state(fixture.state.persistence_path.as_path())
        .unwrap()
        .unwrap();
    assert_eq!(
        loaded.test_run_registrations.index(),
        &loaded.test_run_registrations.rebuilt_index()
    );
    assert!(
        !loaded
            .test_run_registrations
            .index()
            .has_pending_verification_runs()
    );
}

#[test]
fn failed_mirror_repair_backs_off_and_clears_on_recovery() {
    let mut fixture = RunFixture::new("verification-bounded-mirror-backoff");
    synchronous_persistence(&mut fixture);
    let clock = fixture.state.select_test_scripted_engram_budget_clock();
    let (session, transport) = engram_session(&fixture, true);
    seed_passive_history(&fixture, &session);

    let mut run = record_run(
        &fixture,
        "test-mirror-blocked",
        commit_request(&fixture.root),
        commit_results(),
    );
    initiated_by(&mut run, &session);
    register(&fixture, &[&run]);
    add_launch_observation(&fixture, &run);

    // Block the state-file path with a directory before settlement so mirror write fails.
    let state_file = run.run_dir.join(ENGRAM_VERIFICATION_RECORD_STATE_FILE);
    fs::create_dir(&state_file).unwrap();

    let mut cursor = EngramVerificationRecordCursor::default();
    transport.script(Ok(work_supported(&session)));
    transport.script(Ok(receipt_for("failed")));
    assert_eq!(pass_with(&fixture, &mut cursor), 1);

    {
        let inner = fixture.state.inner.lock().unwrap();
        let row = &inner.test_run_registrations[&run.registration.run_id];
        assert!(matches!(
            row.verification_record,
            Some(TestRunVerificationAck::Settled { .. })
        ));
        assert!(
            inner
                .test_run_unmirrored_settlements
                .contains(&run.registration.run_id)
        );
    }

    // Immediate next tick on the same cursor is backed off by the failed repair pass
    // that already ran at the end of the settling tick -> 0 visits, 0 clones, 0 disk probes.
    reset_engram_verification_tick_counters();
    assert_eq!(pass_with(&fixture, &mut cursor), 0);
    assert_eq!(
        engram_verification_tick_counters(),
        (0, 0, 0),
        "failed mirror repair must back off instead of probing every tick"
    );

    // Advance past initial backoff -> probes once, fails again, doubles wait.
    clock.advance(ENGRAM_VERIFICATION_RECORD_BACKOFF_START);
    reset_engram_verification_tick_counters();
    assert_eq!(pass_with(&fixture, &mut cursor), 0);
    assert_eq!(engram_verification_tick_counters(), (0, 0, 1));

    clock.advance(ENGRAM_VERIFICATION_RECORD_BACKOFF_START);
    reset_engram_verification_tick_counters();
    assert_eq!(pass_with(&fixture, &mut cursor), 0);
    assert_eq!(
        engram_verification_tick_counters(),
        (0, 0, 0),
        "mirror repair backoff must double after repeated failure"
    );

    // A fresh cursor (such as after restart) still probes immediately without stale backoff.
    let mut fresh_cursor = EngramVerificationRecordCursor::default();
    reset_engram_verification_tick_counters();
    assert_eq!(pass_with(&fixture, &mut fresh_cursor), 0);
    assert_eq!(engram_verification_tick_counters(), (0, 0, 1));

    // Clear the blocker and advance past the doubled backoff on the persistent cursor ->
    // mirror succeeds and drops the run from test_run_unmirrored_settlements.
    fs::remove_dir(&state_file).unwrap();
    clock.advance(ENGRAM_VERIFICATION_RECORD_BACKOFF_START);
    reset_engram_verification_tick_counters();
    assert_eq!(pass_with(&fixture, &mut cursor), 0);
    assert_eq!(engram_verification_tick_counters(), (0, 0, 1));

    assert!(matches!(
        engram_verification_record_progress(&run.run_dir),
        Some(EngramVerificationRecordProgress::Settled { .. })
    ));
    assert!(
        fixture
            .state
            .inner
            .lock()
            .unwrap()
            .test_run_unmirrored_settlements
            .is_empty()
    );

    // Subsequent ticks do 0 visits, 0 clones, and 0 probes.
    reset_engram_verification_tick_counters();
    assert_eq!(pass_with(&fixture, &mut cursor), 0);
    assert_eq!(engram_verification_tick_counters(), (0, 0, 0));
}

#[test]
fn mirror_repair_run_dir_classification_keeps_transient_errors_retryable() {
    assert_eq!(
        classify_mirror_run_dir(Ok(true)),
        MirrorRunDirPresence::Directory
    );
    assert_eq!(
        classify_mirror_run_dir(Ok(false)),
        MirrorRunDirPresence::Absent
    );
    assert_eq!(
        classify_mirror_run_dir(Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "missing",
        ))),
        MirrorRunDirPresence::Absent
    );
    assert_eq!(
        classify_mirror_run_dir(Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "transient access error",
        ))),
        MirrorRunDirPresence::TransientError
    );
    assert_eq!(
        classify_mirror_run_dir(Err(std::io::Error::other("transient io error"))),
        MirrorRunDirPresence::TransientError
    );
}

#[test]
fn finished_local_unclassified_skips_disk_probes_until_restarted() {
    let mut fixture = RunFixture::new("verification-bounded-local-unclassified");
    synchronous_persistence(&mut fixture);
    let _clock = fixture.state.select_test_scripted_engram_budget_clock();
    let (session, _transport) = engram_session(&fixture, true);
    seed_passive_history(&fixture, &session);

    let mut request = commit_request(&fixture.root);
    request["full"] = json!(false);
    request["stages"] = json!([{
        "name": "focused",
        "kind": "other",
        "command": "pwsh",
        "args": ["-NoProfile", "-File", "scripts/test-rust.ps1"]
    }]);
    let mut results = commit_results();
    results["state"] = json!("passed");
    results["exitCode"] = json!(0);
    results["stages"] = json!([stage(
        "focused",
        "passed",
        0,
        &["pwsh", "-NoProfile", "-File", "scripts/test-rust.ps1"],
        1,
    )]);
    let mut run = record_run(
        &fixture,
        "test-local-unclassified-bounded",
        request,
        results,
    );
    initiated_by(&mut run, &session);
    run.registration.stage_names = vec!["focused".into()];
    register(&fixture, &[&run]);

    let mut cursor = EngramVerificationRecordCursor::default();
    reset_engram_verification_tick_counters();
    assert_eq!(pass_with(&fixture, &mut cursor), 1);
    let (visits, clones, probes) = engram_verification_tick_counters();
    assert_eq!(visits, 1, "only the unclassified run is visited");
    assert_eq!(clones, 1, "only the unclassified run is cloned");
    assert!(probes >= 1, "initial classification probes run files");
    assert!(matches!(
        fixture.state.inner.lock().unwrap().test_run_registrations[&run.registration.run_id]
            .verification_record,
        Some(TestRunVerificationAck::LocalUnclassified { .. })
    ));

    // Subsequent tick on the same cursor skips finished LocalUnclassified with 0 clones and 0 disk probes.
    reset_engram_verification_tick_counters();
    assert_eq!(pass_with(&fixture, &mut cursor), 0);
    assert_eq!(
        engram_verification_tick_counters(),
        (1, 0, 0),
        "finished LocalUnclassified must perform 0 clones and 0 disk probes on steady-state ticks"
    );

    // Fresh cursor (simulating restart) still re-presents the refusal notice as required.
    {
        let mut inner = fixture.state.inner.lock().unwrap();
        let idx = inner.find_session_index(&session).unwrap();
        inner.sessions[idx].engram.pending_source_root_line = None;
    }
    let mut restarted_cursor = EngramVerificationRecordCursor::default();
    assert_eq!(pass_with(&fixture, &mut restarted_cursor), 1);
    let notice = {
        let inner = fixture.state.inner.lock().unwrap();
        let idx = inner.find_session_index(&session).unwrap();
        inner.sessions[idx].engram.pending_source_root_line.clone()
    };
    assert!(
        notice
            .as_deref()
            .is_some_and(|line| line.contains(&run.registration.run_id)),
        "fresh process cursor must still re-present LocalUnclassified notice"
    );
}

#[test]
fn post_restart_mirror_recovery_preserves_settled_unassociated_and_compacted_rows() {
    let mut fixture = RunFixture::new("verification-bounded-restart-recovery");
    synchronous_persistence(&mut fixture);
    let _clock = fixture.state.select_test_scripted_engram_budget_clock();
    let (session, _transport) = engram_session(&fixture, true);
    let receipt: EngramVerificationRecordReceipt =
        serde_json::from_value(receipt_for("failed")).expect("receipt parses");
    let digest = "0".repeat(64);

    let mut settled_live = record_run(
        &fixture,
        "test-restart-settled-live",
        commit_request(&fixture.root),
        commit_results(),
    );
    initiated_by(&mut settled_live, &session);
    settled_live.registration.verification_record = Some(TestRunVerificationAck::Settled {
        receipt: receipt.clone(),
        body_digest: digest.clone(),
    });
    register(&fixture, &[&settled_live]);

    let mut unassociated_live = record_run(
        &fixture,
        "test-restart-unassociated-live",
        commit_request(&fixture.root),
        commit_results(),
    );
    initiated_by(&mut unassociated_live, &session);
    unassociated_live.registration.verification_record =
        Some(TestRunVerificationAck::Unassociated {
            receipt: receipt.clone(),
            body_digest: digest.clone(),
            reason: "launch ended without run".to_owned(),
        });
    register(&fixture, &[&unassociated_live]);

    let mut settled_compacted = record_run(
        &fixture,
        "test-restart-settled-compacted",
        commit_request(&fixture.root),
        commit_results(),
    );
    initiated_by(&mut settled_compacted, &session);
    settled_compacted.registration.verification_record = Some(TestRunVerificationAck::Settled {
        receipt: receipt.clone(),
        body_digest: digest,
    });

    let compacted = TestRunCompacted {
        compacted: true,
        request_identity: Some(settled_compacted.registration.request_identity.clone()),
        summary: TestRunSummary {
            registration: TestRunRegistrationView::default(),
            run_id: settled_compacted.registration.run_id.clone(),
            project_id: Some(fixture.project_id.clone()),
            worktree: test_run_display_path(&fixture.root),
            run_dir: settled_compacted.registration.run_directory.clone(),
            preset: TestRunPreset::Full,
            command: None,
            command_truncated: false,
            detached: Some(false),
            state: TestRunState::Failed,
            unknown_reason: None,
            interrupted: false,
            current_stage: None,
            stages: Vec::new(),
            owner_session_id: Some(session.clone()),
            notify_to: None,
            notify_session_id: None,
            started_at: Some("2026-12-14T00:00:00Z".to_owned()),
            ended_at: Some("2026-12-14T00:01:00Z".to_owned()),
            exit_code: Some(1),
            error: None,
            detail_version: None,
        },
        registration: Some(settled_compacted.registration.clone()),
        observations: Vec::new(),
        request_stamp: TestRunFileStamp::default(),
        results_stamp: TestRunFileStamp::default(),
        reason: "compacted".to_owned(),
        artifact_conflict: false,
        artifact_unavailable: false,
    };

    {
        let mut inner = fixture.state.inner.lock().unwrap();
        inner
            .test_run_compacted
            .insert(settled_compacted.registration.run_id.clone(), compacted);
        fixture.state.persist_internal_locked(&inner).unwrap();
    }

    // Boot load must preserve recovery seeding for Settled, non-missing-dir
    // Unassociated, and compacted settled rows while keeping pending index empty.
    let loaded = load_state(fixture.state.persistence_path.as_path())
        .unwrap()
        .unwrap();
    assert!(
        !loaded
            .test_run_registrations
            .index()
            .has_pending_verification_runs()
    );
    for id in [
        &settled_live.registration.run_id,
        &unassociated_live.registration.run_id,
        &settled_compacted.registration.run_id,
    ] {
        assert!(
            loaded.test_run_unmirrored_settlements.contains(id),
            "post-restart mirror recovery must keep {id} seeded"
        );
    }

    // Applying the reloaded unmirrored set repairs all three state files without
    // revisiting registrations or turning Unassociated into Settled/credit.
    {
        let mut inner = fixture.state.inner.lock().unwrap();
        inner.test_run_unmirrored_settlements = loaded.test_run_unmirrored_settlements;
    }
    let mut cursor = EngramVerificationRecordCursor::default();
    reset_engram_verification_tick_counters();
    assert_eq!(pass_with(&fixture, &mut cursor), 0);
    assert_eq!(engram_verification_tick_counters(), (0, 0, 3));
    assert!(
        fixture
            .state
            .inner
            .lock()
            .unwrap()
            .test_run_unmirrored_settlements
            .is_empty()
    );
    assert_eq!(
        engram_verification_record_progress(&settled_live.run_dir),
        Some(EngramVerificationRecordProgress::Settled {
            receipt: receipt.clone(),
        })
    );
    assert_eq!(
        engram_verification_record_progress(&settled_compacted.run_dir),
        Some(EngramVerificationRecordProgress::Settled {
            receipt: receipt.clone(),
        })
    );
    assert_eq!(
        engram_verification_record_progress(&unassociated_live.run_dir),
        Some(EngramVerificationRecordProgress::Unassociated {
            receipt,
            reason: "launch ended without run".to_owned(),
        })
    );
    assert!(matches!(
        fixture.state.inner.lock().unwrap().test_run_registrations
            [&unassociated_live.registration.run_id]
            .verification_record,
        Some(TestRunVerificationAck::Unassociated { .. })
    ));

    // Once drained, steady-state ticks do 0 visits, 0 clones, and 0 probes.
    reset_engram_verification_tick_counters();
    assert_eq!(pass_with(&fixture, &mut cursor), 0);
    assert_eq!(engram_verification_tick_counters(), (0, 0, 0));
}

#[test]
fn missing_directory_and_not_eligible_bound_runs_back_off_with_o1_locks_and_prompt_new_run_delivery()
 {
    let mut fixture = RunFixture::new("verification-bounded-missing-not-eligible-backoff");
    synchronous_persistence(&mut fixture);
    let clock = fixture.state.select_test_scripted_engram_budget_clock();
    let (session, transport) = engram_session(&fixture, true);
    seed_passive_history(&fixture, &session);

    // StateLockObserver increments `generation` 4 times per lock acquire+release lifecycle.
    let lock_acquisitions = |fixture: &RunFixture| {
        let generation = fixture
            .state
            .inner
            .lock_observer
            .generation
            .load(std::sync::atomic::Ordering::SeqCst);
        assert_eq!(generation % 4, 0, "expected completed lock lifecycles");
        generation / 4
    };
    let look_seq =
        |fixture: &RunFixture| fixture.state.inner.lock().unwrap().test_run_look_sequence;

    let mut cursor = EngramVerificationRecordCursor::default();

    // 1. Seed one deleted-directory run first to measure baseline O(1) backed-off locks (N=1).
    let mut first_deleted = record_run(
        &fixture,
        "test-missing-dir-0",
        commit_request(&fixture.root),
        commit_results(),
    );
    initiated_by(&mut first_deleted, &session);
    register(&fixture, &[&first_deleted]);
    let recovered_files = (
        fs::read(first_deleted.run_dir.join("request.json")).unwrap(),
        fs::read(first_deleted.run_dir.join("results.json")).unwrap(),
    );
    fs::remove_dir_all(&first_deleted.run_dir).unwrap();
    let mut deleted_runs = vec![first_deleted];

    assert_eq!(pass_with(&fixture, &mut cursor), 1);
    let locks_before = lock_acquisitions(&fixture);
    reset_engram_verification_tick_counters();
    assert_eq!(pass_with(&fixture, &mut cursor), 0);
    let locks_backed_off_n1 = lock_acquisitions(&fixture) - locks_before;
    assert!(locks_backed_off_n1 > 0);
    assert_eq!(engram_verification_tick_counters(), (1, 0, 0));

    // Advance past N=1's initial backoff and add 2 more deleted-directory runs + 1 existing
    // non-committed-input run (N=4 total) to verify O(1) lock invariance across run counts.
    clock.advance(ENGRAM_VERIFICATION_RECORD_BACKOFF_START);
    for index in 1..3 {
        let mut run = record_run(
            &fixture,
            &format!("test-missing-dir-{index}"),
            commit_request(&fixture.root),
            commit_results(),
        );
        initiated_by(&mut run, &session);
        register(&fixture, &[&run]);
        fs::remove_dir_all(&run.run_dir).unwrap();
        deleted_runs.push(run);
    }

    // 2. Existing run directory with non-committed-input results (`Prepared::NotEligible`).
    let mut non_committed_results = commit_results();
    non_committed_results
        .as_object_mut()
        .unwrap()
        .remove("input");
    let mut not_eligible_run = record_run(
        &fixture,
        "test-existing-not-eligible",
        commit_request(&fixture.root),
        non_committed_results,
    );
    initiated_by(&mut not_eligible_run, &session);
    register(&fixture, &[&not_eligible_run]);

    // Reset cursor so all 4 start cold together (exceeding the per-tick unsettled
    // probe cap of 3): tick 1 probes at most 3, tick 2 probes the remaining 1,
    // keeping even cold-start ticks O(1) in probes and StateInner locks.
    cursor = EngramVerificationRecordCursor::default();

    let seq_before = look_seq(&fixture);
    let locks_before = lock_acquisitions(&fixture);
    reset_engram_verification_tick_counters();
    assert_eq!(pass_with(&fixture, &mut cursor), 3);
    let locks_on_cold_cap_n4 = lock_acquisitions(&fixture) - locks_before;
    assert_eq!(
        engram_verification_tick_counters(),
        (4, 3, 3),
        "cold no-signal runs must be truncated before cloning so cold ticks stay O(1) in clones and probes"
    );
    assert_eq!(look_seq(&fixture) - seq_before, 3);
    assert!(
        locks_on_cold_cap_n4 > locks_backed_off_n1,
        "probe tick must show per-run StateInner locks ({locks_on_cold_cap_n4} > {locks_backed_off_n1})"
    );
    // Second cold tick seeds backoff for the 4th run while the first 3 stay skipped.
    reset_engram_verification_tick_counters();
    assert_eq!(pass_with(&fixture, &mut cursor), 1);
    assert_eq!(engram_verification_tick_counters(), (4, 1, 1));
    {
        let inner = fixture.state.inner.lock().unwrap();
        for run in &deleted_runs {
            assert_eq!(
                inner.test_run_registrations[&run.registration.run_id].verification_record, None,
                "backoff must not mutate live registration state"
            );
        }
        assert_eq!(
            inner.test_run_registrations[&not_eligible_run.registration.run_id].verification_record,
            None
        );
    }

    // Immediate steady-state tick while backed off (N=4): 0 clones, 0 disk probes,
    // 0 look_sequence increments, and exact same O(1) StateInner lock count as N=1.
    let seq_before = look_seq(&fixture);
    let locks_before = lock_acquisitions(&fixture);
    reset_engram_verification_tick_counters();
    assert_eq!(pass_with(&fixture, &mut cursor), 0);
    let locks_during_backoff_n4 = lock_acquisitions(&fixture) - locks_before;
    assert_eq!(engram_verification_tick_counters(), (4, 0, 0));
    assert_eq!(look_seq(&fixture) - seq_before, 0);
    assert_eq!(
        locks_during_backoff_n4, locks_backed_off_n1,
        "backed-off tick must take constant O(1) StateInner locks independent of run count (N=1 vs N=4)"
    );

    // Advance by initial backoff (2 s) so all 4 become due together:
    // due retries are capped at 2 per tick (O(1) clones, O(1) probes, O(1) locks)
    // and advance round-robin across ticks.
    clock.advance(ENGRAM_VERIFICATION_RECORD_BACKOFF_START);
    let locks_before = lock_acquisitions(&fixture);
    reset_engram_verification_tick_counters();
    assert_eq!(pass_with(&fixture, &mut cursor), 2);
    let locks_due_n4 = lock_acquisitions(&fixture) - locks_before;
    assert_eq!(engram_verification_tick_counters(), (4, 2, 2));

    // Next immediate tick probes the remaining 2 due runs with the exact same O(1) cost.
    let locks_before = lock_acquisitions(&fixture);
    reset_engram_verification_tick_counters();
    assert_eq!(pass_with(&fixture, &mut cursor), 2);
    assert_eq!(lock_acquisitions(&fixture) - locks_before, locks_due_n4);
    assert_eq!(engram_verification_tick_counters(), (4, 2, 2));

    // Advance by another 2 s (less than doubled 4 s wait) -> 0 clones, 0 probes, 0 looks, O(1) locks.
    clock.advance(ENGRAM_VERIFICATION_RECORD_BACKOFF_START);
    let seq_before = look_seq(&fixture);
    let locks_before = lock_acquisitions(&fixture);
    reset_engram_verification_tick_counters();
    assert_eq!(pass_with(&fixture, &mut cursor), 0);
    assert_eq!(
        lock_acquisitions(&fixture) - locks_before,
        locks_backed_off_n1
    );
    assert_eq!(engram_verification_tick_counters(), (4, 0, 0));
    assert_eq!(look_seq(&fixture) - seq_before, 0);

    // Add 2 more deleted-directory runs (N=6 total) and verify that BOTH due ticks
    // and backed-off ticks keep the exact same O(1) probe and StateInner lock counts
    // as N=4 (independent of N).
    for index in 3..5 {
        let mut run = record_run(
            &fixture,
            &format!("test-missing-dir-{index}"),
            commit_request(&fixture.root),
            commit_results(),
        );
        initiated_by(&mut run, &session);
        register(&fixture, &[&run]);
        fs::remove_dir_all(&run.run_dir).unwrap();
        deleted_runs.push(run);
    }
    // Seed the 2 new cold runs while the 4 existing runs stay backed off.
    reset_engram_verification_tick_counters();
    assert_eq!(pass_with(&fixture, &mut cursor), 2);
    assert_eq!(engram_verification_tick_counters(), (6, 2, 2));

    // Advance past all 6 backoffs so all 6 are due together -> still capped at 2 probes
    // and exact same O(1) StateInner lock count as N=4.
    clock.advance(ENGRAM_VERIFICATION_RECORD_BACKOFF_START * 2);
    let locks_before = lock_acquisitions(&fixture);
    reset_engram_verification_tick_counters();
    assert_eq!(pass_with(&fixture, &mut cursor), 2);
    assert_eq!(
        lock_acquisitions(&fixture) - locks_before,
        locks_due_n4,
        "due retry tick must take constant O(1) StateInner locks independent of run count (N=4 vs N=6)"
    );
    assert_eq!(engram_verification_tick_counters(), (6, 2, 2));

    // A newly registered eligible run is prioritized ahead of the remaining 4 due
    // historical retries and settles immediately on the very next tick.
    let mut fresh_run = record_run(
        &fixture,
        "test-fresh-eligible-while-backed-off",
        commit_request(&fixture.root),
        commit_results(),
    );
    initiated_by(&mut fresh_run, &session);
    register(&fixture, &[&fresh_run]);
    add_launch_observation(&fixture, &fresh_run);

    transport.script(Ok(work_supported(&session)));
    transport.script(Ok(receipt_for("failed")));
    reset_engram_verification_tick_counters();
    assert_eq!(pass_with(&fixture, &mut cursor), 3);
    assert_eq!(
        engram_verification_tick_counters(),
        (7, 3, 3),
        "fresh run settles immediately alongside at most 2 bounded due historical retries"
    );
    assert!(matches!(
        fixture.state.inner.lock().unwrap().test_run_registrations[&fresh_run.registration.run_id]
            .verification_record,
        Some(TestRunVerificationAck::Settled { .. })
    ));

    // Drain the remaining 2 due retries so all 6 historical runs are backed off,
    // confirming O(1) backed-off locks at N=6 equal N=1.
    assert_eq!(pass_with(&fixture, &mut cursor), 2);
    let locks_before = lock_acquisitions(&fixture);
    reset_engram_verification_tick_counters();
    assert_eq!(pass_with(&fixture, &mut cursor), 0);
    assert_eq!(
        lock_acquisitions(&fixture) - locks_before,
        locks_backed_off_n1,
        "backed-off tick must stay constant O(1) locks at N=6"
    );
    assert_eq!(engram_verification_tick_counters(), (6, 0, 0));

    // Later recovery: if a previously missing run directory reappears on disk,
    // round-robin bounded due retries reach and settle it once backoff expires.
    let recovered = &deleted_runs[0];
    let (recovered_request, recovered_results) = recovered_files;
    fs::create_dir_all(&recovered.run_dir).unwrap();
    fs::write(recovered.run_dir.join("request.json"), recovered_request).unwrap();
    fs::write(recovered.run_dir.join("results.json"), recovered_results).unwrap();
    add_launch_observation(&fixture, recovered);
    clock.advance(ENGRAM_VERIFICATION_RECORD_BACKOFF_MAX);
    transport.script(Ok(work_supported(&session)));
    transport.script(Ok(receipt_for("failed")));
    for _ in 0..3 {
        if matches!(
            fixture.state.inner.lock().unwrap().test_run_registrations
                [&recovered.registration.run_id]
                .verification_record,
            Some(TestRunVerificationAck::Settled { .. })
        ) {
            break;
        }
        assert!(pass_with(&fixture, &mut cursor) <= 2);
    }
    assert!(matches!(
        fixture.state.inner.lock().unwrap().test_run_registrations[&recovered.registration.run_id]
            .verification_record,
        Some(TestRunVerificationAck::Settled { .. })
    ));
}

#[test]
fn waiting_bound_runs_back_off_then_recover_immediately_on_indexed_state_or_declared_terminal() {
    let mut fixture = RunFixture::new("verification-bounded-waiting-prompt-recovery");
    synchronous_persistence(&mut fixture);
    let clock = fixture.state.select_test_scripted_engram_budget_clock();
    let (session, transport) = engram_session(&fixture, true);

    // 1. Live launcher run whose results are still running (`Prepared::Waiting`).
    let mut running_results = commit_results();
    running_results["state"] = json!("running");
    running_results["exitCode"] = Value::Null;
    let mut waiting_run = record_run(
        &fixture,
        "test-waiting-live-launcher",
        commit_request(&fixture.root),
        running_results,
    );
    initiated_by(&mut waiting_run, &session);
    register(&fixture, &[&waiting_run]);
    add_launch_observation(&fixture, &waiting_run);

    // Seed matching indexed TestRunEntry in `Running` state.
    let initial_disk = TestRunDisk::read(&waiting_run.run_dir, None).unwrap();
    let initial_entry = TestRunEntry {
        summary: TestRunSummary {
            registration: TestRunRegistrationView::default(),
            run_id: waiting_run.registration.run_id.clone(),
            project_id: Some(fixture.project_id.clone()),
            worktree: test_run_display_path(&fixture.root),
            run_dir: waiting_run.registration.run_directory.clone(),
            preset: TestRunPreset::Full,
            command: None,
            command_truncated: false,
            detached: Some(false),
            state: TestRunState::Running,
            unknown_reason: None,
            interrupted: false,
            current_stage: None,
            stages: Vec::new(),
            owner_session_id: Some(session.clone()),
            notify_to: None,
            notify_session_id: None,
            started_at: None,
            ended_at: None,
            exit_code: None,
            error: None,
            detail_version: None,
        },
        disk: Arc::new(initial_disk),
        discovered_project_id: Some(fixture.project_id.clone()),
    };
    fixture
        .state
        .inner
        .lock()
        .unwrap()
        .test_runs
        .entries
        .push(initial_entry);

    // 2. Sibling permanently missing-dir run that stays backed off throughout.
    let mut missing_sibling = record_run(
        &fixture,
        "test-waiting-missing-sibling",
        commit_request(&fixture.root),
        commit_results(),
    );
    initiated_by(&mut missing_sibling, &session);
    register(&fixture, &[&missing_sibling]);
    fs::remove_dir_all(&missing_sibling.run_dir).unwrap();

    // 3. Waiting declared-native run whose `declared_terminal` is not recorded yet.
    let native_source_id: EngramSourceId = serde_json::from_value(commit_source()).unwrap();
    let native_source_owner = SourceOwnerMetadataWire::Current {
        binary_path: "engram".to_owned(),
        source_version: 1,
    };
    let mut native_request = commit_request(&fixture.root);
    native_request["input"] = json!("source_id");
    native_request["nativeSourceId"] = json!(&native_source_id);
    let mut declared_waiting = record_run(
        &fixture,
        "test-waiting-declared-native",
        native_request,
        json!({"state": "running"}),
    );
    initiated_by(&mut declared_waiting, &session);
    let (native_exec_id, native_launch_row) = launch_row(&declared_waiting);
    let native_source = DeclaredRunSource {
        root: fixture.root.clone(),
        source_id: native_source_id.clone(),
        source_owner: native_source_owner.clone(),
        measured_at: declared_waiting.registration.registered_at.clone(),
    };
    declared_waiting.registration.source_owner = Some(native_source_owner);
    declared_waiting.registration.declared_native = Some(DeclaredRunReservation {
        host_instance: fixture.state.server_instance_id.clone(),
        execution_id: native_exec_id.clone(),
        session_id: session.clone(),
        run_id: declared_waiting.registration.run_id.clone(),
        run_directory: declared_waiting.registration.run_directory.clone(),
        common_dir: declared_waiting.registration.worktree.clone(),
        request_identity: declared_waiting.registration.request_identity.clone(),
        registered_at: declared_waiting.registration.registered_at.clone(),
        source: native_source.clone(),
        declaration: EngramDeclaredBinding {
            root: fixture.root.clone(),
            entry: EngramDeclaredEntry {
                command: "cargo test".to_owned(),
                cwd: ".".to_owned(),
                artifact: "out.json".to_owned(),
                env: Vec::new(),
            },
            environment_missing: None,
            declaration_sha256: "0".repeat(64),
            declaration_bytes: 32,
            artifact_start: EngramArtifactStart::Absent,
            artifact_canonical: test_run_display_path(&fixture.root.join("out.json")),
            started: std::time::SystemTime::now(),
        },
        store: store(),
        binding: binding(),
        named: declared_waiting.registration.named_root.clone().unwrap(),
        provider_time: BTreeMap::new(),
    });
    register(&fixture, &[&declared_waiting]);
    fixture
        .state
        .inner
        .lock()
        .unwrap()
        .test_run_observations
        .insert(native_exec_id, native_launch_row);
    let native_initial_disk = TestRunDisk::read(&declared_waiting.run_dir, None).unwrap();
    fixture
        .state
        .inner
        .lock()
        .unwrap()
        .test_runs
        .entries
        .push(TestRunEntry {
            summary: TestRunSummary {
                registration: TestRunRegistrationView::default(),
                run_id: declared_waiting.registration.run_id.clone(),
                project_id: Some(fixture.project_id.clone()),
                worktree: test_run_display_path(&fixture.root),
                run_dir: declared_waiting.registration.run_directory.clone(),
                preset: TestRunPreset::Focused,
                command: None,
                command_truncated: false,
                detached: Some(false),
                state: TestRunState::Running,
                unknown_reason: None,
                interrupted: false,
                current_stage: None,
                stages: Vec::new(),
                owner_session_id: Some(session.clone()),
                notify_to: None,
                notify_session_id: None,
                started_at: None,
                ended_at: None,
                exit_code: None,
                error: None,
                detail_version: None,
            },
            disk: Arc::new(native_initial_disk),
            discovered_project_id: Some(fixture.project_id.clone()),
        });

    let mut cursor = EngramVerificationRecordCursor::default();

    // First pass probes all 3 and backs all 3 off (each left Waiting/NotEligible).
    reset_engram_verification_tick_counters();
    assert_eq!(pass_with(&fixture, &mut cursor), 3);
    assert_eq!(engram_verification_tick_counters(), (3, 3, 3));

    // Immediate next pass: 0 clones, 0 disk probes (all 3 backed off).
    reset_engram_verification_tick_counters();
    assert_eq!(pass_with(&fixture, &mut cursor), 0);
    assert_eq!(engram_verification_tick_counters(), (3, 0, 0));

    // Now the live launcher run writes terminal results and the test-run index
    // transitions it to `Failed` (0 s clock advance — still well inside backoff!).
    fs::write(
        waiting_run.run_dir.join("results.json"),
        serde_json::to_vec(&commit_results()).unwrap(),
    )
    .unwrap();
    let terminal_disk = TestRunDisk::read(&waiting_run.run_dir, None).unwrap();
    {
        let mut inner = fixture.state.inner.lock().unwrap();
        let pos = inner
            .test_runs
            .entries
            .iter()
            .position(|entry| entry.summary.run_id == waiting_run.registration.run_id)
            .unwrap();
        inner.test_runs.entries.update(pos, |entry| {
            entry.summary.state = TestRunState::Failed;
            entry.disk = Arc::new(terminal_disk);
        });
    }

    // Without advancing the clock, the launcher run clears its backoff immediately
    // and settles, while the 2 unchanged siblings remain skipped (0 clones/probes).
    transport.script(Ok(work_supported(&session)));
    transport.script(Ok(receipt_for("failed")));
    reset_engram_verification_tick_counters();
    assert_eq!(pass_with(&fixture, &mut cursor), 1);
    assert_eq!(engram_verification_tick_counters(), (3, 1, 1));
    assert!(matches!(
        fixture.state.inner.lock().unwrap().test_run_registrations
            [&waiting_run.registration.run_id]
            .verification_record,
        Some(TestRunVerificationAck::Settled { .. })
    ));

    // Follow the real observer publication order (observer.rs):
    // Step A: `declared_terminal` is recorded before terminal `results.json` is written.
    // That clears backoff immediately (0 s clock advance) while missing_sibling stays skipped;
    // because results.json is still running, the native run backs off again.
    let native_ended_at = "2026-12-14T00:00:01Z".to_owned();
    let native_terminal_results = json!({
        "runId": declared_waiting.registration.run_id,
        "state": "failed",
        "exitCode": 1,
        "started": declared_waiting.registration.registered_at,
        "ended": native_ended_at,
        "interrupted": false,
        "stages": [{
            "name": "focused",
            "state": "failed",
            "reportedSuccess": false,
            "code": 1,
            "ended": native_ended_at,
        }],
        "input": {"kind": "source_id", "source_id": native_source_id},
        "post_run": {"source_id": native_source_id},
        "nativeSourceUnavailableReason": Value::Null,
        "nativeEligible": true,
    });
    let native_results_bytes = serde_json::to_vec_pretty(&native_terminal_results).unwrap();
    let native_results_digest = file_content_hash(&native_results_bytes);
    {
        let mut inner = fixture.state.inner.lock().unwrap();
        inner
            .test_run_registrations
            .update(&declared_waiting.registration.run_id, |row| {
                row.declared_terminal = Some(DeclaredRunTerminal {
                    results_digest: native_results_digest.clone(),
                    source: Some(native_source.clone()),
                    source_refusal: None,
                    check: EngramVerificationRecordCheck {
                        stage: "focused".to_owned(),
                        check_kind: EngramVerificationRecordCheckKind::Test,
                        command: "cargo test".to_owned(),
                        check_fingerprint: "1".repeat(64),
                        started_at: None,
                        completed_at: Some(native_ended_at.clone()),
                        outcome: EngramVerificationRecordCheckOutcome::Failed,
                        summary: None,
                        refs: Vec::new(),
                        counts: None,
                    },
                    reported_success: false,
                });
            });
    }
    reset_engram_verification_tick_counters();
    assert_eq!(pass_with(&fixture, &mut cursor), 1);
    assert_eq!(engram_verification_tick_counters(), (2, 1, 1));
    assert_eq!(
        fixture.state.inner.lock().unwrap().test_run_registrations
            [&declared_waiting.registration.run_id]
            .verification_record,
        None,
        "native run remains Waiting until matching terminal results.json is written"
    );

    // Step B: observer writes matching terminal `results.json` and scanner indexes it.
    // Without advancing the clock (0 s), backoff clears immediately and the native record settles!
    fs::write(
        declared_waiting.run_dir.join("results.json"),
        &native_results_bytes,
    )
    .unwrap();
    let native_terminal_disk = TestRunDisk::read(&declared_waiting.run_dir, None).unwrap();
    {
        let mut inner = fixture.state.inner.lock().unwrap();
        let pos = inner
            .test_runs
            .entries
            .iter()
            .position(|entry| entry.summary.run_id == declared_waiting.registration.run_id)
            .unwrap();
        inner.test_runs.entries.update(pos, |entry| {
            entry.summary.state = TestRunState::Failed;
            entry.disk = Arc::new(native_terminal_disk);
        });
    }
    let native_receipt = json!({
        "operation": PRODUCER,
        "producer": PRODUCER,
        "verifications": [{ "stage": "focused", "record_id": record_id(0) }],
        "run_outcome": "failed",
    });
    transport.script(Ok(work_supported(&session)));
    transport.script(Ok(native_receipt));
    reset_engram_verification_tick_counters();
    assert_eq!(pass_with(&fixture, &mut cursor), 1);
    assert_eq!(engram_verification_tick_counters(), (2, 1, 1));
    assert!(matches!(
        fixture.state.inner.lock().unwrap().test_run_registrations
            [&declared_waiting.registration.run_id]
            .verification_record,
        Some(TestRunVerificationAck::Settled { .. })
    ));

    // Confirm backoff advances across the full clock cap without ever mutating
    // the missing sibling's registration.
    clock.advance(ENGRAM_VERIFICATION_RECORD_BACKOFF_MAX);
    reset_engram_verification_tick_counters();
    assert_eq!(pass_with(&fixture, &mut cursor), 1);
    assert_eq!(engram_verification_tick_counters(), (1, 1, 1));
    assert_eq!(
        fixture.state.inner.lock().unwrap().test_run_registrations
            [&missing_sibling.registration.run_id]
            .verification_record,
        None
    );
}

#[test]
fn actionable_runs_beat_cold_backlog_and_due_retries_never_starve_under_fresh_churn() {
    let mut fixture = RunFixture::new("verification-bounded-priority-and-retry-progress");
    synchronous_persistence(&mut fixture);
    let clock = fixture.state.select_test_scripted_engram_budget_clock();
    let (session, transport) = engram_session(&fixture, true);

    // 1. Cold-start priority: 3 lower-ID cold missing-directory runs must not
    //    consume the 3 unsettled slots ahead of a higher-ID ready terminal run.
    let mut cold_missing = Vec::new();
    let mut saved_recovery_files: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
    for index in 0..3 {
        let mut run = record_run(
            &fixture,
            &format!("test-aaa-cold-missing-{index}"),
            commit_request(&fixture.root),
            commit_results(),
        );
        initiated_by(&mut run, &session);
        register(&fixture, &[&run]);
        saved_recovery_files.push((
            fs::read(run.run_dir.join("request.json")).unwrap(),
            fs::read(run.run_dir.join("results.json")).unwrap(),
        ));
        fs::remove_dir_all(&run.run_dir).unwrap();
        cold_missing.push(run);
    }

    let mut ready_high_id = record_run(
        &fixture,
        "test-zzz-ready-terminal",
        commit_request(&fixture.root),
        commit_results(),
    );
    initiated_by(&mut ready_high_id, &session);
    register(&fixture, &[&ready_high_id]);
    add_launch_observation(&fixture, &ready_high_id);
    // Index the ready run with terminal state so it carries an actionable signal.
    let ready_disk = TestRunDisk::read(&ready_high_id.run_dir, None).unwrap();
    fixture
        .state
        .inner
        .lock()
        .unwrap()
        .test_runs
        .entries
        .push(TestRunEntry {
            summary: TestRunSummary {
                registration: TestRunRegistrationView::default(),
                run_id: ready_high_id.registration.run_id.clone(),
                project_id: Some(fixture.project_id.clone()),
                worktree: test_run_display_path(&fixture.root),
                run_dir: ready_high_id.registration.run_directory.clone(),
                preset: TestRunPreset::Full,
                command: None,
                command_truncated: false,
                detached: Some(false),
                state: TestRunState::Failed,
                unknown_reason: None,
                interrupted: false,
                current_stage: None,
                stages: Vec::new(),
                owner_session_id: Some(session.clone()),
                notify_to: None,
                notify_session_id: None,
                started_at: None,
                ended_at: None,
                exit_code: Some(1),
                error: None,
                detail_version: None,
            },
            disk: Arc::new(ready_disk),
            discovered_project_id: Some(fixture.project_id.clone()),
        });

    let mut cursor = EngramVerificationRecordCursor::default();
    transport.script(Ok(work_supported(&session)));
    transport.script(Ok(receipt_for("failed")));
    reset_engram_verification_tick_counters();
    assert_eq!(pass_with(&fixture, &mut cursor), 4);
    assert_eq!(
        engram_verification_tick_counters(),
        (4, 4, 4),
        "higher-ID actionable terminal run settles on tick 1 alongside the 3 cold misses"
    );
    assert!(matches!(
        fixture.state.inner.lock().unwrap().test_run_registrations
            [&ready_high_id.registration.run_id]
            .verification_record,
        Some(TestRunVerificationAck::Settled { .. })
    ));

    // 2. Dispatch-order proof: make backed-off `cold_missing[0]` submittable on
    //    disk (without changing its indexed disk signal, so it stays in due_retries)
    //    and register a fresh higher-ID eligible run. Both submit in the same tick,
    //    and the fresh run MUST send the first verification record.
    let (rec_req_0, rec_res_0) = &saved_recovery_files[0];
    let due_recoverable = &cold_missing[0];
    fs::create_dir_all(&due_recoverable.run_dir).unwrap();
    fs::write(due_recoverable.run_dir.join("request.json"), rec_req_0).unwrap();
    fs::write(due_recoverable.run_dir.join("results.json"), rec_res_0).unwrap();
    add_launch_observation(&fixture, due_recoverable);

    let mut fresh_order_run = record_run(
        &fixture,
        "test-zzz-fresh-before-retry",
        commit_request(&fixture.root),
        commit_results(),
    );
    initiated_by(&mut fresh_order_run, &session);
    register(&fixture, &[&fresh_order_run]);
    add_launch_observation(&fixture, &fresh_order_run);

    clock.advance(ENGRAM_VERIFICATION_RECORD_BACKOFF_START);
    let sent_before = transport.sent_records().len();
    transport.script(Ok(work_supported(&session)));
    transport.script(Ok(receipt_for("failed")));
    transport.script(Ok(work_supported(&session)));
    transport.script(Ok(receipt_for("failed")));
    assert_eq!(pass_with(&fixture, &mut cursor), 3);
    let new_records = &transport.sent_records()[sent_before..];
    assert_eq!(new_records.len(), 2, "both fresh run and due retry submit");
    assert!(
        new_records[0]
            .to_string()
            .contains(&fresh_order_run.registration.run_id),
        "fresh run must dispatch BEFORE due retry: first={:?}",
        new_records[0]
    );
    assert!(
        new_records[1]
            .to_string()
            .contains(&due_recoverable.registration.run_id),
        "due retry dispatches second: second={:?}",
        new_records[1]
    );

    // 3. Anti-starvation proof: with 3 fresh Waiting runs and an overdue
    //    recoverable retry (`cold_missing[1]`) in the same pass, the reserved
    //    retry slot lets the overdue retry run and settle without starvation
    //    while keeping total unsettled probes bounded at 3.
    let overdue_retry = &cold_missing[1];
    let (rec_req_1, rec_res_1) = &saved_recovery_files[1];
    // Drain backoff so `cold_missing[1]` is the next due retry after `last_backoff_retry`.
    clock.advance(ENGRAM_VERIFICATION_RECORD_BACKOFF_MAX);
    // Restore `cold_missing[1]` on disk (no indexed signal, so it stays in due_retries)
    // and ensure `cold_missing[2]` stays missing.
    fs::create_dir_all(&overdue_retry.run_dir).unwrap();
    fs::write(overdue_retry.run_dir.join("request.json"), rec_req_1).unwrap();
    fs::write(overdue_retry.run_dir.join("results.json"), rec_res_1).unwrap();
    add_launch_observation(&fixture, overdue_retry);
    // Point `last_backoff_retry` before `overdue_retry` so `overdue_retry` is selected first.
    cursor.last_backoff_retry = Some("test-aaa-cold-missing-0".to_owned());

    let mut running_results = commit_results();
    running_results["state"] = json!("running");
    running_results["exitCode"] = Value::Null;
    let mut fresh_waiting = Vec::new();
    for index in 0..3 {
        let mut waiting = record_run(
            &fixture,
            &format!("test-bbb-fresh-waiting-{index}"),
            commit_request(&fixture.root),
            running_results.clone(),
        );
        initiated_by(&mut waiting, &session);
        register(&fixture, &[&waiting]);
        fresh_waiting.push(waiting);
    }

    transport.script(Ok(work_supported(&session)));
    transport.script(Ok(receipt_for("failed")));
    reset_engram_verification_tick_counters();
    // 2 fresh Waiting (capped by reserved due-retry slot) + 2 due retries (1 settled + 1 missing = 3 unsettled total)
    assert_eq!(pass_with(&fixture, &mut cursor), 4);
    assert_eq!(
        engram_verification_tick_counters(),
        (5, 4, 4),
        "fresh Waiting runs leave the reserved slot so overdue recovery executes in the same tick"
    );
    assert!(matches!(
        fixture.state.inner.lock().unwrap().test_run_registrations
            [&overdue_retry.registration.run_id]
            .verification_record,
        Some(TestRunVerificationAck::Settled { .. })
    ));
    // Immediate follow-up pass without advancing the clock probes only the
    // remaining 3rd fresh Waiting run, proving `cold_missing[2]` was already
    // probed and re-backed-off during the anti-starvation pass.
    reset_engram_verification_tick_counters();
    assert_eq!(pass_with(&fixture, &mut cursor), 1);
    assert_eq!(
        engram_verification_tick_counters(),
        (4, 1, 1),
        "only the remaining unprobed fresh Waiting run is looked at; cold_missing[2] stays backed off"
    );

    // 4. Ready actionable terminal runs AND unindexed ready ColdNoSignal runs
    //    behind 2 dirty `PostRunNotClean` fresh runs are never skipped by the
    //    ColdNoSignal/DueRetry unsettled quota, AND an overdue retry still gets
    //    its reserved slot in the same pass.
    let mut dirty_results = commit_results();
    dirty_results["input"]["outcome"] = json!("dirty");
    dirty_results["input"]["eligible"] = json!(false);
    let push_indexed_failed = |run: &RecordRun| {
        let disk = TestRunDisk::read(&run.run_dir, None).unwrap();
        fixture
            .state
            .inner
            .lock()
            .unwrap()
            .test_runs
            .entries
            .push(TestRunEntry {
                summary: TestRunSummary {
                    registration: TestRunRegistrationView::default(),
                    run_id: run.registration.run_id.clone(),
                    project_id: Some(fixture.project_id.clone()),
                    worktree: test_run_display_path(&fixture.root),
                    run_dir: run.registration.run_directory.clone(),
                    preset: TestRunPreset::Full,
                    command: None,
                    command_truncated: false,
                    detached: Some(false),
                    state: TestRunState::Failed,
                    unknown_reason: None,
                    interrupted: false,
                    current_stage: None,
                    stages: Vec::new(),
                    owner_session_id: Some(session.clone()),
                    notify_to: None,
                    notify_session_id: None,
                    started_at: None,
                    ended_at: None,
                    exit_code: Some(1),
                    error: None,
                    detail_version: None,
                },
                disk: Arc::new(disk),
                discovered_project_id: Some(fixture.project_id.clone()),
            });
    };
    let mut dirty_runs = Vec::new();
    for index in 0..2 {
        let mut dirty = record_run(
            &fixture,
            &format!("test-ccc-dirty-actionable-{index}"),
            commit_request(&fixture.root),
            dirty_results.clone(),
        );
        initiated_by(&mut dirty, &session);
        register(&fixture, &[&dirty]);
        add_launch_observation(&fixture, &dirty);
        push_indexed_failed(&dirty);
        dirty_runs.push(dirty);
    }
    let mut ready_after_dirty = record_run(
        &fixture,
        "test-ddd-ready-after-dirty",
        commit_request(&fixture.root),
        commit_results(),
    );
    initiated_by(&mut ready_after_dirty, &session);
    register(&fixture, &[&ready_after_dirty]);
    add_launch_observation(&fixture, &ready_after_dirty);
    push_indexed_failed(&ready_after_dirty);

    // Unindexed ready terminal run (no TestRunEntry -> ColdNoSignal bucket):
    // must NOT be skipped when 2 ActionableFresh dirty runs miss before it.
    let mut unindexed_ready_after_dirty = record_run(
        &fixture,
        "test-ddd-unindexed-ready-after-dirty",
        commit_request(&fixture.root),
        commit_results(),
    );
    initiated_by(&mut unindexed_ready_after_dirty, &session);
    register(&fixture, &[&unindexed_ready_after_dirty]);
    add_launch_observation(&fixture, &unindexed_ready_after_dirty);

    // Restore `cold_missing[2]` on disk and make it due again so the indexed
    // ready run, the unindexed ColdNoSignal ready run behind 2 dirty
    // PostRunNotClean runs, AND the overdue retry all settle in the same pass.
    let overdue_after_dirty = &cold_missing[2];
    let (rec_req_2, rec_res_2) = &saved_recovery_files[2];
    fs::create_dir_all(&overdue_after_dirty.run_dir).unwrap();
    fs::write(overdue_after_dirty.run_dir.join("request.json"), rec_req_2).unwrap();
    fs::write(overdue_after_dirty.run_dir.join("results.json"), rec_res_2).unwrap();
    add_launch_observation(&fixture, overdue_after_dirty);
    // Point cursors so dirty_runs[0..2] precede ready_after_dirty, and cold_missing[2]
    // is the first due retry selected.
    cursor.last = Some("test-bbb".to_owned());
    cursor.last_backoff_retry = Some("test-aaa-cold-missing-1".to_owned());
    clock.advance(ENGRAM_VERIFICATION_RECORD_BACKOFF_MAX);

    transport.script(Ok(work_supported(&session)));
    transport.script(Ok(receipt_for("failed")));
    transport.script(Ok(work_supported(&session)));
    transport.script(Ok(receipt_for("failed")));
    transport.script(Ok(work_supported(&session)));
    transport.script(Ok(receipt_for("failed")));
    assert_eq!(pass_with(&fixture, &mut cursor), 6);
    {
        let inner = fixture.state.inner.lock().unwrap();
        assert!(
            matches!(
                inner.test_run_registrations[&ready_after_dirty.registration.run_id]
                    .verification_record,
                Some(TestRunVerificationAck::Settled { .. })
            ),
            "ready actionable terminal run behind 2 dirty PostRunNotClean runs must still settle in the same pass"
        );
        assert!(
            matches!(
                inner.test_run_registrations[&unindexed_ready_after_dirty.registration.run_id]
                    .verification_record,
                Some(TestRunVerificationAck::Settled { .. })
            ),
            "unindexed ready ColdNoSignal run behind 2 dirty ActionableFresh runs must not be starved by ActionableFresh misses"
        );
        assert!(
            matches!(
                inner.test_run_registrations[&overdue_after_dirty.registration.run_id]
                    .verification_record,
                Some(TestRunVerificationAck::Settled { .. })
            ),
            "overdue retry must still settle in its reserved slot alongside 2 dirty actionable runs"
        );
    }
    assert!(
        cursor
            .backoff
            .contains_key(&dirty_runs[0].registration.run_id)
            && cursor
                .backoff
                .contains_key(&dirty_runs[1].registration.run_id),
        "dirty PostRunNotClean runs immediately enter backoff for future ticks"
    );

    // 5. Deadline-limited owed-retry carry: when a fresh actionable run spends the
    //    entire pass deadline and skips an overdue recoverable retry, `due_retry_owed`
    //    carries over so the next pass admits the overdue retry FIRST even when
    //    another fresh actionable run is ready, then returns to fresh-first order.
    let mut deadline_retry = record_run(
        &fixture,
        "test-eee-overdue-retry",
        commit_request(&fixture.root),
        commit_results(),
    );
    initiated_by(&mut deadline_retry, &session);
    register(&fixture, &[&deadline_retry]);
    let saved_retry_req = fs::read(deadline_retry.run_dir.join("request.json")).unwrap();
    let saved_retry_res = fs::read(deadline_retry.run_dir.join("results.json")).unwrap();
    fs::remove_dir_all(&deadline_retry.run_dir).unwrap();
    // Put `deadline_retry` into backoff via a single missing-directory look.
    cursor.last_cold = Some("test-ddd".to_owned());
    assert!(pass_with(&fixture, &mut cursor) >= 1);
    assert!(
        cursor
            .backoff
            .contains_key(&deadline_retry.registration.run_id)
    );
    // Restore `deadline_retry` on disk (no indexed signal, so it stays in due_retries)
    // and expire its backoff.
    fs::create_dir_all(&deadline_retry.run_dir).unwrap();
    fs::write(
        deadline_retry.run_dir.join("request.json"),
        &saved_retry_req,
    )
    .unwrap();
    fs::write(
        deadline_retry.run_dir.join("results.json"),
        &saved_retry_res,
    )
    .unwrap();
    add_launch_observation(&fixture, &deadline_retry);
    clock.advance(ENGRAM_VERIFICATION_RECORD_BACKOFF_MAX);
    cursor.last_backoff_retry = Some("test-ddd".to_owned());

    // Register a fresh actionable run whose Engram send spends the full pass deadline.
    let mut slow_fresh = record_run(
        &fixture,
        "test-fff-slow-fresh",
        commit_request(&fixture.root),
        commit_results(),
    );
    initiated_by(&mut slow_fresh, &session);
    register(&fixture, &[&slow_fresh]);
    add_launch_observation(&fixture, &slow_fresh);
    push_indexed_failed(&slow_fresh);
    {
        let clock = clock.clone();
        *transport.observe.lock().unwrap() =
            Some(Box::new(move |request: &EngramControlRequest| {
                if let EngramControlRequest::VerificationRecord { operation_key, .. } = request
                    && operation_key == "termal-run:test-fff-slow-fresh"
                {
                    clock.advance(ENGRAM_VERIFICATION_RECORD_TICK_BUDGET);
                }
            }));
    }
    transport.script(Ok(work_supported(&session)));
    transport.script(Ok(receipt_for("failed")));
    assert_eq!(
        pass_with(&fixture, &mut cursor),
        1,
        "slow fresh run spends pass 1 before reaching due retries"
    );
    assert!(
        fixture.state.inner.lock().unwrap().test_run_registrations
            [&deadline_retry.registration.run_id]
            .verification_record
            .is_none(),
        "overdue retry was not reached during the deadline-exhausted pass"
    );

    // Clear the clock-spending hook and add a brand-new fresh actionable run before
    // pass 2. Because the prior pass skipped all due retries at the deadline,
    // `deadline_retry` must dispatch FIRST ahead of new fresh work.
    *transport.observe.lock().unwrap() = None;
    let mut second_fresh = record_run(
        &fixture,
        "test-ggg-second-fresh",
        commit_request(&fixture.root),
        commit_results(),
    );
    initiated_by(&mut second_fresh, &session);
    register(&fixture, &[&second_fresh]);
    add_launch_observation(&fixture, &second_fresh);
    push_indexed_failed(&second_fresh);

    let sent_before_owed = transport.sent_records().len();
    transport.script(Ok(work_supported(&session)));
    transport.script(Ok(receipt_for("failed")));
    transport.script(Ok(work_supported(&session)));
    transport.script(Ok(receipt_for("failed")));
    assert!(pass_with(&fixture, &mut cursor) >= 2);
    let owed_records = &transport.sent_records()[sent_before_owed..];
    assert_eq!(owed_records.len(), 2);
    assert!(
        owed_records[0]
            .to_string()
            .contains(&deadline_retry.registration.run_id),
        "owed due retry must dispatch FIRST on the next pass ahead of new fresh work: first={:?}",
        owed_records[0]
    );
    assert!(
        owed_records[1]
            .to_string()
            .contains(&second_fresh.registration.run_id),
        "fresh actionable run dispatches immediately after the owed retry: second={:?}",
        owed_records[1]
    );

    // Pass 3 proves normal fresh-first dispatch order is restored once the owed
    // due retry has made progress (no private cursor field assertion needed).
    // Pass 2 advanced the due-retry cursor to `fresh_waiting[0]`, so
    // `fresh_waiting[1]` is the next due retry selected on pass 3.
    let recovered_waiting = &fresh_waiting[1];
    fs::write(
        recovered_waiting.run_dir.join("results.json"),
        serde_json::to_vec(&commit_results()).unwrap(),
    )
    .unwrap();
    add_launch_observation(&fixture, recovered_waiting);
    clock.advance(ENGRAM_VERIFICATION_RECORD_BACKOFF_MAX);

    let mut third_fresh = record_run(
        &fixture,
        "test-hhh-third-fresh",
        commit_request(&fixture.root),
        commit_results(),
    );
    initiated_by(&mut third_fresh, &session);
    register(&fixture, &[&third_fresh]);
    add_launch_observation(&fixture, &third_fresh);
    push_indexed_failed(&third_fresh);

    let sent_before_restored = transport.sent_records().len();
    transport.script(Ok(work_supported(&session)));
    transport.script(Ok(receipt_for("failed")));
    transport.script(Ok(work_supported(&session)));
    transport.script(Ok(receipt_for("failed")));
    assert!(pass_with(&fixture, &mut cursor) >= 2);
    let restored_records = &transport.sent_records()[sent_before_restored..];
    assert_eq!(restored_records.len(), 2);
    assert!(
        restored_records[0]
            .to_string()
            .contains(&third_fresh.registration.run_id),
        "fresh-first order must resume once an owed due retry makes progress: first={:?}",
        restored_records[0]
    );
    assert!(
        restored_records[1]
            .to_string()
            .contains(&recovered_waiting.registration.run_id),
        "due retry dispatches second after normal fresh-first order resumes: second={:?}",
        restored_records[1]
    );
}
