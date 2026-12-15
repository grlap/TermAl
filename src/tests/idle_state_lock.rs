//! Owns idle history projection cost witnesses; no live-store inputs or latency thresholds.
use super::*;

#[path = "test_run_lifecycle_lock.rs"]
mod lifecycle_lock;

fn populated_history(count: usize) -> RunFixture {
    let fixture = RunFixture::new("idle-history-projection");
    let session = create_test_project_session(
        &fixture.state,
        Agent::Codex,
        &fixture.project_id,
        &fixture.root,
    );
    fixture.state.note_engram_command_started(
        &session,
        &EngramObservationProvenance::Ambient,
        "seed-observation",
        Some("cargo test"),
        Some(&fixture.root.to_string_lossy()),
    );
    let directory = write_run(
        &fixture.runs_dir(),
        "test-seed",
        full_request(&fixture.root, "2026-10-25T00:00:00Z"),
        Some(passed_results()),
    );
    let disk = TestRunDisk::read(&directory, None).unwrap();
    let mut inner = fixture.state.inner.lock().unwrap();
    let observation = inner.test_run_observations.values().next().unwrap().clone();
    inner.test_run_observations.clear();
    // Build a history population in memory; avoid N fixture commits or files.
    for ordinal in 0..count {
        let mut disk = disk.clone();
        disk.run_id = format!("test-history-{ordinal:04}");
        disk.owner = Some(session.clone());
        disk.set_run_dir(fixture.runs_dir().join(&disk.run_id));
        let mut summary = test_run_summary(
            &inner,
            &TestRunScanned {
                disk: Arc::new(disk.clone()),
                state: TestRunState::Passed,
                unknown_reason: None,
                project_id: Some(fixture.project_id.clone()),
            },
        );
        summary.registration.restart_would_void_evidence = None;
        inner.test_runs.entries.push(TestRunEntry {
            summary,
            disk: Arc::new(disk.clone()),
            discovered_project_id: Some(fixture.project_id.clone()),
        });
        let mut row = observation.clone();
        row.execution_id = format!("observed-history-{ordinal:04}");
        row.summary.run_id = row.execution_id.clone();
        row.artifact = Some(TestRunObservedArtifact {
            run_id: disk.run_id,
            run_directory: test_run_display_path(&disk.run_dir),
            request_identity: disk.request_identity,
            terminal_digest: None,
        });
        inner
            .test_run_observations
            .insert(row.execution_id.clone(), row);
    }
    drop(inner);
    fixture
}

fn registered_history(count: usize) -> RunFixture {
    let fixture = populated_history(count);
    let mut inner = fixture.state.inner.lock().unwrap();
    for ordinal in 0..count {
        let execution = format!("observed-history-{ordinal:04}");
        let registration = inner.test_runs.entries.update(ordinal, |entry| {
            let disk = Arc::make_mut(&mut entry.disk);
            disk.locator_identity = Some(format!("fixture-locator-{ordinal}"));
            TestRunRegistration {
                causal_binding: None,
                typed_launch_admitted: false,
                run_id: disk.run_id.clone(),
                native_origin: None,
                native_completion: None,
                native_completion_refusal: None,
                source_owner: None,
                project_id: Some(fixture.project_id.clone()),
                run_directory: test_run_display_path(&disk.run_dir),
                locator_identity: disk.locator_identity.clone(),
                worktree: disk.worktree.clone(),
                request_identity: disk.request_identity.clone().unwrap(),
                initiating_session_id: disk.owner.clone().unwrap(),
                owning_session_id: disk.owner.clone().unwrap(),
                creator_pid: disk.creator_pid,
                registered_at: "2026-10-25T00:00:00Z".to_owned(),
                started_at: disk.started_at.clone(),
                preset: disk.preset,
                detached: disk.detached,
                stage_names: Vec::new(),
                declared: None,
                declared_native: None,
                declared_terminal: None,
                work_binding: None,
                named_root: None,
                authority_store: None,
                validated_unbound: true,
                monitoring_interrupted_at: None,
                verification_record: None,
                retired_check_disposition: None,
                settlement_notice_undelivered: false,
            }
        });
        let mut row = inner.test_run_observations.get_mut(&execution).unwrap();
        row.runtime_identity = Some("fixture-original-runtime".to_owned());
        row.validated_unbound = true;
        row.summary.state = TestRunState::Passed;
        row.summary.ended_at = Some("2026-10-25T00:01:00Z".to_owned());
        row.summary.exit_code = Some(0);
        row.final_unbound_proof = Some(TestRunFinalUnboundProof {
            version: 1,
            terminal_identity: test_run_final_unbound_identity(&row).unwrap(),
        });
        drop(row);
        inner.test_runs.observations_durable.insert(execution);
        inner
            .test_runs
            .registered
            .insert(registration.run_id.clone());
        inner
            .test_run_registrations
            .insert(registration.run_id.clone(), registration);
    }
    drop(inner);
    fixture
}

