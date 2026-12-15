// Scheduler lock scope and plan parity. The planning probe observes the actual
// scheduler, without sleeps, external processes, or a performance timing guess.
use super::*;

pub(super) struct PlanningProbe;

impl PlanningProbe {
    pub(super) fn install(hook: impl Fn(&str, &[EngramRootReclamationTask]) + 'static) -> Self {
        TEST_ENGRAM_ROOT_RECLAMATION_PLANNING.with(|slot| {
            assert!(slot.borrow().is_none());
            *slot.borrow_mut() = Some(Box::new(hook));
        });
        Self
    }
}

impl Drop for PlanningProbe {
    fn drop(&mut self) {
        TEST_ENGRAM_ROOT_RECLAMATION_PLANNING.with(|slot| *slot.borrow_mut() = None);
    }
}

fn scaled_scheduler_state(label: &str) -> EOCheckedTurn {
    let (claimed, entry) = settled_root(label, "live");
    let mut reads = Vec::new();
    {
        let mut inner = claimed.state.inner.lock().unwrap();
        let journal = inner.engram_named_root_journal[0].clone();
        let history = inner
            .engram_work_naming_history
            .iter()
            .find(|history| history.store == entry.store && history.work_id == entry.work_id)
            .unwrap()
            .clone();
        inner.engram_work_source_roots.clear();
        for number in 0..ENGRAM_WORK_SOURCE_ROOT_LIMIT {
            let mut root = entry.clone();
            root.work_id = format!("scheduler-work-{number}");
            root.claim_id = format!("scheduler-claim-{number}");
            root.named_at = format!("2026-10-01T00:00:00.{number:03}Z");
            let mut association = journal.clone();
            association.claim_id = root.claim_id.clone();
            let binding = association.read_binding.as_mut().unwrap();
            binding.work_id = root.work_id.clone();
            binding.claim_id = root.claim_id.clone();
            binding.run_id = format!("scheduler-run-{number}");
            binding.root_execution_id = format!("scheduler-execution-{number}");
            let binding = binding.clone();
            let (event, receipt) = association.confirmed.as_mut().unwrap();
            event.root = root.clone();
            receipt.event = format!("scheduler-bound-{number}");
            receipt.position.feed.id = binding.run_id.clone();
            // Scale the settled authority too. Missing history would force
            // real full-image recovery writes against an unadvanced scripted
            // clock, unrelated to this scheduler planning witness.
            let mut read = retained_root_proof(&association, false);
            read["run"]["state"] = json!("active");
            read["named_root"] = json!({"state":"bound", "workspace_id":root.root,
                "generation":root.generation, "named_at":root.named_at});
            let proof: EngramNamedRootReadResponse = serde_json::from_value(read.clone()).unwrap();
            proof.validate_authority(&root.store, &binding).unwrap();
            assert!(proof.covers(&association));
            let mut settled = history.clone();
            settled.work_id = root.work_id.clone();
            settled.frontier = proof.frontier();
            settled.proofs = vec![EngramAuthorityProof {
                binding: binding.clone(),
                read: proof,
            }];
            let owner = settled.transition.as_mut().unwrap();
            owner.id = format!("scheduler-owner-{number}");
            owner.binding = binding.clone();
            assert_eq!(owner.phase, EngramAuthorityPhase::Published);
            inner.engram_work_naming_history.push(settled);
            inner.engram_named_root_journal.push(association);
            inner.engram_work_source_roots.push(root);
            reads.push((binding, read));
        }
        for number in 0..256 {
            let mut unrelated = journal.clone();
            unrelated.claim_id = format!("unrelated-scheduler-claim-{number}");
            inner.engram_named_root_journal.insert(0, unrelated);
        }
        for number in 0..512 {
            inner.create_session(
                Agent::Codex,
                Some(format!("Unrelated scheduler session {number}")),
                claimed.root.to_string_lossy().into_owned(),
                None,
                None,
            );
        }
    }
    for (binding, read) in reads {
        claimed.transport.register_named_root_run(&binding);
        claimed
            .transport
            .named_roots
            .lock()
            .unwrap()
            .as_mut()
            .unwrap()
            .root_reads
            .insert(binding.claim_id.clone(), read);
    }
    claimed
}

