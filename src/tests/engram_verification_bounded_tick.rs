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