#[test]
fn idle_history_registered_projection_counts_registration_candidates_too() {
    let fixture = registered_history(256);
    let inner = fixture.state.inner.lock().unwrap();
    let (runs, visits) = measure("registered_history_projection", || {
        test_run_full_summaries_locked(&inner)
    });
    assert_eq!(runs.len(), 256);
    assert!(
        runs.iter()
            .all(|run| run.project_id.as_ref() == Some(&fixture.project_id)
                && run.registration.registration_state.as_deref() == Some("registered")
                && run.registration.restart_would_void_evidence == Some(false))
    );
    assert!(
        visits <= 3 * 256,
        "including registration/project attribution, one cut must stay linear: {visits}"
    );
    let projection = TestRunProjection::new(&inner);
    let (scanned, visits) = measure("registered_scanner_projection", || {
        inner
            .test_runs
            .entries
            .iter()
            .map(|entry| {
                test_run_summary_from_observations(
                    &inner,
                    &TestRunScanned {
                        disk: entry.disk.clone(),
                        state: TestRunState::Passed,
                        unknown_reason: None,
                        project_id: Some(fixture.project_id.clone()),
                    },
                    projection
                        .observations(&entry.summary.run_id)
                        .iter()
                        .copied(),
                )
            })
            .collect::<Vec<_>>()
    });
    assert_eq!(scanned, runs);
    assert!(
        visits <= 3 * 256,
        "scanner project attribution must stay indexed: {visits}"
    );
}

fn measure<T>(label: &str, action: impl FnOnce() -> T) -> (T, usize) {
    TEST_TEST_RUN_ASSOCIATION_VISITS.with(|count| count.set(0));
    let started = std::time::Instant::now();
    let value = action();
    let visits = TEST_TEST_RUN_ASSOCIATION_VISITS.with(|count| count.get());
    eprintln!(
        "idle_history_profile phase={label} elapsed_us={} association_visits={visits}",
        started.elapsed().as_micros()
    );
    (value, visits)
}

#[test]
#[ignore = "diagnostic runtime probe, run explicitly with --ignored --nocapture"]
fn terminal_retention_rescan_cold_and_idle_probe() {
    const HISTORY: usize = 48;
    const IDLE_SCANS: usize = 3;
    let fixture = RunFixture::new("terminal-retention-rescan-probe");
    let session = create_test_project_session(
        &fixture.state,
        Agent::Codex,
        &fixture.project_id,
        &fixture.root,
    );
    fixture.state.note_engram_command_started(
        &session,
        &EngramObservationProvenance::Ambient,
        "terminal-retention-probe",
        Some("cargo test"),
        Some(&test_run_display_path(&fixture.root)),
    );
    let mut request = full_request(&fixture.root, "2026-09-25T10:00:00.000Z");
    request["owner"] = json!(session);
    let results = passed_results();
    let ended = results["ended"].as_str().unwrap();
    {
        let mut inner = fixture.state.inner.lock().unwrap();
        assert!(inner.test_runs.entries.is_empty());
        let template = inner.test_run_observations.values().next().unwrap().clone();
        inner.test_run_observations.clear();
        for ordinal in 0..HISTORY {
            let run_id = format!("test-probe-{ordinal:04}");
            let directory = write_run(
                &fixture.runs_dir(),
                &run_id,
                request.clone(),
                Some(results.clone()),
            );
            let disk = TestRunDisk::read(&directory, None).unwrap();
            let execution_id = format!("observed-probe-{ordinal:04}");
            let mut row = template.clone();
            row.execution_id = execution_id.clone();
            row.summary.run_id = execution_id.clone();
            row.tool_identity = sha256_hex(execution_id.as_bytes());
            row.artifact = Some(TestRunObservedArtifact {
                run_id,
                run_directory: test_run_display_path(&disk.run_dir),
                request_identity: Some(disk.request_identity.expect("fixture request identity")),
                terminal_digest: None,
            });
            // One exact observation remains unfinished at the cold scan.
            if ordinal != 0 {
                row.summary.state = TestRunState::Passed;
                row.summary.ended_at = Some(ended.to_owned());
                row.summary.exit_code = Some(0);
            }
            inner.test_run_observations.insert(execution_id, row);
        }
    }

    // Advance the scheduling input without sleeping. The scan and all its
    // lock phases still use the real implementation and monotonic clock.
    let mut active = false;
    let mut since_last_scan = None;
    for scan in 0..=IDLE_SCANS {
        let origin = test_run_rescan_origin(active, since_last_scan, || false).unwrap();
        TEST_TEST_RUN_TERMINAL_RETENTION_ENTRIES.with(|count| count.set(0));
        TEST_TEST_RUN_TERMINAL_RETENTION_ROWS.with(|count| count.set(0));
        TEST_TEST_RUN_TERMINAL_RETENTION_VISITS.with(|count| count.set(0));
        TEST_TEST_RUN_ASSOCIATION_VISITS.with(|count| count.set(0));
        active = fixture.state.refresh_test_runs_from(origin);
        assert!(!active);
        since_last_scan = Some(TEST_RUN_IDLE_RESCAN_INTERVAL);

        let (traces, _) = fixture.state.test_run_phase_traces.recent_rescans(1);
        let trace = &traces[0];
        assert!(trace.completed && !trace.truncated);
        let rescan = trace.rescan.as_ref().expect("rescan work counts");
        assert_eq!(rescan.origin, origin);
        assert_eq!(rescan.scanned, HISTORY);
        assert_eq!(rescan.indexed_before, if scan == 0 { 0 } else { HISTORY });
        assert_eq!(rescan.observations, HISTORY);
        let micros = |phase| {
            trace
                .phases
                .iter()
                .find(|point| point.phase == phase)
                .unwrap_or_else(|| panic!("missing rescan phase {phase}"))
                .monotonic_micros
        };
        let entries = TEST_TEST_RUN_TERMINAL_RETENTION_ENTRIES.with(|count| count.get());
        let rows = TEST_TEST_RUN_TERMINAL_RETENTION_ROWS.with(|count| count.get());
        let visits = TEST_TEST_RUN_TERMINAL_RETENTION_VISITS.with(|count| count.get());
        let expected = if scan == 0 { 1 } else { 0 };
        assert_eq!((entries, rows, visits), (expected, expected, expected));
        eprintln!(
            "terminal_retention_rescan_probe {}",
            json!({
                "scan": scan,
                "fixtureRunCount": HISTORY,
                "commitWaitUs": micros("commit_acquired") - micros("commit_requested"),
                "commitHoldUs": micros("commit_released") - micros("commit_acquired"),
                "terminalRetentionUs": micros("terminals_retained") - micros("index_installed"),
                "retentionEntries": entries,
                "retentionRows": rows,
                "retentionMatchesAttempted": visits,
                "wholeScanAssociationVisits": TEST_TEST_RUN_ASSOCIATION_VISITS.with(|count| count.get()),
                "trace": trace,
            })
        );
    }
    let inner = fixture.state.inner.lock().unwrap();
    let settled = &inner.test_run_observations["observed-probe-0000"];
    assert_eq!(settled.summary.ended_at.as_deref(), Some(ended));
    assert!(settled.artifact.as_ref().unwrap().terminal_digest.is_some());
}