#[test]
fn named_root_reclamation_scheduler_plans_with_state_lock_available() {
    let claimed = scaled_scheduler_state("scheduler-lock-scope");
    let now = claimed.state.engram_budget_clock().now();
    {
        let mut inner = claimed.state.inner.lock().unwrap();
        inner.engram_root_reclamation.cooldowns = inner
            .engram_work_source_roots
            .iter()
            .map(|root| (root.clone(), now + ENGRAM_ROOT_RECLAMATION_COOLDOWN))
            .collect();
    }
    let observations = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let observed = observations.clone();
    let state = claimed.state.clone();
    let _probe = PlanningProbe::install(move |phase, _| {
        // Checking this exact mutex's owner is deterministic even if another
        // fixture thread briefly holds it. Do not panic under the old guard.
        // Row-work probes share this hook; this witness owns the two
        // scheduler planning boundaries, not the inventory capture phase.
        if matches!(phase, "canonical" | "disposition") {
            observed.borrow_mut().push((
                phase.to_owned(),
                state.inner.is_not_held_by_current_thread_for_test(),
            ));
        }
    });
    assert_eq!(
        claimed.state.schedule_engram_root_reclamation(true),
        "no eligible reclamation pass was scheduled"
    );
    assert_eq!(
        claimed
            .state
            .inner
            .lock()
            .unwrap()
            .engram_root_reclamation
            .next_due,
        Some(now + ENGRAM_ROOT_RECLAMATION_INTERVAL)
    );
    assert_eq!(
        claimed.state.schedule_engram_root_reclamation(false),
        "the recurring pass is not due yet"
    );
    assert_eq!(
        *observations.borrow(),
        vec![
            ("canonical".to_owned(), true),
            ("disposition".to_owned(), true),
        ],
        "both state-sized planning scans must run outside the scheduler's state guard"
    );
}

