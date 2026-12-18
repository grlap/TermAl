// Extracted from session_waits.rs. Measures projection and enqueue together.
// The parent owns the read-only API checks and multi-owner assertions.
use super::*;

pub(super) fn measure_projection_visits(unrelated_count: usize) -> (usize, usize, usize) {
    let state = test_app_state();
    let root = state
        .test_temp_root
        .as_ref()
        .unwrap()
        .path()
        .join(format!("v7-hist-{unrelated_count}"));
    fs::create_dir_all(&root).unwrap();
    let owner = test_session_id(&state, Agent::Codex);
    let child_held = test_session_id(&state, Agent::Claude);
    let child_run = test_session_id(&state, Agent::Codex);
    let mut extra_sessions = Vec::with_capacity(unrelated_count);
    for _ in 0..unrelated_count {
        extra_sessions.push(test_session_id(&state, Agent::Codex));
    }
    let target_run_dir = root.join(".git").join("review-runs").join("target-run");
    fs::create_dir_all(&target_run_dir).unwrap();
    {
        let mut inner = state.inner.lock().unwrap();
        for (i, s) in extra_sessions.iter().enumerate() {
            inner.delegations.push(make_delegation(
                &format!("unrelated-del-{i}"),
                s,
                s,
                DelegationStatus::Completed,
            ));
            let extra_run_id = format!("unrelated-run-{i}");
            let extra_dir = root.join(".git").join("review-runs").join(&extra_run_id);
            let extra_reg = make_bound_registration(
                &extra_run_id,
                &format!("req-unrelated-{i}"),
                &extra_dir,
                s,
                None,
            );
            inner
                .test_run_registrations
                .insert(extra_run_id.clone(), extra_reg);
            inner.test_runs.registered.insert(extra_run_id.clone());
            let extra_summary = TestRunSummary {
                registration: TestRunRegistrationView::default(),
                run_id: extra_run_id.clone(),
                project_id: None,
                worktree: test_run_display_path(&root),
                run_dir: test_run_display_path(&extra_dir),
                preset: TestRunPreset::Focused,
                command: None,
                command_truncated: false,
                detached: Some(false),
                state: TestRunState::Passed,
                unknown_reason: None,
                interrupted: false,
                current_stage: None,
                stages: Vec::new(),
                owner_session_id: Some(s.clone()),
                notify_to: None,
                notify_session_id: None,
                started_at: Some("2026-12-15T05:00:00Z".to_owned()),
                ended_at: Some("2026-12-15T05:01:00Z".to_owned()),
                exit_code: Some(0),
                error: None,
                detail_version: None,
            };
            inner.test_run_compacted.insert(
                format!("unrelated-compacted-{i}"),
                TestRunCompacted {
                    compacted: true,
                    request_identity: Some(format!("req-compacted-{i}")),
                    summary: extra_summary,
                    registration: None,
                    observations: Vec::new(),
                    request_stamp: TestRunFileStamp::default(),
                    results_stamp: TestRunFileStamp::default(),
                    reason: "settled".to_owned(),
                    artifact_conflict: false,
                    artifact_unavailable: false,
                },
            );
        }
        inner.delegations.push(make_delegation(
            "target-held",
            &owner,
            &child_held,
            DelegationStatus::Running,
        ));
        inner.delegations.push(make_delegation(
            "target-run",
            &owner,
            &child_run,
            DelegationStatus::Running,
        ));
        pause_child_as_held(&mut inner, "target-held", &child_held);
        inner.delegation_waits.push(DelegationWaitRecord {
            id: "target-wait".to_owned(),
            parent_session_id: owner.clone(),
            delegation_ids: vec!["target-held".to_owned(), "target-run".to_owned()],
            mode: DelegationWaitMode::All,
            created_at: "2026-12-15T06:00:00Z".to_owned(),
            title: None,
        });
        let target_reg =
            make_bound_registration("target-run", "req-target", &target_run_dir, &owner, None);
        inner
            .test_run_registrations
            .insert("target-run".to_owned(), target_reg);
        inner.test_runs.registered.insert("target-run".to_owned());
        inner.test_run_waits.push(TestRunWaitRecord {
            id: "target-run-wait".to_owned(),
            session_id: owner.clone(),
            run_ids: vec!["target-run".to_owned()],
            mode: DelegationWaitMode::All,
            created_at: "2026-12-15T06:01:00Z".to_owned(),
            title: None,
            runs: vec![make_local_run_label(
                "target-run",
                &target_run_dir,
                &root,
                &owner,
                Some("req-target"),
                true,
                false,
            )],
        });
        // The same owner also has unrelated retained delivery receipts.
        // Only the native receipt may contribute visits to its wait view.
        let index = inner.find_session_index(&owner).unwrap();
        let wait = crate::tests::session_stop_idle_wait::seeded_delegation_wait("reported", &owner);
        let id = crate::prompt_queue::wait_delivery::queue(
            &mut inner,
            index,
            crate::prompt_queue::wait_delivery::Source::Delegation(&wait),
            "report".to_owned(),
        )
        .unwrap();
        let record = &mut inner.sessions[index];
        let mut unrelated = record.prompt_deliveries[&id].clone();
        unrelated.wait_resume = None;
        unrelated.disposition = PromptDeliveryDisposition::Accepted;
        for i in 0..unrelated_count {
            record
                .prompt_deliveries
                .insert_mut(format!("unrelated-receipt-{i}"), unrelated.clone());
        }
        crate::prompt_queue::sync_prompt_delivery_view(record);
        // Warm indexes before measuring steady-state projection.
        let _ = project_session_waits_locked(&inner, &owner);
    }

    TEST_SESSION_WAIT_PROJECTION_VISITS.with(|c| c.set(0));
    TEST_SESSION_WAIT_LOOKUP_VISITS.with(|c| c.set(0));
    TEST_TEST_RUN_INDEX_FINDS.with(|c| c.set(0));
    {
        let mut inner = state.inner.lock().unwrap();
        let views = project_session_waits_locked(&inner, &owner);
        assert_eq!(views.len(), 2);
        assert_eq!(views[0].attention_count, 1);
        assert_eq!(views[1].kind, SessionWaitKind::TestRuns);
        let mut reports = Vec::new();
        let index = inner.find_session_index(&owner).unwrap();
        let before = TEST_SESSION_WAIT_LOOKUP_VISITS.with(|n| n.get());
        crate::prompt_queue::wait_delivery::append_views(&inner.sessions[index], &mut reports);
        assert_eq!(reports.len(), 1);
        assert_eq!(
            TEST_SESSION_WAIT_LOOKUP_VISITS.with(|n| n.get()) - before,
            1
        );
        // Include production enqueue in the measured path. Rebuilding
        // the shared receipt view or scanning it to allocate a sequence
        // would add one visit per unrelated receipt.
        let next = crate::tests::session_stop_idle_wait::seeded_delegation_wait("later", &owner);
        let id = crate::prompt_queue::wait_delivery::queue(
            &mut inner,
            index,
            crate::prompt_queue::wait_delivery::Source::Delegation(&next),
            "later".into(),
        )
        .unwrap();
        let record = &inner.sessions[index];
        assert_eq!(
            record
                .session
                .prompt_deliveries
                .iter()
                .next_back()
                .unwrap()
                .prompt_id,
            id
        );
        assert_eq!(record.session.pending_prompts.last().unwrap().id, id);
    }
    let proj = TEST_SESSION_WAIT_PROJECTION_VISITS.with(|c| c.get());
    let lookups = TEST_SESSION_WAIT_LOOKUP_VISITS.with(|c| c.get());
    let run_finds = TEST_TEST_RUN_INDEX_FINDS.with(|c| c.get());
    (proj, lookups, run_finds)
}