#[test]
fn terminal_retention_skips_unrelated_completed_history() {
    let visits = |count| {
        let fixture = populated_history(count);
        let mut inner = fixture.state.inner.lock().unwrap();
        inner.test_run_observations.for_each_mut(|row| {
            row.summary.state = TestRunState::Passed;
            row.summary.ended_at = Some("2026-10-25T00:01:00Z".to_owned());
            row.summary.exit_code = Some(0);
        });
        let before = inner.test_run_observations.clone();
        TEST_TEST_RUN_TERMINAL_RETENTION_VISITS.with(|count| count.set(0));
        TEST_TEST_RUN_TERMINAL_RETENTION_ROWS.with(|count| count.set(0));
        TEST_TEST_RUN_TERMINAL_RETENTION_ENTRIES.with(|count| count.set(0));
        TEST_TEST_RUN_PROJECTION_WORK.with(|count| count.set((0, 0, 0)));
        TEST_TEST_RUN_ASSOCIATION_VISITS.with(|count| count.set(0));
        fixture
            .state
            .retain_test_command_artifact_terminals_locked(&mut inner);
        let visited = TEST_TEST_RUN_TERMINAL_RETENTION_VISITS.with(|count| count.get());
        let inspected = TEST_TEST_RUN_TERMINAL_RETENTION_ROWS.with(|count| count.get());
        let entries = TEST_TEST_RUN_TERMINAL_RETENTION_ENTRIES.with(|count| count.get());
        let preparation = TEST_TEST_RUN_PROJECTION_WORK.with(|count| count.get());
        assert_eq!(inner.test_run_observations, before);
        assert_eq!(
            preparation,
            (0, 0, 0),
            "retention needs no history projection"
        );
        assert_eq!(
            (entries, inspected),
            (0, 0),
            "settled history adds no entry or observation visits"
        );
        assert_eq!(
            TEST_TEST_RUN_ASSOCIATION_VISITS.with(|count| count.get()),
            0
        );
        eprintln!(
            "terminal_retention_profile completed_history={count} preparation={preparation:?} inspected_entries={entries} inspected_rows={inspected} unfinished_candidates={visited}"
        );
        visited
    };
    let small = visits(1);
    let large = visits(64);
    assert_eq!(
        large, small,
        "unrelated completed history must not add candidates"
    );
    assert_eq!(
        large, 0,
        "an unchanged completed population needs no retention matching"
    );
}

#[test]
fn terminal_retention_matches_only_the_unfinished_exact_association() {
    for count in [1, 65] {
        let mut fixture = populated_history(count);
        // Keep actual observation persistence queued, without acknowledging it.
        let (persist_tx, _persist_rx) = mpsc::channel();
        fixture.state.persist_tx = persist_tx;
        let mut inner = fixture.state.inner.lock().unwrap();
        let id = "observed-history-0000";
        inner.test_run_observations.for_each_mut(|row| {
            if row.execution_id != id {
                row.summary.ended_at = Some("2026-10-25T00:01:00Z".to_owned());
                row.summary.state = TestRunState::Passed;
            }
        });
        let before = inner.test_run_observations.clone();
        let terminal = inner
            .test_runs
            .entries
            .iter()
            .next()
            .unwrap()
            .summary
            .clone();
        assert!(before[id].summary.ended_at.is_none());
        assert!(test_run_observation_matches_run(
            &inner,
            &terminal,
            Some(&inner.test_runs.entries.iter().next().unwrap().disk),
            &before[id]
        ));
        TEST_TEST_RUN_TERMINAL_RETENTION_VISITS.with(|count| count.set(0));
        TEST_TEST_RUN_TERMINAL_RETENTION_ENTRIES.with(|count| count.set(0));
        fixture
            .state
            .retain_test_command_artifact_terminals_locked(&mut inner);
        assert_eq!(
            TEST_TEST_RUN_TERMINAL_RETENTION_VISITS.with(|count| count.get()),
            1
        );
        assert_eq!(
            TEST_TEST_RUN_TERMINAL_RETENTION_ENTRIES.with(|count| count.get()),
            1
        );
        let after = &inner.test_run_observations[id];
        assert_eq!(after.execution_id, before[id].execution_id);
        assert_eq!(after.summary.run_id, before[id].summary.run_id);
        assert_eq!(
            after.summary.owner_session_id,
            before[id].summary.owner_session_id
        );
        assert_eq!(after.runtime_identity, before[id].runtime_identity);
        assert_eq!(after.tool_identity, before[id].tool_identity);
        assert_eq!(after.work_binding, before[id].work_binding);
        assert_eq!(after.source_root, before[id].source_root);
        assert_eq!(after.final_unbound_proof, before[id].final_unbound_proof);
        assert_eq!(after.summary.state, terminal.state);
        assert_eq!(after.summary.ended_at, terminal.ended_at);
        assert_eq!(after.summary.detail_version, terminal.detail_version);
        assert_eq!(
            after.artifact.as_ref().unwrap().terminal_digest.as_deref(),
            terminal
                .detail_version
                .as_deref()
                .and_then(|version| version.strip_prefix("sha256:"))
        );
        for (other_id, row) in &before {
            if other_id != id {
                assert_eq!(inner.test_run_observations.get(other_id), Some(row));
            }
        }
        assert!(!inner.test_runs.observations_durable.contains(id));
        assert!(
            inner
                .test_runs
                .observation_persistence
                .0
                .lock()
                .unwrap()
                .contains_key(id)
        );
        TEST_TEST_RUN_TERMINAL_RETENTION_VISITS.with(|count| count.set(0));
        fixture
            .state
            .retain_test_command_artifact_terminals_locked(&mut inner);
        assert_eq!(
            TEST_TEST_RUN_TERMINAL_RETENTION_VISITS.with(|count| count.get()),
            0
        );
    }
}