#[test]
fn named_root_reclamation_scheduler_preserves_reference_plan() {
    let claimed = scaled_scheduler_state("scheduler-plan-parity");
    let expected = reclamation_plan(&claimed);
    assert_eq!(expected.len(), ENGRAM_ROOT_RECLAMATION_READ_LIMIT);
    let authority_before = {
        let inner = claimed.state.inner.lock().unwrap();
        for root in &inner.engram_work_source_roots {
            assert!(!engram_authority_work_unresolved(
                &inner,
                &root.store,
                &root.work_id
            ));
        }
        (
            inner.engram_work_source_roots.clone(),
            inner.engram_named_root_journal.clone(),
            inner.engram_work_naming_history.clone(),
        )
    };
    let requests_before = claimed.transport.requests().len();
    let selected = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let observed = selected.clone();
    let _probe = PlanningProbe::install(move |phase, plan| {
        if phase == "selected" {
            *observed.borrow_mut() = plan
                .iter()
                .map(|task| (task.root.clone(), task.route.clone()))
                .collect();
        }
    });
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    let writes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let observed_writes = writes.clone();
    claimed
        .state
        .inner
        .lock()
        .unwrap()
        .test_engram_authority_ack_boundary = Some(Arc::new(move |phase| {
        if phase == "after_delta_capture" {
            observed_writes.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
        if phase == "after_reclamation_pass" {
            let _ = done_tx.send(());
        }
    }));
    let result = claimed.state.schedule_engram_root_reclamation(true);
    assert_eq!(result, "a bounded reclamation pass was scheduled");
    done_rx
        .recv_timeout(phase_sync::DEADLOCK_GUARD)
        .expect("the scheduled pass finishes");
    let mut inner = claimed.state.inner.lock().unwrap();
    inner.test_engram_authority_ack_boundary = None;
    assert!(
        inner.engram_root_reclamation.flight.is_none(),
        "the real worker released its flight"
    );
    assert_eq!(
        (
            inner.engram_work_source_roots.clone(),
            inner.engram_named_root_journal.clone(),
            inner.engram_work_naming_history.clone()
        ),
        authority_before,
        "settled live roots retain their acknowledged authority through the pass"
    );
    drop(inner);
    assert_eq!(
        writes.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "plan parity must not accidentally exercise full-image authority recovery"
    );
    let reads = claimed
        .transport
        .requests()
        .into_iter()
        .skip(requests_before)
        .map(|request| request.request)
        .filter(|request| request["operation"] == "named_root_read")
        .map(|request| request["claim_id"].as_str().unwrap().to_owned())
        .collect::<Vec<_>>();
    assert_eq!(
        reads,
        expected
            .iter()
            .map(|task| task.root.claim_id.clone())
            .collect::<Vec<_>>(),
        "the actual pass reads the selected roots through canonical authority"
    );
    assert_eq!(
        *selected.borrow(),
        expected
            .iter()
            .map(|task| (task.root.clone(), task.route.clone()))
            .collect::<Vec<_>>()
    );
}

#[test]
fn named_root_reclamation_capture_expiry_keeps_unacknowledged_root() {
    let (claimed, entry) = settled_root("reclaim-capture-expiry", "completed");
    let clock = claimed.state.engram_budget_clock();
    let advanced = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let observed = advanced.clone();
    claimed
        .state
        .inner
        .lock()
        .unwrap()
        .test_engram_authority_ack_boundary = Some(Arc::new(move |phase| {
        if phase == "after_delta_capture"
            && !observed.swap(true, std::sync::atomic::Ordering::SeqCst)
        {
            clock.advance(ENGRAM_ROOT_RECLAMATION_BUDGET + Duration::from_millis(1));
        }
    }));
    claimed
        .state
        .run_engram_root_reclamation_pass(reclamation_plan(&claimed));
    let mut inner = claimed.state.inner.lock().unwrap();
    inner.test_engram_authority_ack_boundary = None;
    assert!(
        advanced.load(std::sync::atomic::Ordering::SeqCst),
        "the actual authority capture crossed the pass deadline"
    );
    assert!(inner.engram_work_source_roots.contains(&entry));
    let history = inner
        .engram_work_naming_history
        .iter()
        .find(|history| history.store == entry.store && history.work_id == entry.work_id)
        .unwrap();
    assert_eq!(
        history.transition.as_ref().unwrap().phase,
        EngramAuthorityPhase::Prepared
    );
    assert!(
        history.retirements.is_empty(),
        "no retirement was published from a late capture"
    );
    assert!(engram_authority_work_unresolved(
        &inner,
        &entry.store,
        &entry.work_id
    ));
    let attempt = inner
        .engram_root_reclamation
        .attempts
        .iter()
        .find(|attempt| attempt.root == entry)
        .unwrap();
    assert!(
        attempt
            .refusal
            .as_ref()
            .unwrap()
            .1
            .contains("acknowledgement exceeded"),
        "expiry must retain the root with its actual refusal: {attempt:?}"
    );
}

#[test]
fn named_root_reclamation_scheduler_reserves_one_flight_during_unlocked_planning() {
    let claimed = scaled_scheduler_state("scheduler-planning-flight");
    let now = claimed.state.engram_budget_clock().now();
    {
        let mut inner = claimed.state.inner.lock().unwrap();
        inner.engram_root_reclamation.cooldowns = inner
            .engram_work_source_roots
            .iter()
            .map(|root| (root.clone(), now + ENGRAM_ROOT_RECLAMATION_COOLDOWN))
            .collect();
    }
    let state = claimed.state.clone();
    let phases = std::rc::Rc::new(std::cell::Cell::new(0));
    let observed = phases.clone();
    let _probe = PlanningProbe::install(move |phase, _| {
        if phase == "canonical" || phase == "disposition" {
            assert!(state.inner.is_not_held_by_current_thread_for_test());
            assert_eq!(
                state.schedule_engram_root_reclamation(true),
                "a bounded reclamation pass is already running"
            );
            observed.set(observed.get() + 1);
        }
    });
    assert_eq!(
        claimed.state.schedule_engram_root_reclamation(true),
        "no eligible reclamation pass was scheduled"
    );
    assert_eq!(phases.get(), 2);
    let inner = claimed.state.inner.lock().unwrap();
    assert!(
        inner.engram_root_reclamation.flight.is_none(),
        "empty planning releases its flight"
    );
    assert_eq!(
        inner.engram_root_reclamation.next_due,
        Some(now + ENGRAM_ROOT_RECLAMATION_INTERVAL)
    );
}

fn historical_completed_delegation(index: usize) -> DelegationRecord {
    DelegationRecord {
        original_project_id: None,
        project_basis_recorded: false,
        id: format!("reclamation-historical-{index}"),
        parent_session_id: "session-historical-parent".into(),
        child_session_id: format!("session-historical-child-{index}"),
        mode: DelegationMode::Reviewer,
        status: DelegationStatus::Completed,
        title: "Historical delegation".into(),
        prompt: "review".into(),
        cwd: ".".into(),
        agent: Agent::Codex,
        model: None,
        write_policy: DelegationWritePolicy::ReadOnly,
        created_at: stamp_now(),
        started_at: None,
        completed_at: Some(stamp_now()),
        result: None,
        submitted_review_result: None,
        post_submission_transport_error: None,
        base_revision: None,
        review_result_recovery_probe_attempt: None,
        review_result_recovery_error: None,
        review_result_schema_version: None,
        queued_followup_prompt_id: None,
        review_result_submission_attempt: 0,
        acceptance_evaluation: None,
        attempt: DelegationAttemptState::default(),
    }
}

fn measure_scheduler_phases<T>(
    state: &AppState,
    action: impl FnOnce() -> T,
) -> (
    T,
    BTreeMap<String, usize>,
    Vec<(EngramWorkSourceRoot, EngramRootReclamationRoute)>,
) {
    let counts = std::rc::Rc::new(std::cell::RefCell::new(BTreeMap::<String, usize>::new()));
    let selected = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let counts_ref = counts.clone();
    let selected_ref = selected.clone();
    let state_ref = state.clone();
    let _probe = PlanningProbe::install(move |phase, plan| {
        if matches!(
            phase,
            "canonical"
                | "disposition"
                | "reader_index_session"
                | "reader_index_parent"
                | "reader_index_project"
                | "reader_select_session"
        ) {
            assert!(
                state_ref.inner.is_not_held_by_current_thread_for_test(),
                "off-lock reclamation phase `{phase}` ran while holding StateInner"
            );
        }
        *counts_ref.borrow_mut().entry(phase.to_owned()).or_default() += 1;
        if phase == "selected" {
            *selected_ref.borrow_mut() = plan
                .iter()
                .map(|task| (task.root.clone(), task.route.clone()))
                .collect();
        }
    });
    let outcome = action();
    drop(_probe);
    let counts = std::rc::Rc::try_unwrap(counts).unwrap().into_inner();
    let selected = std::rc::Rc::try_unwrap(selected).unwrap().into_inner();
    (outcome, counts, selected)
}

fn phase_count(counts: &BTreeMap<String, usize>, phase: &str) -> usize {
    counts.get(phase).copied().unwrap_or(0)
}

#[test]
fn named_root_reclamation_idle_and_cooling_ticks_visit_zero_sessions_and_delegations() {
    let (claimed, entry) = settled_root("scheduler-idle-zero-capture", "completed");
    let clock = claimed.state.engram_budget_clock();
    let now = clock.now();
    {
        let mut inner = claimed.state.inner.lock().unwrap();
        for number in 0..2 {
            inner.create_session(
                Agent::Codex,
                Some(format!("Idle historical session {number}")),
                claimed.root.to_string_lossy().into_owned(),
                None,
                None,
            );
        }
        for index in 0..2 {
            inner
                .delegations
                .push(historical_completed_delegation(index));
        }
        inner.engram_root_reclamation.cooldowns =
            vec![(entry.clone(), now + ENGRAM_ROOT_RECLAMATION_COOLDOWN)];
    }

    // Cooling steady-state ticks visit zero sessions, projects, or delegations,
    // and reuse the cached naming-history index after the first tick.
    for tick in 0..2 {
        let (result, counts, selected) = measure_scheduler_phases(&claimed.state, || {
            claimed.state.schedule_engram_root_reclamation(false)
        });
        assert_eq!(result, "no eligible reclamation pass was scheduled");
        assert!(selected.is_empty());
        assert_eq!(phase_count(&counts, "canonical"), 1);
        assert_eq!(phase_count(&counts, "disposition"), 1);
        if tick > 0 {
            assert_eq!(
                phase_count(&counts, "reclamation_capture_naming_history"),
                0,
                "steady-state cooling tick must reuse cached naming history: {counts:?}"
            );
        }
        for phase in [
            "reader_capture_session",
            "reader_capture_project",
            "reader_capture_parent",
            "reader_index_session",
            "reader_index_parent",
            "reader_index_project",
            "reader_select_session",
            "reclamation_capture_evaluation",
        ] {
            assert_eq!(
                phase_count(&counts, phase),
                0,
                "cooling tick must not visit `{phase}`: {counts:?}"
            );
        }
        clock.advance(ENGRAM_ROOT_RECLAMATION_INTERVAL);
    }

    // Empty-roots steady-state ticks also visit zero sessions, projects, or delegations.
    let saved_roots = {
        let mut inner = claimed.state.inner.lock().unwrap();
        std::mem::take(&mut *inner.engram_work_source_roots)
    };
    let (result, counts, selected) = measure_scheduler_phases(&claimed.state, || {
        claimed.state.schedule_engram_root_reclamation(false)
    });
    assert_eq!(result, "no eligible reclamation pass was scheduled");
    assert!(selected.is_empty());
    assert_eq!(phase_count(&counts, "canonical"), 1);
    assert_eq!(phase_count(&counts, "disposition"), 1);
    for phase in [
        "reader_capture_session",
        "reader_capture_project",
        "reader_capture_parent",
        "reclamation_capture_evaluation",
        "reclamation_capture_naming_history",
    ] {
        assert_eq!(phase_count(&counts, phase), 0);
    }

    // Restoring the root and advancing past cooldown wakes reclamation with exact
    // plan parity while still capturing zero absent historical delegations.
    {
        let mut inner = claimed.state.inner.lock().unwrap();
        *inner.engram_work_source_roots = saved_roots;
    }
    clock.advance(ENGRAM_ROOT_RECLAMATION_COOLDOWN);
    let expected = {
        let inner = claimed.state.inner.lock().unwrap();
        engram_root_reclamation_plan_locked(&inner, clock.now())
            .into_iter()
            .map(|task| (task.root, task.route))
            .collect::<Vec<_>>()
    };
    assert_eq!(expected.len(), 1);
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    claimed
        .state
        .inner
        .lock()
        .unwrap()
        .test_engram_authority_ack_boundary = Some(Arc::new(move |phase| {
        if phase == "after_reclamation_pass" {
            let _ = done_tx.send(());
        }
    }));
    let (result, counts, selected) = measure_scheduler_phases(&claimed.state, || {
        claimed.state.schedule_engram_root_reclamation(false)
    });
    assert_eq!(result, "a bounded reclamation pass was scheduled");
    assert_eq!(selected, expected);
    assert_eq!(
        phase_count(&counts, "reader_capture_parent"),
        0,
        "absent historical delegations must never be cloned as parents: {counts:?}"
    );
    assert_eq!(phase_count(&counts, "reader_index_parent"), 0);
    done_rx
        .recv_timeout(phase_sync::DEADLOCK_GUARD)
        .expect("the scheduled pass finishes");
    claimed
        .state
        .inner
        .lock()
        .unwrap()
        .test_engram_authority_ack_boundary = None;
}

#[test]
fn named_root_reclamation_active_owner_steady_state_reuses_cache_and_tracks_single_dirty_session() {
    let (claimed, entry) = settled_root("scheduler-active-owner-cache", "live");
    let clock = claimed.state.engram_budget_clock();
    let (_live_delegation, _live_child) =
        crate::tests::delegation_support::install_required_review_delegation(
            &claimed.state,
            &claimed.session_id,
        );
    let binding = {
        let mut inner = claimed.state.inner.lock().unwrap();
        let binding = engram_root_journal(
            &inner.engram_named_root_journal,
            &entry.store,
            &entry.claim_id,
        )
        .unwrap()
        .read_binding
        .clone()
        .unwrap();
        let owner_index = inner.find_session_index(&claimed.session_id).unwrap();
        inner.sessions[owner_index].engram.work_binding = Some(binding.clone());
        inner.sessions[owner_index].session.status = SessionStatus::Active;
        for number in 0..2 {
            inner.create_session(
                Agent::Codex,
                Some(format!("Unrelated active-owner session {number}")),
                claimed.root.to_string_lossy().into_owned(),
                None,
                None,
            );
        }
        for index in 0..2 {
            inner
                .delegations
                .push(historical_completed_delegation(index));
        }
        binding
    };

    // Tick 1 (cold cache): root is held by an active owner so it is skipped without
    // cooldown, warming the cache while capturing only the 1 live child parent link.
    let (result, cold_counts, selected) = measure_scheduler_phases(&claimed.state, || {
        claimed.state.schedule_engram_root_reclamation(true)
    });
    assert_eq!(result, "no eligible reclamation pass was scheduled");
    assert!(selected.is_empty());
    assert_eq!(
        phase_count(&cold_counts, "reader_capture_parent"),
        1,
        "only the 1 live child session should be captured, not absent historical delegations: {cold_counts:?}"
    );
    assert_eq!(phase_count(&cold_counts, "reader_index_parent"), 1);

    // Tick 2 (unchanged steady state): 0 captures, 0 re-indexing, 0 evaluation scans.
    clock.advance(ENGRAM_ROOT_RECLAMATION_INTERVAL);
    let (result, steady_counts, selected) = measure_scheduler_phases(&claimed.state, || {
        claimed.state.schedule_engram_root_reclamation(false)
    });
    assert_eq!(result, "no eligible reclamation pass was scheduled");
    assert!(selected.is_empty());
    for phase in [
        "reader_capture_session",
        "reader_capture_project",
        "reader_capture_parent",
        "reader_index_session",
        "reader_index_parent",
        "reader_index_project",
        "reader_select_session",
        "reclamation_capture_evaluation",
    ] {
        assert_eq!(
            phase_count(&steady_counts, phase),
            0,
            "unchanged steady-state tick must reuse cached projection without `{phase}`: {steady_counts:?}"
        );
    }

    // Tick 3 (streaming edit on 1 active session leaving reclamation fields unchanged):
    // visits only the 1 dirty session and preserves the warm off-lock reader index.
    {
        let mut inner = claimed.state.inner.lock().unwrap();
        let owner_index = inner.find_session_index(&claimed.session_id).unwrap();
        inner.sessions[owner_index].session.name = "Streaming chunk update".to_owned();
    }
    clock.advance(ENGRAM_ROOT_RECLAMATION_INTERVAL);
    let (result, stream_counts, selected) = measure_scheduler_phases(&claimed.state, || {
        claimed.state.schedule_engram_root_reclamation(false)
    });
    assert_eq!(result, "no eligible reclamation pass was scheduled");
    assert!(selected.is_empty());
    assert_eq!(
        phase_count(&stream_counts, "reader_capture_session"),
        1,
        "streaming edit on one session must inspect only that dirty session: {stream_counts:?}"
    );
    for phase in [
        "reader_capture_project",
        "reader_capture_parent",
        "reader_index_session",
        "reader_index_parent",
        "reader_select_session",
        "reclamation_capture_evaluation",
    ] {
        assert_eq!(
            phase_count(&stream_counts, phase),
            0,
            "unchanged reclamation fields must not trigger `{phase}`: {stream_counts:?}"
        );
    }

    // Tick 4 (active owner becomes idle): inspects only that 1 dirty session,
    // immediately schedules the Current-route pass matching the locked oracle.
    {
        let mut inner = claimed.state.inner.lock().unwrap();
        let owner_index = inner.find_session_index(&claimed.session_id).unwrap();
        inner.sessions[owner_index].session.status = SessionStatus::Idle;
        assert_eq!(
            inner.sessions[owner_index]
                .engram
                .active_cached_work_binding(),
            Some(&binding)
        );
    }
    clock.advance(ENGRAM_ROOT_RECLAMATION_INTERVAL);
    let expected = {
        let inner = claimed.state.inner.lock().unwrap();
        engram_root_reclamation_plan_locked(&inner, clock.now())
            .into_iter()
            .map(|task| (task.root, task.route))
            .collect::<Vec<_>>()
    };
    assert_eq!(
        expected,
        vec![(
            entry.clone(),
            EngramRootReclamationRoute::Current(claimed.session_id.clone())
        )]
    );
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    claimed
        .state
        .inner
        .lock()
        .unwrap()
        .test_engram_authority_ack_boundary = Some(Arc::new(move |phase| {
        if phase == "after_reclamation_pass" {
            let _ = done_tx.send(());
        }
    }));
    let (result, wake_counts, selected) = measure_scheduler_phases(&claimed.state, || {
        claimed.state.schedule_engram_root_reclamation(false)
    });
    assert_eq!(result, "a bounded reclamation pass was scheduled");
    assert_eq!(selected, expected);
    assert_eq!(phase_count(&wake_counts, "reader_capture_session"), 1);
    assert_eq!(phase_count(&wake_counts, "reader_capture_project"), 0);
    assert_eq!(phase_count(&wake_counts, "reader_capture_parent"), 0);
    assert_eq!(
        phase_count(&wake_counts, "reclamation_capture_evaluation"),
        0
    );
    done_rx
        .recv_timeout(phase_sync::DEADLOCK_GUARD)
        .expect("the scheduled Current-route pass finishes");
    claimed
        .state
        .inner
        .lock()
        .unwrap()
        .test_engram_authority_ack_boundary = None;
}

#[test]
fn named_root_reclamation_cache_preserves_evaluation_reset_and_disposition_triggers() {
    let (claimed, entry) = settled_root("scheduler-cache-triggers", "completed");
    let clock = claimed.state.engram_budget_clock();
    let project_id = claimed.record_mut(|record| record.session.project_id.clone().unwrap());
    let binding = {
        let mut inner = claimed.state.inner.lock().unwrap();
        let binding = engram_root_journal(
            &inner.engram_named_root_journal,
            &entry.store,
            &entry.claim_id,
        )
        .unwrap()
        .read_binding
        .clone()
        .unwrap();
        let owner_index = inner.find_session_index(&claimed.session_id).unwrap();
        inner.sessions[owner_index].engram.work_binding = Some(binding.clone());
        inner.sessions[owner_index].session.status = SessionStatus::Idle;
        binding
    };

    // 1. Open acceptance evaluation blocks Current route; direct completion restores it.
    let workdir = claimed.root.to_string_lossy().into_owned();
    let (delegation_id, _eval_child) =
        crate::tests::acceptance_evaluation::install_evaluator_delegation(
            &claimed.state,
            &claimed.session_id,
            None,
            &workdir,
            1,
        );
    crate::tests::acceptance_evaluation::update_evaluation_target(
        &claimed.state,
        &delegation_id,
        |target| {
            target.store = Some(entry.store.clone());
            target.naming_history.as_mut().unwrap().work_id = entry.work_id.clone();
        },
    );
    let (result, _, selected) = measure_scheduler_phases(&claimed.state, || {
        claimed.state.schedule_engram_root_reclamation(true)
    });
    assert_eq!(result, "no eligible reclamation pass was scheduled");
    assert!(selected.is_empty());

    // 2. Active project reset fence disables readers even after evaluation completes.
    let reset_generation = {
        let mut inner = claimed.state.inner.lock().unwrap();
        let index = inner.find_delegation_index(&delegation_id).unwrap();
        inner.delegations[index].status = DelegationStatus::Completed;
        inner.engram_project_resets.claim(&project_id).unwrap()
    };
    clock.advance(ENGRAM_ROOT_RECLAMATION_INTERVAL);
    let (result, _, selected) = measure_scheduler_phases(&claimed.state, || {
        claimed.state.schedule_engram_root_reclamation(false)
    });
    assert_eq!(result, "no eligible reclamation pass was scheduled");
    assert!(selected.is_empty());

    // 3. Releasing the reset fence immediately restores Current-route planning.
    {
        let mut inner = claimed.state.inner.lock().unwrap();
        assert!(
            inner
                .engram_project_resets
                .release(&project_id, reset_generation)
        );
    }
    clock.advance(ENGRAM_ROOT_RECLAMATION_INTERVAL);
    {
        let now = clock.now();
        let (snapshot, expected) = {
            let mut inner = claimed.state.inner.lock().unwrap();
            let snapshot = EngramRootReclamationSnapshot::capture_for_tick(&mut inner, now);
            let expected = engram_root_reclamation_plan_locked(&inner, now);
            (snapshot, expected)
        };
        assert_eq!(expected.len(), 1);
        assert_eq!(
            snapshot
                .plan(now)
                .into_iter()
                .map(|task| (task.root, task.route))
                .collect::<Vec<_>>(),
            expected
                .into_iter()
                .map(|task| (task.root, task.route))
                .collect::<Vec<_>>()
        );
    }

    // 4. Legacy/refused root held by a session defers disposition with zero delegation
    // scans on repeated ticks, and flips to due as soon as the binding clears.
    {
        let mut inner = claimed.state.inner.lock().unwrap();
        inner.engram_named_root_journal.clear();
        let owner_index = inner.find_session_index(&claimed.session_id).unwrap();
        inner.sessions[owner_index].engram.work_binding = Some(binding);
    }
    clock.advance(ENGRAM_ROOT_RECLAMATION_INTERVAL);
    let (result, counts_first_held, selected) = measure_scheduler_phases(&claimed.state, || {
        claimed.state.schedule_engram_root_reclamation(false)
    });
    assert_eq!(result, "no eligible reclamation pass was scheduled");
    assert!(selected.is_empty());
    assert_eq!(phase_count(&counts_first_held, "reader_capture_session"), 1);
    assert_eq!(phase_count(&counts_first_held, "reader_capture_parent"), 0);
    assert_eq!(
        phase_count(&counts_first_held, "reclamation_capture_evaluation"),
        0
    );

    clock.advance(ENGRAM_ROOT_RECLAMATION_INTERVAL);
    let (result, counts_steady_held, selected) = measure_scheduler_phases(&claimed.state, || {
        claimed.state.schedule_engram_root_reclamation(false)
    });
    assert_eq!(result, "no eligible reclamation pass was scheduled");
    assert!(selected.is_empty());
    assert_eq!(
        phase_count(&counts_steady_held, "reader_capture_session"),
        0
    );
    assert_eq!(phase_count(&counts_steady_held, "reader_capture_parent"), 0);
    assert_eq!(
        phase_count(&counts_steady_held, "reclamation_capture_evaluation"),
        0
    );

    {
        let now = clock.now() + ENGRAM_ROOT_RECLAMATION_INTERVAL;
        let (snapshot, expected_due) = {
            let mut inner = claimed.state.inner.lock().unwrap();
            let owner_index = inner.find_session_index(&claimed.session_id).unwrap();
            inner.sessions[owner_index].engram.work_binding = None;
            let snapshot = EngramRootReclamationSnapshot::capture_for_tick(&mut inner, now);
            let expected_due = engram_named_root_disposition_due_locked(&inner, now);
            (snapshot, expected_due)
        };
        assert!(
            snapshot.disposition_due(now),
            "clearing the holder binding must immediately wake disposition"
        );
        assert_eq!(snapshot.disposition_due(now), expected_due);
    }
}

#[test]
fn named_root_reclamation_cache_preserves_first_match_ancestry_and_descendant_reset_recomputation()
{
    let (claimed, entry) = settled_root("scheduler-ancestry-reset-parity", "live");
    let clock = claimed.state.engram_budget_clock();
    let project_a = claimed.record_mut(|record| record.session.project_id.clone().unwrap());
    let project_b = "project-reclamation-eligible-b".to_owned();
    let (delegation_id, child_id) =
        crate::tests::delegation_support::install_required_review_delegation(
            &claimed.state,
            &claimed.session_id,
        );
    let binding = {
        let mut inner = claimed.state.inner.lock().unwrap();
        let mut second_project = inner.find_project(&project_a).unwrap().clone();
        second_project.id = project_b.clone();
        inner.projects.push(second_project);
        let binding = engram_root_journal(
            &inner.engram_named_root_journal,
            &entry.store,
            &entry.claim_id,
        )
        .unwrap()
        .read_binding
        .clone()
        .unwrap();
        let child_index = inner.find_session_index(&child_id).unwrap();
        inner.sessions[child_index].session.project_id = None;
        inner.sessions[child_index].engram.work_binding = Some(binding.clone());
        inner.sessions[child_index].session.status = SessionStatus::Idle;
        binding
    };

    // Case 1: While project_a is reset-fenced, warm cache with child inheriting
    // project_a (idle=false). Moving only the ancestor to eligible project_b
    // while project_a stays fenced must recompute the unchanged descendant's idle.
    let reset_generation = {
        let mut inner = claimed.state.inner.lock().unwrap();
        inner.engram_project_resets.claim(&project_a).unwrap()
    };
    {
        let now = clock.now();
        let (snapshot, expected) = {
            let mut inner = claimed.state.inner.lock().unwrap();
            let snapshot = EngramRootReclamationSnapshot::capture_for_tick(&mut inner, now);
            let expected = engram_root_reclamation_plan_locked(&inner, now);
            (snapshot, expected)
        };
        assert!(expected.is_empty());
        assert!(snapshot.plan(now).is_empty());
    }
    {
        let mut inner = claimed.state.inner.lock().unwrap();
        let ancestor_index = inner.find_session_index(&claimed.session_id).unwrap();
        inner.sessions[ancestor_index].session.project_id = Some(project_b.clone());
    }
    clock.advance(ENGRAM_ROOT_RECLAMATION_INTERVAL);
    {
        let now = clock.now();
        let (snapshot, expected) = {
            let mut inner = claimed.state.inner.lock().unwrap();
            let snapshot = EngramRootReclamationSnapshot::capture_for_tick(&mut inner, now);
            let expected = engram_root_reclamation_plan_locked(&inner, now);
            (snapshot, expected)
        };
        let actual = snapshot
            .plan(now)
            .into_iter()
            .map(|task| (task.root, task.route))
            .collect::<Vec<_>>();
        let expected_pairs = expected
            .into_iter()
            .map(|task| (task.root, task.route))
            .collect::<Vec<_>>();
        assert_eq!(
            expected_pairs,
            vec![(
                entry.clone(),
                EngramRootReclamationRoute::Current(child_id.clone())
            )]
        );
        assert_eq!(actual, expected_pairs);
    }
    {
        let mut inner = claimed.state.inner.lock().unwrap();
        assert!(
            inner
                .engram_project_resets
                .release(&project_a, reset_generation)
        );
    }

    // Case 2: Same-length direct edit of child_session_id (without mark_delegation_mutated)
    // and duplicate delegation.id rows must still preserve exact first-match ancestry.
    let projectless_child = {
        let mut inner = claimed.state.inner.lock().unwrap();
        let record = inner.create_session(
            Agent::Codex,
            Some("Projectless rebound child".to_owned()),
            claimed.root.to_string_lossy().into_owned(),
            None,
            None,
        );
        let id = record.session.id;
        let idx = inner.find_session_index(&id).unwrap();
        inner.sessions[idx].engram.work_binding = Some(binding);
        inner.sessions[idx].session.status = SessionStatus::Idle;
        let child_index = inner.find_session_index(&child_id).unwrap();
        inner.sessions[child_index].engram.work_binding = None;
        let mut first_row = historical_completed_delegation(10);
        first_row.id = delegation_id.clone();
        first_row.parent_session_id = claimed.session_id.clone();
        first_row.child_session_id = "session-absent-before-edit".to_owned();
        let mut duplicate_id_later = first_row.clone();
        duplicate_id_later.parent_session_id = "session-missing-parent".to_owned();
        duplicate_id_later.child_session_id = id.clone();
        inner.delegations.push(first_row);
        inner.delegations.push(duplicate_id_later);
        id
    };
    // Warm cache before same-length child_session_id edit.
    {
        let now = clock.now();
        let (snapshot, expected) = {
            let mut inner = claimed.state.inner.lock().unwrap();
            let snapshot = EngramRootReclamationSnapshot::capture_for_tick(&mut inner, now);
            let expected = engram_root_reclamation_plan_locked(&inner, now);
            (snapshot, expected)
        };
        assert_eq!(
            snapshot
                .plan(now)
                .into_iter()
                .map(|task| (task.root, task.route))
                .collect::<Vec<_>>(),
            expected
                .into_iter()
                .map(|task| (task.root, task.route))
                .collect::<Vec<_>>()
        );
    }
    // Mutate the earlier duplicate-id row in place at unchanged vector length so it
    // becomes the first vector position for `projectless_child` with the live ancestor.
    {
        let mut inner = claimed.state.inner.lock().unwrap();
        let first_idx = inner
            .delegations
            .iter()
            .position(|row| row.child_session_id == "session-absent-before-edit")
            .unwrap();
        inner.delegations[first_idx].child_session_id = projectless_child.clone();
    }
    clock.advance(ENGRAM_ROOT_RECLAMATION_INTERVAL);
    {
        let now = clock.now();
        let (snapshot, expected) = {
            let mut inner = claimed.state.inner.lock().unwrap();
            let snapshot = EngramRootReclamationSnapshot::capture_for_tick(&mut inner, now);
            let expected = engram_root_reclamation_plan_locked(&inner, now);
            (snapshot, expected)
        };
        let actual = snapshot
            .plan(now)
            .into_iter()
            .map(|task| (task.root, task.route))
            .collect::<Vec<_>>();
        let expected_pairs = expected
            .into_iter()
            .map(|task| (task.root, task.route))
            .collect::<Vec<_>>();
        assert_eq!(
            expected_pairs,
            vec![(
                entry,
                EngramRootReclamationRoute::Current(projectless_child)
            )]
        );
        assert_eq!(actual, expected_pairs);
    }
}