#[test]
fn terminal_retention_refuses_wrong_identity_and_preserves_native_terminal_proof() {
    for mismatch in ["owner", "worktree", "directory", "request", "run", "digest"] {
        let fixture = populated_history(1);
        let mut inner = fixture.state.inner.lock().unwrap();
        let first = inner.test_run_observations.keys().next().unwrap().clone();
        let mut row = inner.test_run_observations.get_mut(&first).unwrap();
        match mismatch {
            "owner" => row.summary.owner_session_id = Some("another-owner".to_owned()),
            "worktree" => row.summary.worktree.push_str("-another-worktree"),
            "directory" => row
                .artifact
                .as_mut()
                .unwrap()
                .run_directory
                .push_str("-another-directory"),
            "request" => {
                row.artifact.as_mut().unwrap().request_identity = Some("another-request".to_owned())
            }
            "run" => row
                .artifact
                .as_mut()
                .unwrap()
                .run_id
                .push_str("-another-run"),
            "digest" => {
                row.artifact.as_mut().unwrap().terminal_digest = Some("another-digest".to_owned())
            }
            _ => unreachable!(),
        }
        drop(row);
        let before = inner.test_run_observations.clone();
        fixture
            .state
            .retain_test_command_artifact_terminals_locked(&mut inner);
        assert_eq!(inner.test_run_observations, before, "mismatch: {mismatch}");
    }
    let fixture = registered_history(1);
    let mut inner = fixture.state.inner.lock().unwrap();
    let before = inner.test_run_observations.clone();
    assert!(before.values().all(|row| row.final_unbound_proof.is_some()));
    fixture
        .state
        .retain_test_command_artifact_terminals_locked(&mut inner);
    assert_eq!(inner.test_run_observations, before);
}

#[test]
fn terminal_retention_failed_persistence_keeps_fact_for_explicit_writer_retry() {
    let mut fixture = populated_history(1);
    let original_path = fixture.state.persistence_path.clone();
    fixture.state.persistence_path = Arc::new(fixture.root.clone());
    let mut inner = fixture.state.inner.lock().unwrap();
    let id = "observed-history-0000";
    fixture
        .state
        .retain_test_command_artifact_terminals_locked(&mut inner);
    let retained = inner.test_run_observations[id].clone();
    assert_eq!(retained.summary.state, TestRunState::Passed);
    assert!(retained.summary.ended_at.is_some());
    assert!(inner.test_runs.observations_failed.contains(id));
    assert!(!inner.test_runs.observations_durable.contains(id));
    drop(inner);
    fixture.state.persistence_path = original_path;
    let mut inner = fixture.state.inner.lock().unwrap();
    fixture
        .state
        .persist_test_command_observation_locked(&mut inner, retained.clone());
    assert_eq!(inner.test_run_observations[id], retained);
    assert!(!inner.test_runs.observations_failed.contains(id));
    assert!(inner.test_runs.observations_durable.contains(id));
}

#[test]
fn terminal_retention_keeps_a_missing_origin_diagnostic_without_revisiting_it() {
    let fixture = registered_history(1);
    let mut inner = fixture.state.inner.lock().unwrap();
    let run_id = inner
        .test_runs
        .entries
        .iter()
        .next()
        .unwrap()
        .summary
        .run_id
        .clone();
    assert!(
        inner.test_run_registrations[&run_id]
            .native_completion_refusal
            .is_none()
    );
    fixture
        .state
        .retain_test_command_artifact_terminals_locked(&mut inner);
    let registered = &inner.test_run_registrations[&run_id];
    assert!(registered.native_completion.is_none());
    let refusal = registered
        .native_completion_refusal
        .clone()
        .expect("missing origin diagnosed");
    assert_eq!(
        refusal
            .observed
            .get(&TestRunNativeCompletionFact::NativeOriginPresent),
        Some(&false)
    );
    TEST_TEST_RUN_TERMINAL_RETENTION_ENTRIES.with(|count| count.set(0));
    fixture
        .state
        .retain_test_command_artifact_terminals_locked(&mut inner);
    assert_eq!(
        TEST_TEST_RUN_TERMINAL_RETENTION_ENTRIES.with(|count| count.get()),
        0
    );
    assert_eq!(
        inner.test_run_registrations[&run_id]
            .native_completion_refusal
            .as_ref(),
        Some(&refusal)
    );
    drop(inner);
    let saved = load_state(fixture.state.persistence_path.as_path())
        .unwrap()
        .unwrap();
    assert_eq!(
        saved.test_run_registrations[&run_id]
            .native_completion_refusal
            .as_ref(),
        Some(&refusal)
    );
    assert!(
        saved
            .test_run_registrations
            .index()
            .pending_native_runs()
            .next()
            .is_none()
    );
}

#[test]
fn terminal_retention_does_not_redirect_a_miskeyed_registration() {
    let fixture = registered_history(2);
    let mut inner = fixture.state.inner.lock().unwrap();
    let key = "test-history-0000";
    let other = "test-history-0001";
    // The other registration's own terminal isn't indexed in this cut.
    inner.test_runs.entries.remove(1);
    inner
        .test_run_registrations
        .update(key, |row| row.run_id = other.to_owned());
    let before = inner.test_run_registrations[key].clone();
    let other_before = inner.test_run_registrations[other].clone();
    fixture
        .state
        .retain_test_command_artifact_terminals_locked(&mut inner);
    assert_eq!(inner.test_run_registrations[key], before);
    assert_eq!(inner.test_run_registrations[other], other_before);
}

#[test]
fn idle_history_profile_and_projection_has_no_cartesian_association_scan() {
    let mut fixture = populated_history(1024);
    // Production-style queued persistence/broadcast: do not profile the test
    // fixture's disconnected-worker synchronous SQLite/JSON fallback.
    let (persist_tx, _persist_rx) = mpsc::channel();
    fixture.state.persist_tx = persist_tx;
    fixture.state.state_broadcast_mailbox = Some(Arc::new(StateBroadcastMailbox::default()));
    let (summary, visits) = {
        let mut inner = fixture.state.inner.lock().unwrap();
        measure("commit_housekeeping", || {
            inner.retain_hidden_source_observation_sessions()
        });
        measure("revision_persist_enqueue", || {
            fixture
                .state
                .bump_revision_and_persist_locked(&mut inner)
                .unwrap()
        });
        measure("immutable_snapshot", || {
            fixture.state.immutable_state_snapshot_locked(&inner)
        });
        measure("history_projection", || test_run_summaries_locked(&inner))
    };
    assert_eq!(summary.len(), 1024);
    assert!(
        visits <= 1024 * 2,
        "one exact artifact association per run must not visit the entire history per artifact: {visits}"
    );
}

#[test]
fn idle_history_compaction_tick_does_not_reproject_unchanged_history() {
    let fixture = populated_history(256);
    // A scan has already considered this unchanged history. No persistence
    // completions or newly eligible rows exist on subsequent idle ticks.
    fixture.state.step_test_run_compaction();
    let (_, visits) = measure("unchanged_compaction_tick", || {
        fixture.state.step_test_run_compaction()
    });
    assert_eq!(
        visits, 0,
        "idle compaction must not reconstruct every historical summary"
    );
    // Another subsystem's commit moves the revision but reports no test-run
    // change: the step leaves selection to the next rescan.
    fixture.state.inner.lock().unwrap().revision += 1;
    let (_, visits) = measure("unrelated_revision_compaction_tick", || {
        fixture.state.step_test_run_compaction()
    });
    assert_eq!(
        visits, 0,
        "an unrelated revision must not reconstruct every historical summary"
    );
    // A writer that changed selection inputs asks for a fresh selection.
    fixture
        .state
        .inner
        .lock()
        .unwrap()
        .test_runs
        .compaction_examined_revision = None;
    let (_, visits) = measure("requested_compaction_tick", || {
        fixture.state.step_test_run_compaction()
    });
    assert!(
        visits > 0,
        "a requested selection rechecks eligibility rather than reuse old safety"
    );
    let (_, visits) = measure("idle_again_compaction_tick", || {
        fixture.state.step_test_run_compaction()
    });
    assert_eq!(visits, 0);
}

// Installed compacted history beside `count` indexed runs, as on a host whose
// older runs were compacted: three compacted identities per indexed run, and
// eight pending waits on indexed runs.
fn compacted_history(count: usize) -> RunFixture {
    let fixture = populated_history(count);
    let mut inner = fixture.state.inner.lock().unwrap();
    let template = inner.test_runs.entries.iter().next().unwrap().clone();
    for ordinal in 0..count * 3 {
        let mut summary = template.summary.clone();
        summary.run_id = format!("test-compacted-{ordinal:05}");
        summary.run_dir = test_run_display_path(&fixture.runs_dir().join(&summary.run_id));
        let id = summary.run_id.clone();
        inner.test_run_compacted.insert(
            id.clone(),
            TestRunCompacted {
                compacted: true,
                request_identity: None,
                request_stamp: template.disk.request_stamp,
                results_stamp: template.disk.results_stamp,
                registration: None,
                observations: Vec::new(),
                artifact_unavailable: false,
                artifact_conflict: false,
                summary: test_run_minimal_summary(summary),
                reason: "fixture installed compaction".to_owned(),
            },
        );
        inner.test_runs.compactions_durable.insert(id);
    }
    let waits: Vec<_> = (0..8)
        .map(|ordinal| {
            let mut wait = test_run_wait_record(&format!("wait-{ordinal}"), "session-waiting");
            wait.run_ids = vec![format!("test-history-{ordinal:04}")];
            wait
        })
        .collect();
    inner.test_run_waits = waits.into();
    drop(inner);
    fixture
}

#[derive(Debug, PartialEq, Eq)]
struct HistoryPassWork {
    projections: usize,
    finds: usize,
    wait_visits: usize,
}

fn history_pass_work(action: impl FnOnce()) -> HistoryPassWork {
    TEST_TEST_RUN_FULL_PROJECTIONS.with(|count| count.set(0));
    TEST_TEST_RUN_INDEX_FINDS.with(|count| count.set(0));
    TEST_TEST_RUN_WAIT_VISITS.with(|count| count.set(0));
    action();
    HistoryPassWork {
        projections: TEST_TEST_RUN_FULL_PROJECTIONS.with(|count| count.get()),
        finds: TEST_TEST_RUN_INDEX_FINDS.with(|count| count.get()),
        wait_visits: TEST_TEST_RUN_WAIT_VISITS.with(|count| count.get()),
    }
}

/// Work a requested selection pass, an unrelated revision tick and a list
/// read do at one history size.
fn compacted_history_work(count: usize) -> [HistoryPassWork; 3] {
    let fixture = compacted_history(count);
    fixture
        .state
        .inner
        .lock()
        .unwrap()
        .test_runs
        .compaction_examined_revision = None;
    let selection = history_pass_work(|| fixture.state.step_test_run_compaction());
    fixture.state.inner.lock().unwrap().revision += 1;
    let unrelated = history_pass_work(|| fixture.state.step_test_run_compaction());
    let list = history_pass_work(|| {
        let inner = fixture.state.inner.lock().unwrap();
        let runs = test_run_summaries_locked(&inner);
        let history = test_run_history_locked(&inner, None);
        assert_eq!(
            runs.len(),
            count,
            "installed compacted rows are safe and omitted"
        );
        assert_eq!(history.compacted_count, count * 3);
    });
    eprintln!(
        "compacted_history_work count={count} selection={selection:?} unrelated={unrelated:?} list={list:?}"
    );
    [selection, unrelated, list]
}

#[test]
fn compaction_selection_and_list_work_is_linear_in_compacted_history() {
    let [selection, unrelated, list] = compacted_history_work(64);
    let [selection_4x, unrelated_4x, list_4x] = compacted_history_work(256);
    assert_eq!(
        selection.projections, 0,
        "a requested pass projects only terminal candidates rather than full history"
    );
    assert_eq!(
        selection.wait_visits, 8,
        "each wait record is read once per pass, not once per candidate run"
    );
    assert_eq!(
        unrelated,
        HistoryPassWork {
            projections: 0,
            finds: 0,
            wait_visits: 0
        },
        "an unrelated revision neither projects nor rereads history"
    );
    // Linear entry lookups made per compacted row would grow with history.
    assert_eq!(
        selection_4x, selection,
        "selection lookups do not grow with history"
    );
    assert_eq!(unrelated_4x, unrelated);
    assert_eq!(list_4x, list, "list lookups do not grow with history");
}

// Deliberately unindexed reference projection retained only for small tests.
// It follows the previous public selection/ordering and exact predicates.
fn reference_history(inner: &StateInner) -> Vec<TestRunSummary> {
    let mut runs = inner.test_runs.summaries();
    for run in &mut runs {
        if let Some(entry) = inner.test_runs.find(&run.run_id) {
            run.registration = test_run_registration_view(inner, &entry.disk);
            // Preserve the previous project path too, independent of the new
            // shared identity-only helper used by production attribution.
            run.project_id = (test_run_registration_view(inner, &entry.disk)
                .registration_state
                .as_deref()
                == Some("registered"))
            .then(|| inner.test_run_registrations.get(&entry.disk.run_id))
            .flatten()
            .and_then(|row| row.project_id.clone())
            .filter(|id| inner.projects.iter().any(|project| &project.id == id))
            .or_else(|| entry.discovered_project_id.clone());
        }
    }
    let retained: std::collections::BTreeSet<_> = inner
        .test_run_registrations
        .keys()
        .chain(inner.test_run_compacted.keys())
        .collect();
    runs.extend(retained.into_iter().filter_map(|id| {
        inner
            .test_runs
            .find(id)
            .is_none()
            .then(|| test_run_artifact_fallback(inner, id))
            .flatten()
    }));
    let mut merged = HashSet::new();
    for run in &mut runs {
        let disk = inner
            .test_runs
            .find(&run.run_id)
            .map(|entry| entry.disk.as_ref());
        merged.extend(test_run_enrich_artifact_summary(inner, run, disk));
    }
    runs.extend(
        inner
            .test_run_observations
            .values()
            .filter(|row| !merged.contains(&row.execution_id))
            .map(|row| test_run_observation_summary(inner, row)),
    );
    runs.sort_by(|a, b| {
        b.started_at
            .cmp(&a.started_at)
            .then_with(|| a.run_id.cmp(&b.run_id))
    });
    runs
}

#[test]
fn idle_history_index_is_only_a_candidate_filter_and_proof_changes_are_fresh() {
    let fixture = populated_history(8);
    let mut inner = fixture.state.inner.lock().unwrap();
    for change in 0..6 {
        match change {
            1 => {
                inner
                    .test_run_observations
                    .get_mut("observed-history-0000")
                    .unwrap()
                    .summary
                    .owner_session_id = Some("foreign-owner".to_owned())
            }
            2 => inner
                .test_run_observations
                .get_mut("observed-history-0001")
                .unwrap()
                .artifact
                .as_mut()
                .unwrap()
                .run_directory
                .push_str("-different"),
            3 => {
                inner
                    .test_run_observations
                    .get_mut("observed-history-0002")
                    .unwrap()
                    .artifact
                    .as_mut()
                    .unwrap()
                    .request_identity = Some("different-request".to_owned())
            }
            4 => {
                inner
                    .test_run_observations
                    .get_mut("observed-history-0003")
                    .unwrap()
                    .artifact
                    .as_mut()
                    .unwrap()
                    .terminal_digest = Some("different-terminal".to_owned())
            }
            5 => {
                inner.test_runs.entries.remove(4);
            }
            _ => {}
        }
        let expected = reference_history(&inner);
        let actual = test_run_full_summaries_locked(&inner);
        assert_eq!(
            serde_json::to_value(&actual).unwrap(),
            serde_json::to_value(&expected).unwrap(),
            "fresh proof/candidate change {change}"
        );
        for run in &expected {
            assert_eq!(
                test_run_compaction_summary(&inner, &run.run_id).as_ref(),
                Some(run)
            );
        }
        for id in inner.test_run_observations.keys() {
            assert_eq!(
                test_run_compaction_summary(&inner, id).is_some(),
                expected.iter().any(|run| &run.run_id == id),
                "merged observation {id}"
            );
        }
    }
}

#[test]
fn idle_history_registered_and_retained_fallbacks_equal_the_reference_projection() {
    let fixture = registered_history(8);
    let mut inner = fixture.state.inner.lock().unwrap();
    for change in 0..6 {
        match change {
            1 => inner
                .test_runs
                .entries
                .retain(|entry| entry.summary.run_id != "test-history-0000"),
            2 => {
                // A retained unresolved artifact with no live registration or
                // disk still merges only its exact request-correlated alias.
                let entry = inner.test_runs.find("test-history-0001").unwrap();
                let retained = TestRunCompacted {
                    compacted: false,
                    request_identity: entry.disk.request_identity.clone(),
                    request_stamp: entry.disk.request_stamp,
                    results_stamp: entry.disk.results_stamp,
                    summary: entry.summary.clone(),
                    registration: None,
                    observations: Vec::new(),
                    reason: "fixture retained artifact".to_owned(),
                    artifact_conflict: false,
                    artifact_unavailable: false,
                };
                inner
                    .test_runs
                    .entries
                    .retain(|entry| entry.summary.run_id != "test-history-0001");
                inner.test_run_registrations.remove("test-history-0001");
                inner
                    .test_run_compacted
                    .insert("test-history-0001".to_owned(), retained);
            }
            3 => {
                let duplicate = inner.test_runs.find("test-history-0002").unwrap().clone();
                inner.test_runs.entries.push(duplicate);
            }
            4 => {
                inner
                    .test_runs
                    .observations_durable
                    .remove("observed-history-0003");
            }
            5 => {
                inner
                    .test_run_registrations
                    .get_mut("test-history-0004")
                    .unwrap()
                    .request_identity
                    .push_str("-superseded");
            }
            _ => {}
        }
        let expected = reference_history(&inner);
        let actual = test_run_full_summaries_locked(&inner);
        assert_eq!(actual, expected, "registration/fallback change {change}");
        if change == 0 {
            assert!(
                actual
                    .iter()
                    .all(|run| run.registration.restart_would_void_evidence == Some(false))
            );
        }
        if change >= 1 {
            let fallback = actual
                .iter()
                .find(|run| run.run_id == "test-history-0000")
                .unwrap();
            assert_eq!(
                fallback.registration.registration_state.as_deref(),
                Some("registered")
            );
            assert_eq!(
                fallback.registration.restart_would_void_evidence,
                Some(false)
            );
        }
        if change >= 2 {
            let retained = actual
                .iter()
                .find(|run| run.run_id == "test-history-0001")
                .unwrap();
            assert_eq!(retained.registration.history_compacted, Some(false));
            assert!(
                retained
                    .registration
                    .superseded_run_ids
                    .iter()
                    .any(|id| id == "observed-history-0001")
            );
            assert!(
                !actual
                    .iter()
                    .any(|run| run.run_id == "observed-history-0001")
            );
        }
        for run in &expected {
            assert_eq!(
                test_run_compaction_summary(&inner, &run.run_id).as_ref(),
                Some(run),
                "single-summary selection {} at change{change}",
                run.run_id
            );
        }
        for id in inner.test_run_observations.keys() {
            assert_eq!(
                test_run_compaction_summary(&inner, id).is_some(),
                expected.iter().any(|run| &run.run_id == id),
                "alias selection {id} at change{change}"
            );
        }
    }
}

#[test]
fn idle_history_single_compaction_completion_does_not_project_unrelated_artifacts() {
    let fixture = populated_history(1024);
    let inner = fixture.state.inner.lock().unwrap();
    let (summary, visits) = measure("one_compaction_revalidation", || {
        test_run_compaction_summary(&inner, "test-history-0512")
    });
    assert!(summary.is_some());
    assert_eq!(
        visits, 1,
        "only the selected artifact's candidate is proof-checked"
    );
}

#[test]
fn idle_history_pending_compaction_is_polled_at_an_unchanged_revision_and_fenced_by_sqlite() {
    let mut fixture = populated_history(256);
    let id = "test-history-0128";
    let execution = "observed-history-0128";
    let (tx, rx) = mpsc::channel();
    fixture.state.persist_tx = tx;
    fixture.state.state_broadcast_mailbox = Some(Arc::new(StateBroadcastMailbox::default()));
    {
        let mut inner = fixture.state.inner.lock().unwrap();
        let mut row = inner.test_run_observations.get_mut(execution).unwrap();
        row.runtime_identity = Some("fixture-original-runtime".to_owned());
        row.validated_unbound = true;
        row.summary.state = TestRunState::Passed;
        row.summary.ended_at = Some("2026-10-25T00:01:00Z".to_owned());
        row.summary.exit_code = Some(0);
        row.final_unbound_proof = Some(TestRunFinalUnboundProof {
            version: 1,
            terminal_identity: test_run_final_unbound_identity(&row).unwrap(),
        });
        drop(row);
        inner
            .test_runs
            .observations_durable
            .insert(execution.to_owned());
        let summary = test_run_compaction_summary(&inner, id).unwrap();
        assert!(test_run_compaction_eligible(&inner, &summary));
        let entry = inner.test_runs.find(id).unwrap();
        let compacted = TestRunCompacted {
            compacted: true,
            request_identity: entry.disk.request_identity.clone(),
            request_stamp: entry.disk.request_stamp,
            results_stamp: entry.disk.results_stamp,
            registration: None,
            observations: vec![test_run_minimal_observation(
                inner.test_run_observations[execution].clone(),
            )],
            artifact_unavailable: false,
            artifact_conflict: false,
            summary: test_run_minimal_summary(summary),
            reason: "fixture exact survivor".to_owned(),
        };
        inner
            .test_run_compacted
            .insert(id.to_owned(), compacted.clone());
        assert!(
            !fixture
                .state
                .persist_test_run_compacted_locked(&mut inner, compacted)
                .unwrap()
        );
        inner.test_runs.compaction_examined_revision = Some(inner.revision);
    }
    let revision = fixture.state.inner.lock().unwrap().revision;
    fixture.state.step_test_run_compaction();
    assert!(
        fixture
            .state
            .inner
            .lock()
            .unwrap()
            .test_run_observations
            .contains_key(execution),
        "an enqueued fence is not durable proof"
    );
    assert_eq!(fixture.state.inner.lock().unwrap().revision, revision);
    // Drive the actual worker batch and real disposable SQLite transaction,
    // not a fabricated success or a revision-only acknowledgement.
    let mut batch = PersistFenceBatch::default();
    assert!(!batch.drain(&rx, false));
    assert_eq!(batch.pending.len(), 1);
    let delta = collect_persist_delta_from_shared_state(&fixture.state.inner, 0);
    assert!(batch.pending[0].target.is_in_delta(&delta));
    let mut cache = SqlitePersistConnectionCache::new();
    persist_delta_with_fences(
        &mut cache,
        fixture.state.persistence_path.as_ref(),
        &delta,
        &mut batch,
    )
    .unwrap();
    let (_, visits) = measure("durable_compaction_completion", || {
        fixture.state.step_test_run_compaction()
    });
    let inner = fixture.state.inner.lock().unwrap();
    assert!(inner.test_runs.compactions_durable.contains(id));
    assert!(!inner.test_run_observations.contains_key(execution));
    assert!(inner.test_runs.find(id).is_none());
    assert_eq!(
        inner.test_run_compacted[id].observations[0].execution_id,
        execution
    );
    // One selected candidate before removal; then the required exact-revision
    // snapshot publication and fresh compaction selection each see 255 rows.
    // The bound is linear in retained history and does not constrain wall time.
    assert!(
        visits <= 1 + 2 * 255,
        "one completion, one snapshot and one fresh selection, not Cartesian history: {visits}"
    );
}

#[test]
fn an_undelivered_settlement_notice_holds_its_run_out_of_compaction_while_its_owner_exists() {
    let fixture = registered_history(1);
    let id = "test-history-0000";
    let mut inner = fixture.state.inner.lock().unwrap();
    let summary = test_run_compaction_summary(&inner, id).unwrap();
    assert!(test_run_compaction_eligible(&inner, &summary));
    // Its settlement notice waits for the owner's next prompt: compaction
    // would retire the registration that carries it across a restart.
    inner
        .test_run_registrations
        .update_unindexed_fields(id, |row| row.settlement_notice_undelivered = true);
    assert!(!test_run_compaction_eligible(&inner, &summary));
    // An owner that no longer exists takes no further turn, so the mark no
    // longer holds the run.
    inner
        .test_run_registrations
        .update_unindexed_fields(id, |row| {
            row.owning_session_id = "session-removed".to_owned()
        });
    assert!(test_run_compaction_eligible(&inner, &summary));
    // Removing that owner asks a pass that already looked to select again.
    inner.test_runs.compaction_examined_revision = Some(inner.revision);
    inner.record_removed_session("session-removed".to_owned());
    assert_eq!(inner.test_runs.compaction_examined_revision, None);
}

#[test]
fn removing_initiating_session_resets_compaction_for_binding_retry_hold() {
    let fixture = registered_history(1);
    let id = "test-history-0000";
    let mut inner = fixture.state.inner.lock().unwrap();
    let initiating = inner
        .test_run_registrations
        .get(id)
        .unwrap()
        .initiating_session_id
        .clone();
    inner.test_run_registrations.update(id, |row| {
        row.verification_record = Some(TestRunVerificationAck::BindingRetry {
            wait: None,
            body_digest: "d".repeat(64),
        });
    });
    let summary = test_run_compaction_summary(&inner, id).unwrap();
    assert!(
        !test_run_compaction_eligible(&inner, &summary),
        "BindingRetry must hold the run while its initiating session exists"
    );
    inner.test_runs.compaction_examined_revision = Some(inner.revision);
    inner.record_removed_session(initiating);
    assert_eq!(
        inner.test_runs.compaction_examined_revision, None,
        "removing a BindingRetry run's initiating session must clear compaction_examined_revision"
    );
}
