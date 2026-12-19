//! Boot mailbox recovery failures, rejected-wait FIFO recovery, live-writer
//! durability proofs, held non-terminal child recovery, and withdrawal or
//! isolated AllUnread boot barrier tests.
//!
//! Owns these tests only; shared fixtures live in `super` (`settled_delivery.rs`).

use super::*;

#[test]
fn boot_mailbox_recovery_failure_holds_affected_session_until_all_unread_retry_succeeds() {
    let (temp, project_root, target, mailbox_id, wait_id, run_id) =
        seed_persisted_boot_wait("wait-boot-mail-failure", true, false, false);
    let mailbox_id = mailbox_id.expect("unread mailbox created");

    // Add an unaffected sibling session with its own settled test-run wait so
    // we prove a per-session `AllUnreadAfterBoot` refusal holds ONLY `target`
    // while unaffected sessions complete boot without delay.
    let healthy_run_id = "test-boot-healthy-run".to_owned();
    let healthy_wait_id = "test-run-wait-boot-healthy".to_owned();
    write_settled_run(&project_root, &healthy_run_id);
    let state_path = temp.path().join("termal.sqlite");
    let healthy = {
        let mut inner = load_state(&state_path).unwrap().expect("persisted state");
        let project_id = inner.projects[0].id.clone();
        let healthy = inner
            .create_session(
                Agent::Cursor,
                Some("HealthySibling".to_owned()),
                project_root.to_string_lossy().into_owned(),
                None,
                Some(project_id),
            )
            .session
            .id;
        inner.test_run_waits.push(persisted_wait_record(
            &healthy_wait_id,
            &healthy,
            &project_root,
            &healthy_run_id,
        ));
        persist_state(&state_path, &inner).expect("persist sibling state");
        healthy
    };

    let boot = boot_before_listen(temp.path());
    let (target_runtime, target_prompts) =
        test_acp_runtime_handle(AcpAgent::Cursor, "wait-boot-mail-failure-target");
    let (healthy_runtime, healthy_prompts) =
        test_acp_runtime_handle(AcpAgent::Cursor, "wait-boot-mail-failure-healthy");
    {
        let mut inner = boot.state.inner.lock().unwrap();
        let t_idx = inner.find_session_index(&target).unwrap();
        inner.sessions[t_idx].runtime = SessionRuntime::Acp(target_runtime);
        let h_idx = inner.find_session_index(&healthy).unwrap();
        inner.sessions[h_idx].runtime = SessionRuntime::Acp(healthy_runtime);
    }

    // Early boot refresh defers both settled test-run waits behind boot readiness.
    boot.state
        .refresh_test_runs_with(&|_, _| false, &|inner, event| {
            boot.state.publish_delta_locked(inner, event.clone())
        });
    let _ = boot.state.refresh_test_run_waits();

    // Refuse `AllUnreadAfterBoot` twice for `target` only (zero SQLite load):
    // once during initial boot and once on the first runtime retry tick.
    let target_for_fault = target.clone();
    let mut attempts = 0usize;
    AppState::set_test_boot_mailbox_recovery_fault_hook(Some(Box::new(
        move |session_id, recovery| {
            if session_id == target_for_fault
                && recovery == MailboxWakeupRecovery::AllUnreadAfterBoot
            {
                attempts += 1;
                if attempts <= 2 {
                    return Some(anyhow::anyhow!(
                        "injected AllUnreadAfterBoot refusal #{attempts} for {session_id}"
                    ));
                }
            }
            None
        },
    )));
    let _clear_fault_hook = DeferResetBootMailboxFaultHook;

    boot.state
        .run_post_listen_boot()
        .expect("post-listen boot completes");

    // 1. Healthy sibling session settles and runs immediately without waiting
    //    for `target`'s failed mailbox recovery.
    let AcpRuntimeCommand::Prompt(healthy_turn) = phase_sync::receive(
        &healthy_prompts,
        "unaffected healthy session runs immediately on initial boot",
    ) else {
        panic!("expected healthy wait resume prompt");
    };
    assert!(healthy_turn.prompt.contains(&healthy_wait_id));
    assert!(healthy_turn.prompt.contains(&healthy_run_id));

    // 2. Affected `target` stays held with its reason recorded, its settled
    //    wait unconsumed, and a concurrent ordinary drain cannot overtake it.
    assert!(
        boot.state
            .dispatch_next_queued_turn(&target, false)
            .expect("concurrent drain stays held")
            .is_none()
    );
    {
        let inner = boot.state.inner.lock().unwrap();
        assert!(inner.boot_queue_predecessors_ready);
        assert!(inner.boot_initial_recovery_phase_complete);
        assert!(inner.boot_queue_predecessors_ready_for_session(&healthy));
        assert!(!inner.boot_queue_predecessors_ready_for_session(&target));
        assert!(
            inner
                .boot_mailbox_recovery_failed_sessions
                .get(&target)
                .is_some_and(|hold| hold.reason.contains("refusal #1"))
        );
        assert!(inner.test_run_waits.iter().any(|w| w.id == wait_id));
    }
    assert!(
        target_prompts.try_recv().is_err(),
        "affected session must receive nothing while AllUnreadAfterBoot remains unresolved"
    );

    // 3. First runtime retry tick fails again (#2): hold and updated reason stay.
    boot.state.provider_capacity_retry_tick(chrono::Utc::now());
    {
        let inner = boot.state.inner.lock().unwrap();
        assert!(!inner.boot_queue_predecessors_ready_for_session(&target));
        assert!(
            inner
                .boot_mailbox_recovery_failed_sessions
                .get(&target)
                .is_some_and(|hold| hold.reason.contains("refusal #2"))
        );
        assert!(inner.test_run_waits.iter().any(|w| w.id == wait_id));
    }
    assert!(target_prompts.try_recv().is_err());

    // 4. Second runtime retry tick succeeds (#3): unread mail runs FIRST, then
    //    the settled test-run wait runs ONCE on the first eligible boundary.
    boot.state.provider_capacity_retry_tick(chrono::Utc::now());
    let AcpRuntimeCommand::Prompt(mail_turn) = phase_sync::receive(
        &target_prompts,
        "owed unread mailbox predecessor runs first after retry success",
    ) else {
        panic!("expected mailbox turn first");
    };
    assert!(mail_turn.prompt.contains(&mailbox_id));
    {
        let inner = boot.state.inner.lock().unwrap();
        assert!(inner.boot_queue_predecessors_ready_for_session(&target));
        assert!(inner.boot_mailbox_recovery_failed_sessions.is_empty());
    }

    finish_active_session_turn(&boot.state, &target);

    let AcpRuntimeCommand::Prompt(wait_turn) = phase_sync::receive(
        &target_prompts,
        "settled wait resume starts once right after recovered mailbox turn",
    ) else {
        panic!("expected settled wait resume turn");
    };
    assert!(wait_turn.prompt.contains(&wait_id));
    assert!(wait_turn.prompt.contains(&run_id));
    finish_active_session_turn(&boot.state, &target);

    // 5. Extra runtime retry signal after success produces zero duplicates.
    boot.state.provider_capacity_retry_tick(chrono::Utc::now());
    assert!(
        target_prompts.try_recv().is_err(),
        "extra retry signal after success must not duplicate turns"
    );
    assert!(healthy_prompts.try_recv().is_err());

    boot.state.shutdown_persist_blocking();

    // 6. Live local untyped mailbox send (and coalescing follow-up) arriving
    //    while an idle, unpaused root with an empty queue is held behind
    //    `AllUnreadMailbox` MUST NOT start directly on the runtime ahead of
    //    unrecovered older mail / deferred wait; after the barrier opens
    //    without any extra mail, queued work runs once in FIFO order.
    {
        let label = "wait-boot-mail-failure-live-local-send";
        let (temp, project_root, target, old_mailbox_id, wait_id, run_id) =
            seed_persisted_boot_wait(label, true, false, false);
        let old_mailbox_id = old_mailbox_id.expect("older unread mailbox seeded");
        let state_path = temp.path().join("termal.sqlite");
        let live_sender = {
            let mut inner = load_state(&state_path).unwrap().expect("persisted state");
            let project_id = inner.projects[0].id.clone();
            let sender = inner
                .create_session(
                    Agent::Claude,
                    Some("LiveSender".to_owned()),
                    project_root.to_string_lossy().into_owned(),
                    None,
                    Some(project_id),
                )
                .session
                .id;
            persist_state(&state_path, &inner).expect("persist live sender");
            sender
        };

        let boot = boot_before_listen(temp.path());
        let (target_runtime, target_prompts) = test_acp_runtime_handle(AcpAgent::Cursor, label);
        {
            let mut inner = boot.state.inner.lock().unwrap();
            let t_idx = inner.find_session_index(&target).unwrap();
            inner.sessions[t_idx].runtime = SessionRuntime::Acp(target_runtime);
            assert!(
                inner.sessions[t_idx].queued_prompts.is_empty(),
                "precondition: idle unpaused target starts with empty in-memory queue"
            );
            assert!(!inner.sessions[t_idx].orchestrator_auto_dispatch_blocked);
        }
        boot.state
            .refresh_test_runs_with(&|_, _| false, &|inner, event| {
                boot.state.publish_delta_locked(inner, event.clone())
            });
        let _ = boot.state.refresh_test_run_waits();

        let target_for_fault = target.clone();
        let mut attempts = 0usize;
        AppState::set_test_boot_mailbox_recovery_fault_hook(Some(Box::new(
            move |session_id, recovery| {
                if session_id == target_for_fault
                    && recovery == MailboxWakeupRecovery::AllUnreadAfterBoot
                {
                    attempts += 1;
                    if attempts == 1 {
                        return Some(anyhow::anyhow!(
                            "injected initial AllUnreadAfterBoot refusal for live-send test"
                        ));
                    }
                }
                None
            },
        )));
        let _clear_fault_hook = DeferResetBootMailboxFaultHook;

        boot.state
            .run_post_listen_boot()
            .expect("post-listen boot completes");

        // While target is held behind AllUnreadMailbox with an empty queue,
        // send two live untyped local mailbox messages (direct-start branch
        // then coalescing branch). Neither may start on the runtime.
        let receipt_1 = boot
            .state
            .append_mailbox_message_and_notify(
                &live_sender,
                SendMailboxMessageRequest {
                    target_session_id: target.clone(),
                    message: "live untyped mail #1 during boot hold".to_owned(),
                    idempotency_key: format!("{label}-live-1"),
                    topic: Some("Live mail #1".to_owned()),
                    state_stamp: None,
                    class: None,
                },
            )
            .expect("live local mailbox send #1 succeeds");
        assert!(
            target_prompts.try_recv().is_err(),
            "live untyped mailbox send on idle empty-queue boot-held root MUST NOT bypass boot barrier"
        );
        let receipt_2 = boot
            .state
            .append_mailbox_message_and_notify(
                &live_sender,
                SendMailboxMessageRequest {
                    target_session_id: target.clone(),
                    message: "live untyped mail #2 coalesced during boot hold".to_owned(),
                    idempotency_key: format!("{label}-live-2"),
                    topic: Some("Live mail #2".to_owned()),
                    state_stamp: None,
                    class: None,
                },
            )
            .expect("live local mailbox send #2 succeeds");
        assert_eq!(receipt_1.mailbox_id, receipt_2.mailbox_id);
        assert!(
            target_prompts.try_recv().is_err(),
            "coalesced live untyped mailbox send during boot hold MUST NOT bypass boot barrier"
        );

        // Retry succeeds WITHOUT any extra mail: target must start ONCE
        // automatically after barrier release, draining queued mail ahead of
        // the settled test-run wait.
        boot.state.provider_capacity_retry_tick(chrono::Utc::now());
        let mut seen_mailboxes = Vec::new();
        for step in 0..2 {
            let AcpRuntimeCommand::Prompt(turn) = phase_sync::receive(
                &target_prompts,
                &format!("boot-released mailbox turn #{step}"),
            ) else {
                panic!("expected mailbox turn");
            };
            if turn.prompt.contains(&old_mailbox_id) {
                seen_mailboxes.push(old_mailbox_id.clone());
            } else if turn.prompt.contains(&receipt_2.mailbox_id) {
                seen_mailboxes.push(receipt_2.mailbox_id.clone());
            } else {
                panic!(
                    "expected queued mailbox turn before wait, got: {}",
                    turn.prompt
                );
            }
            finish_active_session_turn(&boot.state, &target);
        }
        assert!(
            seen_mailboxes.contains(&old_mailbox_id)
                && seen_mailboxes.contains(&receipt_2.mailbox_id),
            "both recovered older mail and deferred live mail must run ahead of wait"
        );
        let AcpRuntimeCommand::Prompt(wait_turn) = phase_sync::receive(
            &target_prompts,
            "settled test-run wait runs after mailbox prefix without extra mail",
        ) else {
            panic!("expected wait resume turn");
        };
        assert!(wait_turn.prompt.contains(&wait_id));
        assert!(wait_turn.prompt.contains(&run_id));
        finish_active_session_turn(&boot.state, &target);
        assert!(
            target_prompts.try_recv().is_err(),
            "no duplicate turn after boot release"
        );
        boot.state.shutdown_persist_blocking();
    }
}

#[test]
fn boot_mailbox_recovery_preserves_mail_restart_wait_order_and_commit_mark_boundaries() {
    // Variant A: Previously woken unread mail `M`, interrupted root restart `R`,
    // and marker-reconstructed wait `W` (no saved queue position).
    // Before `AllUnreadAfterBoot` succeeds, neither `R` nor `W` may consume its
    // boot marker or become a protected head ahead of `M`. On retry success,
    // queue order is `M -> R -> W`.
    {
        let (temp, _project_root, target, mailbox_id, wait_id, _run_id) =
            seed_persisted_boot_wait("wait-boot-m-r-w", true, false, false);
        let mailbox_id = mailbox_id.expect("unread mailbox created");
        let state_path = temp.path().join("termal.sqlite");
        {
            let mut inner = load_state(&state_path).unwrap().expect("persisted state");
            let idx = inner.find_session_index(&target).unwrap();
            let record = inner.session_mut_by_index(idx).unwrap();
            // Active status on disk makes `load_state_for_boot` materialize a
            // real interrupted-root `restart_recovery` marker (status -> Error).
            record.session.status = SessionStatus::Active;
            // Remove the raw test-run wait record; we'll place a reconstructed
            // wait row directly in `wait_rows.recovered` after boot load to
            // exercise the marker-reconstructed `W` boundary.
            inner.test_run_waits.clear();
            persist_state(&state_path, &inner).expect("persist interrupted state");
        }

        let boot = boot_before_listen(temp.path());
        let (runtime, prompts) = test_acp_runtime_handle(AcpAgent::Cursor, "wait-boot-m-r-w");
        boot.state
            .install_test_acp_runtime_override(AcpAgent::Cursor, runtime);

        // Seed a marker-reconstructed wait `W` (held for durability, listed in
        // `wait_rows.recovered` without a saved queue position ahead of `M`).
        let reconstructed_wait_prompt_id = {
            let mut inner = boot.state.inner.lock().unwrap();
            let idx = inner.find_session_index(&target).unwrap();
            let w_id = inner.next_message_id();
            let record = inner.session_mut_by_index(idx).unwrap();
            queue_durable_orchestrator_prompt_on_record(
                record,
                PendingPrompt {
                    id: w_id.clone(),
                    timestamp: stamp_now(),
                    text: format!("Reconstructed wait {wait_id}"),
                    expanded_text: None,
                    source: None,
                    attachments: Vec::new(),
                    engram_interrupted: false,
                    is_engram_retained: false,
                },
                Vec::new(),
            );
            inner.wait_rows.insert_recovered_for_test(&w_id, &target);
            w_id
        };

        let target_for_fault = target.clone();
        let mut failed_once = false;
        AppState::set_test_boot_mailbox_recovery_fault_hook(Some(Box::new(
            move |session_id, recovery| {
                if session_id == target_for_fault
                    && recovery == MailboxWakeupRecovery::AllUnreadAfterBoot
                    && !failed_once
                {
                    failed_once = true;
                    Some(anyhow::anyhow!("injected M-R-W first-pass refusal"))
                } else {
                    None
                }
            },
        )));
        let _clear = DeferResetBootMailboxFaultHook;

        boot.state
            .run_post_listen_boot()
            .expect("post-listen boot completes");

        {
            let inner = boot.state.inner.lock().unwrap();
            let record = &inner.sessions[inner.find_session_index(&target).unwrap()];
            assert!(!inner.boot_queue_predecessors_ready_for_session(&target));
            assert!(
                record
                    .restart_recovery
                    .as_ref()
                    .is_some_and(|r| r.prompt_id.is_none()),
                "restart recovery R must NOT be inserted before AllUnreadAfterBoot succeeds"
            );
            assert!(
                inner
                    .wait_rows
                    .reconstructed_for(&reconstructed_wait_prompt_id, &target),
                "reconstructed wait W must keep its wait_rows.recovered marker before AllUnreadAfterBoot succeeds"
            );
            assert_eq!(record.queued_prompts.len(), 1);
            assert_eq!(
                record.queued_prompts[0].pending_prompt.id,
                reconstructed_wait_prompt_id
            );
        }
        assert!(prompts.try_recv().is_err());

        // Retry signal succeeds: M is inserted ahead of reconstructed W, R is
        // inserted right behind M (`M -> R -> W`), and M starts first.
        boot.state.provider_capacity_retry_tick(chrono::Utc::now());
        let AcpRuntimeCommand::Prompt(first_turn) =
            phase_sync::receive(&prompts, "mailbox M runs before restart R and wait W")
        else {
            panic!("expected M prompt first");
        };
        assert!(first_turn.prompt.contains(&mailbox_id));
        {
            let inner = boot.state.inner.lock().unwrap();
            let record = &inner.sessions[inner.find_session_index(&target).unwrap()];
            assert!(inner.boot_queue_predecessors_ready_for_session(&target));
            let restart_prompt_id = record
                .restart_recovery
                .as_ref()
                .and_then(|r| r.prompt_id.clone())
                .expect("restart recovery R queued after M");
            let remaining_ids: Vec<&str> = record
                .queued_prompts
                .iter()
                .map(|q| q.pending_prompt.id.as_str())
                .collect();
            assert_eq!(
                remaining_ids,
                vec![
                    restart_prompt_id.as_str(),
                    reconstructed_wait_prompt_id.as_str()
                ],
                "queue behind active M must be exact R -> W order"
            );
        }
        boot.state.shutdown_persist_blocking();
    }

    // Variant B1 & B2: `wake_queue:776-800` boundaries:
    // - B1: commit failure after RAM mutation rolls back RAM and keeps hold;
    //       retry commits cleanly and delivers M then W.
    // - B2: mark failure AFTER commit keeps the committed prompt_id without
    //       duplication; retry finishes via `Ok(false)` with same prompt_id
    //       and delivers M then W once.
    for fail_at_commit in [true, false] {
        let label = if fail_at_commit {
            "wait-boot-commit-rollback"
        } else {
            "wait-boot-mark-after-commit"
        };
        let (temp, _project_root, target, mailbox_id, wait_id, run_id) =
            seed_persisted_boot_wait(label, true, false, false);
        let mailbox_id = mailbox_id.expect("unread mailbox created");
        let boot = boot_before_listen(temp.path());
        let (runtime, prompts) = test_acp_runtime_handle(AcpAgent::Cursor, label);
        boot.state
            .install_test_acp_runtime_override(AcpAgent::Cursor, runtime);

        boot.state
            .refresh_test_runs_with(&|_, _| false, &|inner, event| {
                boot.state.publish_delta_locked(inner, event.clone())
            });
        let _ = boot.state.refresh_test_run_waits();

        let target_for_fault = target.clone();
        let mut failed_once = false;
        let mut mark_failed_rx = None;
        if fail_at_commit {
            AppState::set_test_wake_queue_commit_fault_hook(Some(Box::new(
                move |session_id, recovery| {
                    if session_id == target_for_fault
                        && recovery == MailboxWakeupRecovery::AllUnreadAfterBoot
                        && !failed_once
                    {
                        failed_once = true;
                        Some(anyhow::anyhow!("injected wake_queue commit failure"))
                    } else {
                        None
                    }
                },
            )));
        } else {
            let (tx, rx) = mpsc::channel();
            mark_failed_rx = Some(rx);
            AppState::set_test_wake_queue_mark_fault_hook(Some(Box::new(
                move |session_id, _mb, recovery| {
                    if session_id == target_for_fault
                        && recovery == MailboxWakeupRecovery::AllUnreadAfterBoot
                        && !failed_once
                    {
                        failed_once = true;
                        let _ = tx.send(());
                        Some(anyhow::anyhow!("injected post-commit mark failure"))
                    } else {
                        None
                    }
                },
            )));
        }
        let _clear = DeferResetBootMailboxFaultHook;

        boot.state
            .run_post_listen_boot()
            .expect("post-listen boot completes");
        if let Some(rx) = mark_failed_rx {
            phase_sync::receive(
                &rx,
                "async own-row proof acknowledged and reached injected post-commit mark failure",
            );
        }

        let pre_retry_mail_prompt_id = {
            let inner = boot.state.inner.lock().unwrap();
            let record = &inner.sessions[inner.find_session_index(&target).unwrap()];
            assert!(!inner.boot_queue_predecessors_ready_for_session(&target));
            if fail_at_commit {
                assert!(
                    record.queued_prompts.is_empty(),
                    "failed commit after RAM mutation must roll back queued mailbox wake in RAM"
                );
                None
            } else {
                assert_eq!(
                    record.queued_prompts.len(),
                    1,
                    "post-commit mark failure preserves the already-committed mailbox wake"
                );
                assert!(record.queued_prompts[0].source.is_mailbox());
                Some(record.queued_prompts[0].pending_prompt.id.clone())
            }
        };
        assert!(prompts.try_recv().is_err());

        boot.state.provider_capacity_retry_tick(chrono::Utc::now());
        let AcpRuntimeCommand::Prompt(mail_turn) =
            phase_sync::receive(&prompts, "mailbox runs first after commit/mark retry")
        else {
            panic!("expected mailbox turn");
        };
        assert!(mail_turn.prompt.contains(&mailbox_id));
        {
            let inner = boot.state.inner.lock().unwrap();
            let record = &inner.sessions[inner.find_session_index(&target).unwrap()];
            let queued_mail_count = record
                .queued_prompts
                .iter()
                .filter(|q| q.source.is_mailbox())
                .count();
            assert_eq!(
                queued_mail_count, 0,
                "post-commit mark retry must reuse existing prompt_id without duplicating mailbox wakes"
            );
            if let Some(original_id) = pre_retry_mail_prompt_id {
                assert!(
                    record.active_turn_mailbox_notification.is_some()
                        || record
                            .session
                            .messages
                            .iter()
                            .any(|m| m.id() == original_id),
                    "retry after mark failure must reuse the committed prompt ID"
                );
            }
        }
        finish_active_session_turn(&boot.state, &target);

        let AcpRuntimeCommand::Prompt(wait_turn) =
            phase_sync::receive(&prompts, "settled wait runs once after mail")
        else {
            panic!("expected wait turn");
        };
        assert!(wait_turn.prompt.contains(&wait_id));
        assert!(wait_turn.prompt.contains(&run_id));
        boot.state.shutdown_persist_blocking();
    }
}

#[test]
fn boot_mailbox_recovery_holds_orchestrator_transition_and_releases_after_ack() {
    let temp = TestTempRoot::create("wait-boot-orch-held-empty-ack");
    let project_root = temp.path().join("repo");
    fs::create_dir_all(&project_root).expect("create project root");
    let state_path = temp.path().join("termal.sqlite");

    let mut inner = StateInner::new();
    let project_id = inner
        .create_project(
            Some("OrchBoot".to_owned()),
            project_root.to_string_lossy().into_owned(),
            LOCAL_REMOTE_ID.to_owned(),
        )
        .id;
    let source = inner
        .create_session(
            Agent::Cursor,
            Some("Source".to_owned()),
            project_root.to_string_lossy().into_owned(),
            None,
            Some(project_id.clone()),
        )
        .session
        .id;
    let held_dest = inner
        .create_session(
            Agent::Cursor,
            Some("HeldDest".to_owned()),
            project_root.to_string_lossy().into_owned(),
            None,
            Some(project_id.clone()),
        )
        .session
        .id;
    let healthy_dest = inner
        .create_session(
            Agent::Cursor,
            Some("HealthyDest".to_owned()),
            project_root.to_string_lossy().into_owned(),
            None,
            Some(project_id.clone()),
        )
        .session
        .id;

    let template = orchestrator_template_from_draft(
        "boot-orch-template",
        sample_orchestrator_template_draft(),
    )
    .expect("build template");
    inner.orchestrator_instances.push(OrchestratorInstance {
        id: "boot-orch-instance".to_owned(),
        remote_id: None,
        remote_orchestrator_id: None,
        template_id: template.id.clone(),
        project_id,
        template_snapshot: template,
        status: OrchestratorInstanceStatus::Running,
        session_instances: vec![
            OrchestratorSessionInstance {
                template_session_id: "planner".to_owned(),
                session_id: source.clone(),
                last_completion_revision: Some(1),
                last_delivered_completion_revision: Some(1),
            },
            OrchestratorSessionInstance {
                template_session_id: "builder".to_owned(),
                session_id: held_dest.clone(),
                last_completion_revision: None,
                last_delivered_completion_revision: None,
            },
            OrchestratorSessionInstance {
                template_session_id: "reviewer".to_owned(),
                session_id: healthy_dest.clone(),
                last_completion_revision: None,
                last_delivered_completion_revision: None,
            },
        ],
        pending_transitions: vec![
            PendingTransition {
                id: "pending-to-held".to_owned(),
                transition_id: "t-held".to_owned(),
                source_session_id: source.clone(),
                destination_session_id: held_dest.clone(),
                completion_revision: 1,
                rendered_prompt: "Orchestrator work for held destination".to_owned(),
                created_at: stamp_now(),
            },
            PendingTransition {
                id: "pending-to-healthy".to_owned(),
                transition_id: "t-healthy".to_owned(),
                source_session_id: source.clone(),
                destination_session_id: healthy_dest.clone(),
                completion_revision: 1,
                rendered_prompt: "Orchestrator work for healthy destination".to_owned(),
                created_at: stamp_now(),
            },
        ],
        created_at: stamp_orchestrator_template_now(),
        error_message: None,
        completed_at: None,
        stop_in_progress: false,
        active_session_ids_during_stop: None,
        stopped_session_ids_during_stop: Vec::new(),
    });
    persist_state(&state_path, &inner).expect("persist orchestrator state");
    drop(inner);

    let store = MailboxStore::open(&resolve_coordination_persistence_path(&state_path))
        .expect("open mailbox store");
    let appended = store
        .append(&MailboxAppendInput {
            sender_session_id: source,
            sender_name: "Source".to_owned(),
            target_session_id: held_dest.clone(),
            target_name: "HeldDest".to_owned(),
            body: "Mail that will be ACKed before retry".to_owned(),
            idempotency_key: "boot-orch-held-mail".to_owned(),
            topic: Some("Held mail".to_owned()),
            state_stamp: None,
        })
        .expect("append unread mail");
    store
        .set_notification_state(&appended.message_id, "deliveredToIdleSession")
        .expect("mark pre-crash wake delivered");
    let mailbox_id = appended.mailbox_id.clone();
    drop(store);

    let boot = boot_before_listen(temp.path());
    let (held_runtime, held_prompts) = test_acp_runtime_handle(AcpAgent::Cursor, "boot-orch-held");
    let (healthy_runtime, healthy_prompts) =
        test_acp_runtime_handle(AcpAgent::Cursor, "boot-orch-healthy");
    {
        let mut inner = boot.state.inner.lock().unwrap();
        let h_idx = inner.find_session_index(&healthy_dest).unwrap();
        inner.sessions[h_idx].runtime = SessionRuntime::Acp(healthy_runtime);
        let d_idx = inner.find_session_index(&held_dest).unwrap();
        inner.sessions[d_idx].runtime = SessionRuntime::Acp(held_runtime);
    }

    let held_for_fault = held_dest.clone();
    let mut failed_once = false;
    AppState::set_test_boot_mailbox_recovery_fault_hook(Some(Box::new(
        move |session_id, recovery| {
            if session_id == held_for_fault
                && recovery == MailboxWakeupRecovery::AllUnreadAfterBoot
                && !failed_once
            {
                failed_once = true;
                Some(anyhow::anyhow!("injected orchestrator dest boot refusal"))
            } else {
                None
            }
        },
    )));
    let _clear = DeferResetBootMailboxFaultHook;

    boot.state
        .run_post_listen_boot()
        .expect("post-listen boot completes without orchestrator disappeared error");

    // Healthy destination receives its orchestrator prompt immediately.
    let AcpRuntimeCommand::Prompt(healthy_turn) = phase_sync::receive(
        &healthy_prompts,
        "healthy orchestrator destination starts immediately",
    ) else {
        panic!("expected healthy orchestrator prompt");
    };
    assert!(
        healthy_turn
            .prompt
            .contains("Orchestrator work for healthy destination")
    );

    // Held destination queued the prompt cleanly without error and without
    // starting while its mailbox recovery remains unresolved.
    {
        let inner = boot.state.inner.lock().unwrap();
        assert!(!inner.boot_queue_predecessors_ready_for_session(&held_dest));
        assert!(
            inner.orchestrator_instances[0]
                .pending_transitions
                .is_empty(),
            "both pending transitions were cleanly acknowledged"
        );
        let record = &inner.sessions[inner.find_session_index(&held_dest).unwrap()];
        assert_eq!(record.session.status, SessionStatus::Idle);
        assert_eq!(record.queued_prompts.len(), 1);
        assert!(
            record.queued_prompts[0]
                .pending_prompt
                .text
                .contains("Orchestrator work for held destination")
        );
    }
    assert!(held_prompts.try_recv().is_err());

    // Acknowledge the unread mail BEFORE the retry tick so `AllUnreadAfterBoot`
    // succeeds with an EMPTY wakeup list (`Ok(false)`).
    let page = boot
        .state
        .mailbox_store
        .read_range(&held_dest, &mailbox_id, None, 1)
        .expect("read mail before ACK");
    boot.state
        .mailbox_store
        .acknowledge(
            &held_dest,
            &mailbox_id,
            page.processed_through,
            page.messages[0].sequence,
        )
        .expect("ack mail before retry");

    // Retry signal succeeds with empty result -> releases hold and dispatches
    // the queued orchestrator prompt ONCE at its first eligible boundary.
    boot.state.provider_capacity_retry_tick(chrono::Utc::now());
    let AcpRuntimeCommand::Prompt(held_turn) = phase_sync::receive(
        &held_prompts,
        "held orchestrator prompt starts once after empty-after-ACK retry",
    ) else {
        panic!("expected held orchestrator prompt");
    };
    assert!(
        held_turn
            .prompt
            .contains("Orchestrator work for held destination")
    );
    finish_active_session_turn(&boot.state, &held_dest);

    // Repeat retry signal does not duplicate anything.
    boot.state.provider_capacity_retry_tick(chrono::Utc::now());
    assert!(held_prompts.try_recv().is_err());
    assert!(healthy_prompts.try_recv().is_err());

    boot.state.shutdown_persist_blocking();
}

#[test]
fn boot_rejected_wait_recovery_preserves_fifo_order_after_mail_and_restart_on_boot_and_retry() {
    // Exercise both host-startup paths (direct initial boot AND per-session
    // retry after first-pass `AllUnreadAfterBoot` refusal) with:
    // - previously woken unread mail `M`
    // - interrupted-root restart recovery `R`
    // - two persisted retryable rejected waits `W1` (seq 1) and `W2` (seq 2)
    // - ordinary queued User successor `U`
    // Expected order after recovery (and before dispatch opens): M -> R -> W1 -> W2 -> U.
    for fail_first_boot in [false, true] {
        let label = if fail_first_boot {
            "boot-rejected-wait-retry-order"
        } else {
            "boot-rejected-wait-initial-order"
        };
        let (temp, _project_root, target, mailbox_id, _wait_id, _run_id) =
            seed_persisted_boot_wait(label, true, false, true);
        let mailbox_id = mailbox_id.expect("unread mailbox created");
        let state_path = temp.path().join("termal.sqlite");
        {
            let mut inner = load_state(&state_path).unwrap().expect("persisted state");
            inner.test_run_waits.clear();
            let idx = inner.find_session_index(&target).unwrap();
            let w1_rec = crate::tests::session_stop_idle_wait::seeded_delegation_wait(
                "rejected-boot-w1",
                &target,
            );
            let w2_rec = crate::tests::session_stop_idle_wait::seeded_delegation_wait(
                "rejected-boot-w2",
                &target,
            );
            let w1_id = crate::prompt_queue::wait_delivery::queue(
                &mut inner,
                idx,
                crate::prompt_queue::wait_delivery::Source::Delegation(&w1_rec),
                "Rejected wait W1".to_owned(),
            )
            .expect("queue W1");
            let w2_id = crate::prompt_queue::wait_delivery::queue(
                &mut inner,
                idx,
                crate::prompt_queue::wait_delivery::Source::Delegation(&w2_rec),
                "Rejected wait W2".to_owned(),
            )
            .expect("queue W2");
            let record = inner.session_mut_by_index(idx).unwrap();
            // Move both waits out of `queued_prompts` into retryable `Rejected`
            // receipts (matching a crash after durable refusal before requeue)
            // with ascending sequences 1 and 2, leaving the User barrier in queue.
            for (seq, wid) in [(1_u64, &w1_id), (2_u64, &w2_id)] {
                let pos = record
                    .queued_prompts
                    .iter()
                    .position(|q| q.pending_prompt.id == *wid)
                    .expect("wait in queue");
                let entry = record.queued_prompts.remove(pos).unwrap();
                record.queued_prompt_durability_holds.remove(wid);
                let delivery = record.prompt_deliveries.get_mut(wid).unwrap();
                delivery.disposition = PromptDeliveryDisposition::Rejected;
                delivery.sequence = seq;
                delivery.reason = Some("runtime unavailable".to_owned());
                delivery.entry = Some(entry);
                delivery.turn_generation = Some(seq);
            }
            sync_pending_prompts(record);
            // Active status on disk triggers interrupted-root restart recovery `R`.
            record.session.status = SessionStatus::Active;
            persist_state(&state_path, &inner).expect("persist rejected-wait boot state");
        }

        let boot = boot_before_listen(temp.path());
        let (runtime, prompts) = test_acp_runtime_handle(AcpAgent::Cursor, label);
        boot.state
            .install_test_acp_runtime_override(AcpAgent::Cursor, runtime);

        let target_for_fault = target.clone();
        let mut failed_once = false;
        if fail_first_boot {
            AppState::set_test_boot_mailbox_recovery_fault_hook(Some(Box::new(
                move |session_id, recovery| {
                    if session_id == target_for_fault
                        && recovery == MailboxWakeupRecovery::AllUnreadAfterBoot
                        && !failed_once
                    {
                        failed_once = true;
                        Some(anyhow::anyhow!("injected rejected-wait boot refusal"))
                    } else {
                        None
                    }
                },
            )));
        }
        let _clear = DeferResetBootMailboxFaultHook;

        boot.state
            .run_post_listen_boot()
            .expect("post-listen boot completes");

        if fail_first_boot {
            assert!(prompts.try_recv().is_err());
            boot.state.provider_capacity_retry_tick(chrono::Utc::now());
        }

        let AcpRuntimeCommand::Prompt(first_turn) = phase_sync::receive(
            &prompts,
            "recovered unread mail M must start before R, W1, W2, and U",
        ) else {
            panic!("expected mail turn first");
        };
        assert!(
            first_turn.prompt.contains(&mailbox_id),
            "first turn must be unread mail M, not rejected wait W1/W2; got {:?}",
            &first_turn.prompt[..first_turn.prompt.len().min(120)]
        );
        {
            let inner = boot.state.inner.lock().unwrap();
            let record = &inner.sessions[inner.find_session_index(&target).unwrap()];
            let restart_id = record
                .restart_recovery
                .as_ref()
                .and_then(|r| r.prompt_id.as_deref())
                .expect("restart recovery R present");
            let remaining: Vec<(&str, &str)> = record
                .queued_prompts
                .iter()
                .map(|q| (q.pending_prompt.id.as_str(), q.pending_prompt.text.as_str()))
                .collect();
            assert_eq!(
                remaining.len(),
                4,
                "behind active M expect [R, W1, W2, U]; got {remaining:?}"
            );
            assert_eq!(remaining[0].0, restart_id, "R must be directly behind M");
            assert!(
                remaining[1].1.contains("Rejected wait W1"),
                "W1 must follow R in ascending sequence order; got {:?}",
                remaining[1]
            );
            assert!(
                remaining[2].1.contains("Rejected wait W2"),
                "W2 must follow W1 in ascending sequence order; got {:?}",
                remaining[2]
            );
            assert!(
                remaining[3].1.contains("Protected user barrier"),
                "ordinary User successor U must remain after W2; got {:?}",
                remaining[3]
            );
        }

        // Repeat retry signal must not duplicate or reorder anything.
        boot.state.provider_capacity_retry_tick(chrono::Utc::now());
        assert!(prompts.try_recv().is_err());

        // Drain the remaining turns (M -> R -> W1 -> W2 -> U) after settling
        // durability holds deterministically so we prove durability ACK +
        // sequential FIFO delivery without double-start.
        let holds: Vec<(String, String)> = {
            let inner = boot.state.inner.lock().unwrap();
            let record = &inner.sessions[inner.find_session_index(&target).unwrap()];
            record
                .queued_prompt_durability_holds
                .iter()
                .map(|(id, hold)| (id.clone(), hold.nonce.clone()))
                .collect()
        };
        for (id, nonce) in holds {
            boot.state
                .settle_queued_prompt_durability(&target, &id, &nonce, Ok(()));
        }
        assert!(
            prompts.try_recv().is_err(),
            "settling durability holds while M is active must not double-start"
        );
        finish_active_session_turn(&boot.state, &target);
        let AcpRuntimeCommand::Prompt(r_turn) =
            phase_sync::receive(&prompts, "restart recovery R runs second")
        else {
            panic!("expected restart recovery prompt");
        };
        assert!(r_turn.prompt.contains("[TermAl restart recovery]"));
        finish_active_session_turn(&boot.state, &target);
        let AcpRuntimeCommand::Prompt(w1_turn) =
            phase_sync::receive(&prompts, "rejected wait W1 runs third")
        else {
            panic!("expected W1 prompt");
        };
        assert!(w1_turn.prompt.contains("Rejected wait W1"));
        finish_active_session_turn(&boot.state, &target);
        let AcpRuntimeCommand::Prompt(w2_turn) =
            phase_sync::receive(&prompts, "rejected wait W2 runs fourth")
        else {
            panic!("expected W2 prompt");
        };
        assert!(w2_turn.prompt.contains("Rejected wait W2"));
        finish_active_session_turn(&boot.state, &target);
        let AcpRuntimeCommand::Prompt(u_turn) =
            phase_sync::receive(&prompts, "ordinary User successor U runs fifth")
        else {
            panic!("expected U prompt");
        };
        assert!(u_turn.prompt.contains("Protected user barrier"));
        finish_active_session_turn(&boot.state, &target);
        assert!(prompts.try_recv().is_err());
        boot.state.shutdown_persist_blocking();
    }

    // Stored-history prefix `H` + `M` + `R` + `W1, W2` + `U`:
    // `H` stays protected at index 0, followed by M -> R -> W1 -> W2 -> U.
    {
        let (temp, _project_root, target, mailbox_id, _wait_id, _run_id) =
            seed_persisted_boot_wait("boot-rejected-wait-stored-history", true, false, true);
        let mailbox_id = mailbox_id.expect("unread mailbox created");
        let state_path = temp.path().join("termal.sqlite");
        {
            let mut inner = load_state(&state_path).unwrap().expect("persisted state");
            inner.test_run_waits.clear();
            let idx = inner.find_session_index(&target).unwrap();
            let w1_rec = crate::tests::session_stop_idle_wait::seeded_delegation_wait(
                "rejected-hist-w1",
                &target,
            );
            let w2_rec = crate::tests::session_stop_idle_wait::seeded_delegation_wait(
                "rejected-hist-w2",
                &target,
            );
            let w1_id = crate::prompt_queue::wait_delivery::queue(
                &mut inner,
                idx,
                crate::prompt_queue::wait_delivery::Source::Delegation(&w1_rec),
                "Stored-history rejected W1".to_owned(),
            )
            .expect("queue W1");
            let w2_id = crate::prompt_queue::wait_delivery::queue(
                &mut inner,
                idx,
                crate::prompt_queue::wait_delivery::Source::Delegation(&w2_rec),
                "Stored-history rejected W2".to_owned(),
            )
            .expect("queue W2");
            let hist_id = inner.next_message_id();
            let record = inner.session_mut_by_index(idx).unwrap();
            for (seq, wid) in [(1_u64, &w1_id), (2_u64, &w2_id)] {
                let pos = record
                    .queued_prompts
                    .iter()
                    .position(|q| q.pending_prompt.id == *wid)
                    .expect("wait in queue");
                let entry = record.queued_prompts.remove(pos).unwrap();
                record.queued_prompt_durability_holds.remove(wid);
                let delivery = record.prompt_deliveries.get_mut(wid).unwrap();
                delivery.disposition = PromptDeliveryDisposition::Rejected;
                delivery.sequence = seq;
                delivery.reason = Some("runtime unavailable".to_owned());
                delivery.entry = Some(entry);
                delivery.turn_generation = Some(seq);
            }
            queue_prompt_on_record_with_source(
                record,
                PendingPrompt {
                    id: hist_id,
                    timestamp: stamp_now(),
                    text: "Protected stored-history head H".to_owned(),
                    expanded_text: None,
                    attachments: Vec::new(),
                    source: None,
                    engram_interrupted: false,
                    is_engram_retained: false,
                },
                Vec::new(),
                QueuedPromptSource::User,
            );
            let mut head = record.queued_prompts.pop_back().unwrap();
            head.engram_ordinary_handoff = true;
            assert!(head.has_stored_history());
            record.queued_prompts.push_front(head);
            sync_pending_prompts(record);
            record.session.status = SessionStatus::Active;
            persist_state(&state_path, &inner).expect("persist stored-history rejected-wait state");
        }
        let boot = boot_before_listen(temp.path());
        let (runtime, prompts) = test_acp_runtime_handle(AcpAgent::Cursor, "hist-rejected-wait");
        boot.state
            .install_test_acp_runtime_override(AcpAgent::Cursor, runtime);
        boot.state
            .run_post_listen_boot()
            .expect("post-listen boot completes");
        let AcpRuntimeCommand::Prompt(first_turn) = phase_sync::receive(
            &prompts,
            "unread mail M starts while non-runnable stored-history H stays protected at index 0",
        ) else {
            panic!("expected mail M to start behind protected stored-history H");
        };
        assert!(first_turn.prompt.contains(&mailbox_id));
        {
            let inner = boot.state.inner.lock().unwrap();
            let record = &inner.sessions[inner.find_session_index(&target).unwrap()];
            let restart_id = record
                .restart_recovery
                .as_ref()
                .and_then(|r| r.prompt_id.as_deref())
                .expect("restart recovery R present behind H and M");
            let remaining: Vec<(&str, &str)> = record
                .queued_prompts
                .iter()
                .map(|q| (q.pending_prompt.id.as_str(), q.pending_prompt.text.as_str()))
                .collect();
            assert_eq!(
                remaining.len(),
                5,
                "with M active expect [H, R, W1, W2, U] remaining in exact FIFO order; got {remaining:?}"
            );
            assert!(
                remaining[0].1.contains("Protected stored-history head H"),
                "stored-history H must remain protected at index 0; got {:?}",
                remaining[0]
            );
            assert_eq!(
                remaining[1].0, restart_id,
                "restart recovery R must stay directly behind protected H and M"
            );
            assert!(remaining[2].1.contains("Stored-history rejected W1"));
            assert!(remaining[3].1.contains("Stored-history rejected W2"));
            assert!(remaining[4].1.contains("Protected user barrier"));
        }
        boot.state.shutdown_persist_blocking();
    }

    // Without unread mail `M` and without restart recovery `R`:
    // rejected waits `W1, W2` still restore in ascending sequence order ahead
    // of `U` (`[W1, W2, U]`), settle durability cleanly, and never double-start.
    {
        let (temp, _project_root, target, _mailbox_id, _wait_id, _run_id) =
            seed_persisted_boot_wait("boot-rejected-wait-no-mail-no-restart", false, false, true);
        let state_path = temp.path().join("termal.sqlite");
        {
            let mut inner = load_state(&state_path).unwrap().expect("persisted state");
            inner.test_run_waits.clear();
            let idx = inner.find_session_index(&target).unwrap();
            let w1_rec = crate::tests::session_stop_idle_wait::seeded_delegation_wait(
                "rejected-bare-w1",
                &target,
            );
            let w2_rec = crate::tests::session_stop_idle_wait::seeded_delegation_wait(
                "rejected-bare-w2",
                &target,
            );
            let w1_id = crate::prompt_queue::wait_delivery::queue(
                &mut inner,
                idx,
                crate::prompt_queue::wait_delivery::Source::Delegation(&w1_rec),
                "Bare rejected W1".to_owned(),
            )
            .expect("queue W1");
            let w2_id = crate::prompt_queue::wait_delivery::queue(
                &mut inner,
                idx,
                crate::prompt_queue::wait_delivery::Source::Delegation(&w2_rec),
                "Bare rejected W2".to_owned(),
            )
            .expect("queue W2");
            let record = inner.session_mut_by_index(idx).unwrap();
            for (seq, wid) in [(1_u64, &w1_id), (2_u64, &w2_id)] {
                let pos = record
                    .queued_prompts
                    .iter()
                    .position(|q| q.pending_prompt.id == *wid)
                    .expect("wait in queue");
                let entry = record.queued_prompts.remove(pos).unwrap();
                record.queued_prompt_durability_holds.remove(wid);
                let delivery = record.prompt_deliveries.get_mut(wid).unwrap();
                delivery.disposition = PromptDeliveryDisposition::Rejected;
                delivery.sequence = seq;
                delivery.reason = Some("runtime unavailable".to_owned());
                delivery.entry = Some(entry);
                delivery.turn_generation = Some(seq);
            }
            sync_pending_prompts(record);
            persist_state(&state_path, &inner).expect("persist bare rejected-wait state");
        }
        let boot = boot_before_listen(temp.path());
        let (runtime, prompts) = test_acp_runtime_handle(AcpAgent::Cursor, "bare-rejected-wait");
        boot.state
            .install_test_acp_runtime_override(AcpAgent::Cursor, runtime);
        boot.state
            .run_post_listen_boot()
            .expect("post-listen boot completes");
        let holds: Vec<(String, String)> = {
            let inner = boot.state.inner.lock().unwrap();
            let record = &inner.sessions[inner.find_session_index(&target).unwrap()];
            record
                .queued_prompt_durability_holds
                .iter()
                .map(|(id, hold)| (id.clone(), hold.nonce.clone()))
                .collect()
        };
        for (id, nonce) in holds {
            boot.state
                .settle_queued_prompt_durability(&target, &id, &nonce, Ok(()));
        }
        assert!(
            prompts.try_recv().is_err(),
            "passive rejected wait replacements must not auto-start without an explicit wake"
        );
        {
            let inner = boot.state.inner.lock().unwrap();
            let record = &inner.sessions[inner.find_session_index(&target).unwrap()];
            let texts: Vec<&str> = record
                .queued_prompts
                .iter()
                .map(|q| q.pending_prompt.text.as_str())
                .collect();
            assert_eq!(texts.len(), 3, "expect [W1, W2, U]; got {texts:?}");
            assert!(texts[0].contains("Bare rejected W1"));
            assert!(texts[1].contains("Bare rejected W2"));
            assert!(texts[2].contains("Protected user barrier"));
            assert!(
                record
                    .queued_prompts
                    .iter()
                    .all(|q| !crate::prompt_queue::queued_prompt_held_for_durability(record, q)),
                "durability ACK must release holds for W1 and W2"
            );
        }
        boot.state.shutdown_persist_blocking();
    }

    // Definitively ineligible sessions (pre-I/O hidden AND post-I/O hidden
    // flipped inside the fault hook returning None) purge all ephemeral boot
    // recovery maps/sets under lock (including real seeded
    // `boot_deferred_ordinary_wakes`) without touching durable data, while a
    // paused eligible session with a transient fault retains all entries.
    {
        let temp = TestTempRoot::create("boot-mailbox-ineligible-purge");
        let boot = boot_before_listen(temp.path());
        boot.state
            .run_post_listen_boot()
            .expect("post-listen boot completes");
        let hidden_sid = create_cursor_session(&boot.state, "boot-ineligible-hidden");
        let post_io_hidden_sid =
            create_cursor_session(&boot.state, "boot-ineligible-post-io-hidden");
        let paused_sid = create_cursor_session(&boot.state, "boot-eligible-paused");
        let paused_for_hook = paused_sid.clone();
        let post_io_for_hook = post_io_hidden_sid.clone();
        let state_for_hook = boot.state.clone();
        AppState::set_test_boot_mailbox_recovery_fault_hook(Some(Box::new(
            move |session_id, recovery| {
                if recovery != MailboxWakeupRecovery::AllUnreadAfterBoot {
                    return None;
                }
                if session_id == paused_for_hook {
                    Some(anyhow::anyhow!("persistent transient fault"))
                } else if session_id == post_io_for_hook {
                    // Simulate losing eligibility while mailbox I/O is in
                    // flight, then let `reconcile_mailbox_wakeups_for_session`
                    // return `Ok` so the post-I/O revalidation branch purges it.
                    let mut inner = state_for_hook.inner.lock().unwrap();
                    if let Some(idx) = inner.indexed_session(&post_io_for_hook) {
                        inner.sessions[idx].hidden = true;
                    }
                    None
                } else {
                    None
                }
            },
        )));
        let _clear = DeferResetBootMailboxFaultHook;
        {
            let mut inner = boot.state.inner.lock().unwrap();
            for sid in [&hidden_sid, &post_io_hidden_sid, &paused_sid] {
                let prompt_id = inner.next_message_id();
                let idx = inner.indexed_session(sid).unwrap();
                {
                    let record = inner.session_mut_by_index(idx).unwrap();
                    queue_prompt_on_record_with_source(
                        record,
                        PendingPrompt {
                            id: prompt_id,
                            timestamp: stamp_now(),
                            text: format!("Queued prompt for {sid}"),
                            expanded_text: None,
                            attachments: Vec::new(),
                            source: None,
                            engram_interrupted: false,
                            is_engram_retained: false,
                        },
                        Vec::new(),
                        QueuedPromptSource::User,
                    );
                    sync_pending_prompts(record);
                }
                inner.boot_mailbox_recovery_failed_sessions.insert(
                    sid.clone(),
                    crate::turn::BootSessionRecoveryHold {
                        phase: crate::turn::BootSessionRecoveryPhase::AllUnreadMailbox,
                        reason: "persistent transient fault".to_owned(),
                        proof_ready_for_release: false,
                    },
                );
                crate::turn::record_boot_deferred_ordinary_wake_locked(
                    &mut inner, idx, false, false,
                );
                inner.engram_post_naming_boot_wakes.insert(sid.clone());
                inner
                    .wait_rows
                    .insert_recovered_for_test(&format!("rec-{sid}"), sid);
                inner
                    .wait_rows
                    .insert_rejected_for_test(sid, &format!("rej-{sid}"));
                inner
                    .wait_rows
                    .deferred_test_refresh_sessions
                    .insert(sid.clone());
                assert!(
                    inner.boot_deferred_ordinary_wakes.contains_key(sid),
                    "real deferred ordinary wake must be seeded before retry tick for {sid}"
                );
            }
            let hidden_idx = inner.indexed_session(&hidden_sid).unwrap();
            inner.sessions[hidden_idx].hidden = true;
            let paused_idx = inner.indexed_session(&paused_sid).unwrap();
            inner.sessions[paused_idx].engram.operator_paused = true;
        }
        boot.state.retry_failed_boot_mailbox_recovery_tick();
        {
            let inner = boot.state.inner.lock().unwrap();
            // Both pre-I/O and post-I/O definitively ineligible hidden sessions:
            // all ephemeral boot entries (including `boot_deferred_ordinary_wakes`)
            // must be purged.
            for purged_sid in [&hidden_sid, &post_io_hidden_sid] {
                assert!(
                    !inner
                        .boot_mailbox_recovery_failed_sessions
                        .contains_key(purged_sid),
                    "failed hold must be purged for {purged_sid}"
                );
                assert!(
                    !inner.boot_deferred_ordinary_wakes.contains_key(purged_sid),
                    "boot_deferred_ordinary_wakes must be purged for {purged_sid}"
                );
                assert!(
                    !inner.engram_post_naming_boot_wakes.contains(purged_sid),
                    "engram_post_naming_boot_wakes must be purged for {purged_sid}"
                );
                assert!(
                    !inner
                        .wait_rows
                        .has_recovered_for_session_for_test(purged_sid),
                    "wait_rows.recovered must be purged for {purged_sid}"
                );
                assert!(
                    !inner
                        .wait_rows
                        .has_rejected_for_session_for_test(purged_sid),
                    "wait_rows.rejected must be purged for {purged_sid}"
                );
                assert!(
                    !inner
                        .wait_rows
                        .deferred_test_refresh_sessions
                        .contains(purged_sid),
                    "deferred_test_refresh_sessions must be purged for {purged_sid}"
                );
            }
            // Paused eligible session with transient error: all retained!
            assert!(
                inner
                    .boot_mailbox_recovery_failed_sessions
                    .contains_key(&paused_sid)
            );
            assert!(
                inner.boot_deferred_ordinary_wakes.contains_key(&paused_sid),
                "paused eligible session must retain its seeded boot_deferred_ordinary_wakes"
            );
            assert!(inner.engram_post_naming_boot_wakes.contains(&paused_sid));
            assert!(
                inner
                    .wait_rows
                    .has_recovered_for_session_for_test(&paused_sid)
            );
            assert!(
                inner
                    .wait_rows
                    .has_rejected_for_session_for_test(&paused_sid)
            );
            assert!(
                inner
                    .wait_rows
                    .deferred_test_refresh_sessions
                    .contains(&paused_sid)
            );
        }
        boot.state.shutdown_persist_blocking();
    }

    // Row-bound commit refusal during boot rejected-wait placement (both initial
    // boot and retry after `AllUnreadAfterBoot` refusal):
    // - `target` hits a real synchronous-fallback SQLite own-row rejection
    //   (`UNIQUE constraint failed: messages.session_id, messages.message_id`)
    //   while `healthy_neighbor` commits cleanly and proceeds immediately.
    // - Repeat commit refusal keeps `target` behind the per-session boot barrier
    //   and retains the retry owner with zero overtaking by `U`/continuation
    //   and no duplicate `M`/`R`.
    // - Lifting the row conflict lets the retry commit `W1, W2` and deliver
    //   `M -> R -> W1 -> W2 -> U` once; a repeat retry duplicates nothing.
    for fail_first_boot in [false, true] {
        let label = if fail_first_boot {
            "boot-rejected-wait-commit-refusal-retry"
        } else {
            "boot-rejected-wait-commit-refusal-initial"
        };
        let (temp, project_root, target, mailbox_id, _wait_id, _run_id) =
            seed_persisted_boot_wait(label, true, false, true);
        let mailbox_id = mailbox_id.expect("unread mailbox created");
        let state_path = temp.path().join("termal.sqlite");
        let (neighbor, orig_w1_id, orig_w2_id) = {
            let mut inner = load_state(&state_path).unwrap().expect("persisted state");
            inner.test_run_waits.clear();
            let idx = inner.find_session_index(&target).unwrap();
            let w1_rec = crate::tests::session_stop_idle_wait::seeded_delegation_wait(
                "commit-refusal-w1",
                &target,
            );
            let w2_rec = crate::tests::session_stop_idle_wait::seeded_delegation_wait(
                "commit-refusal-w2",
                &target,
            );
            let w1_id = crate::prompt_queue::wait_delivery::queue(
                &mut inner,
                idx,
                crate::prompt_queue::wait_delivery::Source::Delegation(&w1_rec),
                "Commit-refusal rejected W1".to_owned(),
            )
            .expect("queue W1");
            let w2_id = crate::prompt_queue::wait_delivery::queue(
                &mut inner,
                idx,
                crate::prompt_queue::wait_delivery::Source::Delegation(&w2_rec),
                "Commit-refusal rejected W2".to_owned(),
            )
            .expect("queue W2");
            let record = inner.session_mut_by_index(idx).unwrap();
            for msg_id in ["body-0", "body-1", "body-2"] {
                push_message_on_record(
                    record,
                    Message::Text {
                        id: msg_id.to_owned(),
                        timestamp: stamp_now(),
                        author: Author::Assistant,
                        text: format!("retained {msg_id}"),
                        expanded_text: None,
                        source: None,
                        attachments: Vec::new(),
                    },
                );
            }
            for (seq, wid) in [(1_u64, &w1_id), (2_u64, &w2_id)] {
                let pos = record
                    .queued_prompts
                    .iter()
                    .position(|q| q.pending_prompt.id == *wid)
                    .expect("wait in queue");
                let entry = record.queued_prompts.remove(pos).unwrap();
                record.queued_prompt_durability_holds.remove(wid);
                let delivery = record.prompt_deliveries.get_mut(wid).unwrap();
                delivery.disposition = PromptDeliveryDisposition::Rejected;
                delivery.sequence = seq;
                delivery.reason = Some("runtime unavailable".to_owned());
                delivery.entry = Some(entry);
                delivery.turn_generation = Some(seq);
            }
            sync_pending_prompts(record);
            record.session.status = SessionStatus::Active;

            // Create a healthy sibling root session (different ACP agent so
            // prompt channels stay strictly isolated) with an orphaned workflow
            // prompt to prove neighbor refusal is not its error and healthy
            // sessions proceed immediately.
            let neighbor = inner
                .create_session(
                    Agent::Gemini,
                    None,
                    project_root.to_string_lossy().into_owned(),
                    None,
                    None,
                )
                .session
                .id;
            let n_idx = inner.find_session_index(&neighbor).unwrap();
            let n_orch_id = inner.next_message_id();
            let n_record = inner.session_mut_by_index(n_idx).unwrap();
            queue_prompt_on_record_with_source(
                n_record,
                PendingPrompt {
                    id: n_orch_id,
                    timestamp: stamp_now(),
                    text: "Healthy neighbor workflow prompt".to_owned(),
                    expanded_text: None,
                    attachments: Vec::new(),
                    source: None,
                    engram_interrupted: false,
                    is_engram_retained: false,
                },
                Vec::new(),
                QueuedPromptSource::Orchestrator,
            );
            sync_pending_prompts(n_record);

            persist_state(&state_path, &inner).expect("persist commit-refusal boot state");
            (neighbor, w1_id, w2_id)
        };

        let mut boot = boot_before_listen(temp.path());
        let (target_runtime, target_prompts) = test_acp_runtime_handle(AcpAgent::Cursor, label);
        let (neighbor_runtime, neighbor_prompts) =
            test_acp_runtime_handle(AcpAgent::Gemini, &format!("{label}-neighbor"));
        boot.state
            .install_test_acp_runtime_override(AcpAgent::Cursor, target_runtime);
        boot.state
            .install_test_acp_runtime_override(AcpAgent::Gemini, neighbor_runtime);

        // Route commits through synchronous fallback, then introduce a real
        // row-level transcript conflict on `target` ONLY right after
        // `AllUnreadAfterBoot` commits M cleanly so `requeue_boot_rejected_wait_rows`
        // hits `target`'s own-row rejection while `neighbor` commits cleanly.
        let (dead_tx, dead_rx) = mpsc::channel();
        drop(dead_rx);
        let live_persist_tx = std::mem::replace(&mut boot.state.persist_tx, dead_tx);
        {
            let mut inner = boot.state.inner.lock().unwrap();
            // Seed a post-naming continuation wake on `target` to verify
            // neither `U` nor continuation overtakes while `W1, W2` stay held.
            inner.engram_post_naming_boot_wakes.insert(target.clone());
        }
        let state_for_corrupt = boot.state.clone();
        let target_for_corrupt = target.clone();
        let mut corrupted_once = false;
        AppState::set_test_wake_queue_mark_fault_hook(Some(Box::new(
            move |session_id, _mailbox_id, recovery| {
                if !corrupted_once
                    && session_id == target_for_corrupt
                    && recovery == MailboxWakeupRecovery::AllUnreadAfterBoot
                {
                    corrupted_once = true;
                    let mut inner = state_for_corrupt.inner.lock().unwrap();
                    let idx = inner.find_session_index(&target_for_corrupt).unwrap();
                    let record = inner.session_mut_by_index(idx).unwrap();
                    record.session.messages.remove(0);
                    push_message_on_record(
                        record,
                        Message::Text {
                            id: "body-2".to_owned(),
                            timestamp: stamp_now(),
                            author: Author::You,
                            text: "conflicting body-2".to_owned(),
                            expanded_text: None,
                            source: None,
                            attachments: Vec::new(),
                        },
                    );
                }
                None
            },
        )));
        struct ClearWakeMarkHook;
        impl Drop for ClearWakeMarkHook {
            fn drop(&mut self) {
                AppState::set_test_wake_queue_mark_fault_hook(None);
            }
        }
        let _clear_mark_hook = ClearWakeMarkHook;

        let target_for_fault = target.clone();
        let mut failed_once = false;
        let mut mailbox_retry_attempts = 0usize;
        let attempts_counter = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let attempts_for_hook = attempts_counter.clone();
        if fail_first_boot {
            AppState::set_test_boot_mailbox_recovery_fault_hook(Some(Box::new(
                move |session_id, recovery| {
                    if session_id == target_for_fault
                        && recovery == MailboxWakeupRecovery::AllUnreadAfterBoot
                    {
                        attempts_for_hook.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        if !failed_once {
                            failed_once = true;
                            Some(anyhow::anyhow!("injected first-boot mailbox refusal"))
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                },
            )));
        }
        let _clear = DeferResetBootMailboxFaultHook;

        boot.state
            .run_post_listen_boot()
            .expect("post-listen boot completes");

        // Healthy neighbor MUST proceed immediately even while `target` stays held!
        let AcpRuntimeCommand::Prompt(neighbor_turn) = phase_sync::receive(
            &neighbor_prompts,
            "healthy neighbor proceeds through global boot release despite target commit refusal",
        ) else {
            panic!("expected healthy neighbor workflow prompt");
        };
        assert!(
            neighbor_turn
                .prompt
                .contains("Healthy neighbor workflow prompt")
        );
        let _ = &neighbor;

        // If first boot failed mailbox read, trigger first retry so M and R are
        // placed and W hits the real row-bound commit refusal on retry.
        if fail_first_boot {
            assert!(
                target_prompts.try_recv().is_err(),
                "target must not start before first retry"
            );
            boot.state.provider_capacity_retry_tick(chrono::Utc::now());
            mailbox_retry_attempts = attempts_counter.load(std::sync::atomic::Ordering::SeqCst);
            assert_eq!(
                mailbox_retry_attempts, 2,
                "initial boot + first retry should have invoked AllUnreadAfterBoot twice"
            );
        }

        // Target MUST still be held behind the per-session barrier after its
        // first W commit refusal (zero starts, zero overtaking by U or continuation).
        assert!(
            target_prompts.try_recv().is_err(),
            "target must stay held behind boot barrier after W commit refusal ({label})"
        );
        {
            let inner = boot.state.inner.lock().unwrap();
            assert!(
                !inner.boot_queue_predecessors_ready_for_session(&target),
                "target barrier must remain closed after W commit refusal ({label})"
            );
            assert!(
                inner
                    .boot_mailbox_recovery_failed_sessions
                    .contains_key(&target),
                "target must retain its retry owner after W commit refusal ({label})"
            );
            assert!(
                inner.wait_rows.has_rejected_for_session_for_test(&target),
                "target rejected markers W1/W2 must be restored after rollback ({label})"
            );
            let record = &inner.sessions[inner.find_session_index(&target).unwrap()];
            assert!(
                !record
                    .queued_prompts
                    .iter()
                    .any(|q| q.pending_prompt.text.contains("Commit-refusal rejected")),
                "W1/W2 must be rolled back from queue after commit refusal ({label})"
            );
            assert!(record.prompt_deliveries.contains_key(&orig_w1_id));
            assert!(record.prompt_deliveries.contains_key(&orig_w2_id));
        }

        // Repeat retry while row conflict is still active: must fail again,
        // stay held, NOT duplicate M/R, and NOT re-run AllUnreadAfterBoot!
        boot.state.provider_capacity_retry_tick(chrono::Utc::now());
        assert!(
            target_prompts.try_recv().is_err(),
            "repeat W commit refusal must keep target held with zero starts ({label})"
        );
        if fail_first_boot {
            assert_eq!(
                attempts_counter.load(std::sync::atomic::Ordering::SeqCst),
                mailbox_retry_attempts,
                "repeat retry in RejectedWaitPlacement phase must not re-run AllUnreadAfterBoot"
            );
        }
        {
            let inner = boot.state.inner.lock().unwrap();
            assert!(!inner.boot_queue_predecessors_ready_for_session(&target));
            assert!(
                inner
                    .boot_mailbox_recovery_failed_sessions
                    .contains_key(&target)
            );
            let record = &inner.sessions[inner.find_session_index(&target).unwrap()];
            let mail_count = record
                .queued_prompts
                .iter()
                .filter(|q| q.pending_prompt.text.contains(&mailbox_id))
                .count();
            let restart_count = record
                .queued_prompts
                .iter()
                .filter(|q| q.pending_prompt.text.contains("[TermAl restart recovery]"))
                .count();
            assert_eq!(
                mail_count, 1,
                "must not duplicate M across repeat W retries"
            );
            assert_eq!(
                restart_count, 1,
                "must not duplicate R across repeat W retries"
            );
        }

        // Lift the controlled row conflict while STAYING on synchronous fallback
        // (`dead_tx`): `commit_session_locked_with_dispatch` returns
        // `PersistDispatch::Synchronous`, settles W1 and W2 under the same lock
        // with full passive ACK semantics (NO `WorkerStopped`, NO manual settle),
        // opens the barrier, and delivers M -> R -> W1 -> W2 -> U once.
        {
            let mut inner = boot.state.inner.lock().unwrap();
            let idx = inner.find_session_index(&target).unwrap();
            let record = inner.session_mut_by_index(idx).unwrap();
            let last_idx = record.session.messages.len() - 1;
            record.session.messages.remove(last_idx);
            record.session.messages.insert(
                0,
                Message::Text {
                    id: "body-0".to_owned(),
                    timestamp: stamp_now(),
                    author: Author::Assistant,
                    text: "retained body-0".to_owned(),
                    expanded_text: None,
                    source: None,
                    attachments: Vec::new(),
                },
            );
            record.message_positions = build_message_positions(&record.session.messages);
        }

        boot.state.provider_capacity_retry_tick(chrono::Utc::now());
        if fail_first_boot {
            assert_eq!(
                attempts_counter.load(std::sync::atomic::Ordering::SeqCst),
                mailbox_retry_attempts,
                "succeeding W-only retry must still not re-run AllUnreadAfterBoot"
            );
        }
        {
            let inner = boot.state.inner.lock().unwrap();
            let record = &inner.sessions[inner.find_session_index(&target).unwrap()];
            let settled_waits: Vec<_> = record
                .queued_prompts
                .iter()
                .filter(|q| q.pending_prompt.text.contains("Commit-refusal rejected"))
                .map(|q| q.pending_prompt.id.clone())
                .collect();
            assert_eq!(
                settled_waits.len(),
                2,
                "both W1 and W2 must be queued after synchronous commit"
            );
            for wid in settled_waits {
                let hold = record
                    .queued_prompt_durability_holds
                    .get(&wid)
                    .expect("synchronous wait keeps acknowledged standalone marker");
                assert!(
                    hold.acknowledged,
                    "synchronous fallback must passively ACK `{wid}` without manual settle"
                );
                assert!(
                    hold.failure.is_none(),
                    "synchronous fallback must never record WorkerStopped on `{wid}`: {:?}",
                    hold.failure
                );
                let resume = record
                    .prompt_deliveries
                    .get(&wid)
                    .and_then(|d| d.wait_resume.as_ref())
                    .expect("wait resume receipt exists");
                assert!(
                    !resume.awaiting_row,
                    "synchronous fallback must clear awaiting_row on `{wid}`"
                );
            }
        }
        let AcpRuntimeCommand::Prompt(m_turn) = phase_sync::receive(
            &target_prompts,
            "after W synchronous commit succeeds, unread mail M delivers first",
        ) else {
            panic!("expected M first");
        };
        assert!(m_turn.prompt.contains(&mailbox_id));

        // Repeat retry tick after recovery must be a complete no-op.
        boot.state.provider_capacity_retry_tick(chrono::Utc::now());
        assert!(target_prompts.try_recv().is_err());

        // Restore the live persist worker for subsequent write-ahead handoffs
        // during queue drain, and settle ONLY the non-wait restart-recovery
        // prompt `R` (queued while `dead_tx` was active); W1 and W2 were
        // already passively ACKed synchronously without manual settlement.
        boot.state.persist_tx = live_persist_tx;
        let restart_hold: Option<(String, String)> = {
            let inner = boot.state.inner.lock().unwrap();
            let record = &inner.sessions[inner.find_session_index(&target).unwrap()];
            record
                .restart_recovery
                .as_ref()
                .and_then(|r| r.prompt_id.as_ref())
                .and_then(|r_id| {
                    record
                        .queued_prompt_durability_holds
                        .get(r_id)
                        .filter(|h| !h.acknowledged)
                        .map(|h| (r_id.clone(), h.nonce.clone()))
                })
        };
        if let Some((r_id, r_nonce)) = restart_hold {
            boot.state
                .settle_queued_prompt_durability(&target, &r_id, &r_nonce, Ok(()));
        }

        // Drain R -> W1 -> W2 -> U directly (ZERO manual settlement for W1/W2).
        finish_active_session_turn(&boot.state, &target);
        let AcpRuntimeCommand::Prompt(r_turn) = phase_sync::receive(
            &target_prompts,
            "restart recovery R runs second after W commit succeeds",
        ) else {
            panic!("expected R second");
        };
        assert!(r_turn.prompt.contains("[TermAl restart recovery]"));
        finish_active_session_turn(&boot.state, &target);
        let AcpRuntimeCommand::Prompt(w1_turn) = phase_sync::receive(
            &target_prompts,
            "rejected wait W1 runs third in ascending sequence order",
        ) else {
            panic!("expected W1 third");
        };
        assert!(w1_turn.prompt.contains("Commit-refusal rejected W1"));
        finish_active_session_turn(&boot.state, &target);
        let AcpRuntimeCommand::Prompt(w2_turn) = phase_sync::receive(
            &target_prompts,
            "rejected wait W2 runs fourth in ascending sequence order",
        ) else {
            panic!("expected W2 fourth");
        };
        assert!(w2_turn.prompt.contains("Commit-refusal rejected W2"));
        finish_active_session_turn(&boot.state, &target);
        let AcpRuntimeCommand::Prompt(u_turn) = phase_sync::receive(
            &target_prompts,
            "ordinary User successor U runs fifth after W1 and W2",
        ) else {
            panic!("expected U fifth");
        };
        assert!(u_turn.prompt.contains("Protected user barrier"));
        finish_active_session_turn(&boot.state, &target);
        assert!(target_prompts.try_recv().is_err());
        boot.state.shutdown_persist_blocking();
    }
}

#[test]
fn boot_rejected_wait_live_writer_and_held_child_recovery() {
    struct ClearDurabilityResultHook;
    impl Drop for ClearDurabilityResultHook {
        fn drop(&mut self) {
            crate::TEST_QUEUED_PROMPT_DURABILITY_RESULT_HOOK.with(|slot| *slot.borrow_mut() = None);
            crate::TEST_QUEUED_PROMPT_DURABILITY_AFTER_SETTLE
                .with(|slot| *slot.borrow_mut() = None);
            crate::TEST_QUEUED_PROMPT_FENCE_CLOCK_SHARED.with(|slot| *slot.borrow_mut() = None);
        }
    }

    // Subcase A1: Real SQLite own-row rejection on the LIVE persistence worker
    // (NO swapping `persist_tx`, NO manual `settle_queued_prompt_durability`)
    // keeps `target` held behind `RejectedWaitPlacement` while healthy
    // `neighbor` proceeds immediately; repairing `target`'s row lets the retry
    // tick prove W1 and W2 through the live writer and deliver M->R->W1->W2->U.
    {
        let label = "boot-rejected-wait-live-writer-row-reject";
        let (temp, project_root, target, mailbox_id, _wait_id, _run_id) =
            seed_persisted_boot_wait(label, true, false, true);
        let mailbox_id = mailbox_id.expect("unread mailbox created");
        let state_path = temp.path().join("termal.sqlite");
        {
            let mut inner = load_state(&state_path).unwrap().expect("persisted state");
            inner.test_run_waits.clear();
            let idx = inner.find_session_index(&target).unwrap();
            let w1_rec = crate::tests::session_stop_idle_wait::seeded_delegation_wait(
                "live-writer-w1",
                &target,
            );
            let w2_rec = crate::tests::session_stop_idle_wait::seeded_delegation_wait(
                "live-writer-w2",
                &target,
            );
            let w1_id = crate::prompt_queue::wait_delivery::queue(
                &mut inner,
                idx,
                crate::prompt_queue::wait_delivery::Source::Delegation(&w1_rec),
                "Live-writer rejected W1".to_owned(),
            )
            .expect("queue W1");
            let w2_id = crate::prompt_queue::wait_delivery::queue(
                &mut inner,
                idx,
                crate::prompt_queue::wait_delivery::Source::Delegation(&w2_rec),
                "Live-writer rejected W2".to_owned(),
            )
            .expect("queue W2");
            inner.wait_rows.delegations.clear();
            let record = inner.session_mut_by_index(idx).unwrap();
            for msg_id in ["body-0", "body-1", "body-2"] {
                push_message_on_record(
                    record,
                    Message::Text {
                        id: msg_id.to_owned(),
                        timestamp: stamp_now(),
                        author: Author::Assistant,
                        text: format!("retained {msg_id}"),
                        expanded_text: None,
                        source: None,
                        attachments: Vec::new(),
                    },
                );
            }
            for (seq, wid) in [(1_u64, &w1_id), (2_u64, &w2_id)] {
                let pos = record
                    .queued_prompts
                    .iter()
                    .position(|q| q.pending_prompt.id == *wid)
                    .expect("wait in queue");
                let entry = record.queued_prompts.remove(pos).unwrap();
                record.queued_prompt_durability_holds.remove(wid);
                let delivery = record.prompt_deliveries.get_mut(wid).unwrap();
                delivery.disposition = PromptDeliveryDisposition::Rejected;
                delivery.sequence = seq;
                delivery.reason = Some("runtime unavailable".to_owned());
                delivery.entry = Some(entry);
                delivery.turn_generation = Some(seq);
            }
            // Pre-persist restart-recovery prompt `R` ahead of `U` (restored
            // queue holds are already acknowledged on reload) so the invalid
            // SQLite row injection isolates W1/W2 live-writer failure cleanly.
            let r_id = "pre-persisted-restart-recovery".to_owned();
            queue_prompt_on_record_with_source(
                record,
                PendingPrompt {
                    id: r_id.clone(),
                    timestamp: stamp_now(),
                    text: "[TermAl restart recovery]\nPersisted restart notice".to_owned(),
                    expanded_text: None,
                    attachments: Vec::new(),
                    source: None,
                    engram_interrupted: false,
                    is_engram_retained: false,
                },
                Vec::new(),
                QueuedPromptSource::Orchestrator,
            );
            let r_entry = record.queued_prompts.pop_back().unwrap();
            record.queued_prompts.push_front(r_entry);
            record.restart_recovery = Some(crate::session::SessionRestartRecovery {
                notice: "Persisted restart notice".to_owned(),
                restarted_at: stamp_now(),
                queued_prompt_count: 1,
                prompt_id: Some(r_id),
            });
            sync_pending_prompts(record);
            record.session.status = SessionStatus::Idle;

            let neighbor = inner
                .create_session(
                    Agent::Gemini,
                    None,
                    project_root.to_string_lossy().into_owned(),
                    None,
                    None,
                )
                .session
                .id;
            let n_idx = inner.find_session_index(&neighbor).unwrap();
            let n_orch_id = inner.next_message_id();
            let n_record = inner.session_mut_by_index(n_idx).unwrap();
            queue_prompt_on_record_with_source(
                n_record,
                PendingPrompt {
                    id: n_orch_id,
                    timestamp: stamp_now(),
                    text: "Live-writer healthy neighbor prompt".to_owned(),
                    expanded_text: None,
                    attachments: Vec::new(),
                    source: None,
                    engram_interrupted: false,
                    is_engram_retained: false,
                },
                Vec::new(),
                QueuedPromptSource::Orchestrator,
            );
            sync_pending_prompts(n_record);
            persist_state(&state_path, &inner).expect("persist live-writer boot state");
        }

        let boot = boot_before_listen(temp.path());
        let (target_runtime, target_prompts) = test_acp_runtime_handle(AcpAgent::Cursor, label);
        let (neighbor_runtime, neighbor_prompts) =
            test_acp_runtime_handle(AcpAgent::Gemini, &format!("{label}-neighbor"));
        boot.state
            .install_test_acp_runtime_override(AcpAgent::Cursor, target_runtime);
        boot.state
            .install_test_acp_runtime_override(AcpAgent::Gemini, neighbor_runtime);

        // Observe real live-writer fence rejections deterministically without
        // replacing `persist_tx` or calling `settle_queued_prompt_durability`.
        // Use a scripted clock so the live writer's rejected-row fences expire
        // deterministically without waiting 30s of wall clock time.
        let fence_clock = EngramBudgetClock::scripted();
        crate::TEST_QUEUED_PROMPT_FENCE_CLOCK_SHARED
            .with(|slot| *slot.borrow_mut() = Some(fence_clock.clone()));
        let (settled_tx, settled_rx) = mpsc::channel();
        let target_for_settle = target.clone();
        crate::TEST_QUEUED_PROMPT_DURABILITY_AFTER_SETTLE.with(|slot| {
            *slot.borrow_mut() = Some(Arc::new(move |sid, pid, _nonce| {
                if sid == target_for_settle {
                    let _ = settled_tx.send(pid.to_owned());
                }
            }));
        });
        let _clear_hook = ClearDurabilityResultHook;

        // Introduce `target`'s duplicate transcript identity right AFTER
        // `AllUnreadAfterBoot` commits and confirms M cleanly on the live
        // writer so `requeue_boot_rejected_wait_rows` exercises the live
        // writer's rejected-row fence handling for W1 and W2.
        struct ClearWakeMarkHook;
        impl Drop for ClearWakeMarkHook {
            fn drop(&mut self) {
                AppState::set_test_wake_queue_mark_fault_hook(None);
            }
        }
        let _clear_mark_hook = ClearWakeMarkHook;
        let state_for_corrupt = boot.state.clone();
        let target_for_corrupt = target.clone();
        let mut corrupted_once = false;
        AppState::set_test_wake_queue_mark_fault_hook(Some(Box::new(
            move |sid, _mailbox_id, recovery| {
                if !corrupted_once
                    && sid == target_for_corrupt
                    && recovery == MailboxWakeupRecovery::AllUnreadAfterBoot
                {
                    corrupted_once = true;
                    let mut inner = state_for_corrupt.inner.lock().unwrap();
                    let idx = inner.find_session_index(&target_for_corrupt).unwrap();
                    let record = inner.session_mut_by_index(idx).unwrap();
                    record.session.messages.remove(0);
                    push_message_on_record(
                        record,
                        Message::Text {
                            id: "body-2".to_owned(),
                            timestamp: stamp_now(),
                            author: Author::You,
                            text: "conflicting body-2 on live writer".to_owned(),
                            expanded_text: None,
                            source: None,
                            attachments: Vec::new(),
                        },
                    );
                }
                None
            },
        )));

        boot.state
            .run_post_listen_boot()
            .expect("post-listen boot completes");

        let AcpRuntimeCommand::Prompt(neighbor_turn) = phase_sync::receive(
            &neighbor_prompts,
            "healthy neighbor starts immediately while target awaits live writer proof",
        ) else {
            panic!("expected healthy neighbor turn");
        };
        assert!(
            neighbor_turn
                .prompt
                .contains("Live-writer healthy neighbor prompt")
        );

        // Advance the scripted fence clock past the durability budget and wake
        // the live writer so both rejected-row fences settle `Deadline`
        // immediately without waiting 30s of real time.
        fence_clock
            .advance(crate::prompt_queue::QUEUED_PROMPT_DURABILITY_BUDGET + Duration::from_secs(1));
        let _ = boot.state.persist_tx.send(PersistRequest::Delta);

        // Wait deterministically for BOTH live-writer failure settlements to complete.
        let _ = phase_sync::receive(
            &settled_rx,
            "first live-writer failure settlement finished on invalid row",
        );
        let _ = phase_sync::receive(
            &settled_rx,
            "second live-writer failure settlement finished on invalid row",
        );

        // Clear the shared scripted clock before retrying on the repaired row.
        crate::TEST_QUEUED_PROMPT_FENCE_CLOCK_SHARED.with(|slot| *slot.borrow_mut() = None);

        {
            let inner = boot.state.inner.lock().unwrap();
            assert!(
                !inner.boot_queue_predecessors_ready_for_session(&target),
                "live writer BackgroundQueued must keep target barrier closed until W proofs succeed"
            );
            assert!(
                inner
                    .boot_mailbox_recovery_failed_sessions
                    .contains_key(&target),
                "target must keep RejectedWaitPlacement hold while awaiting live writer proof"
            );
            let record = &inner.sessions[inner.find_session_index(&target).unwrap()];
            let pending_ids = inner
                .wait_rows
                .pending_boot_rejected_proofs
                .get(&target)
                .expect("both boot-placed waits remain tracked");
            assert_eq!(pending_ids.len(), 2);
            for pid in pending_ids {
                assert!(
                    record
                        .queued_prompt_durability_holds
                        .get(pid)
                        .is_some_and(|h| !h.acknowledged && h.failure.is_some()),
                    "live-writer row rejection must record hold failure on `{pid}`"
                );
            }
        }
        assert!(
            target_prompts.try_recv().is_err(),
            "target must not dispatch before live writer proves W1/W2"
        );

        // Repair the row conflict and run the existing retry tick so the live
        // writer proves W1 and W2 and opens the barrier automatically.
        {
            let mut inner = boot.state.inner.lock().unwrap();
            let idx = inner.find_session_index(&target).unwrap();
            let record = inner.session_mut_by_index(idx).unwrap();
            let last_idx = record.session.messages.len() - 1;
            record.session.messages.remove(last_idx);
            record.session.messages.insert(
                0,
                Message::Text {
                    id: "body-0".to_owned(),
                    timestamp: stamp_now(),
                    author: Author::Assistant,
                    text: "retained body-0".to_owned(),
                    expanded_text: None,
                    source: None,
                    attachments: Vec::new(),
                },
            );
            record.message_positions = build_message_positions(&record.session.messages);
        }

        boot.state.provider_capacity_retry_tick(chrono::Utc::now());
        let AcpRuntimeCommand::Prompt(m_turn) = phase_sync::receive(
            &target_prompts,
            "after live writer proves W1 and W2 on retry, M delivers first",
        ) else {
            panic!("expected M first");
        };
        assert!(m_turn.prompt.contains(&mailbox_id));
        finish_active_session_turn(&boot.state, &target);
        let AcpRuntimeCommand::Prompt(r_turn) =
            phase_sync::receive(&target_prompts, "R delivers second on live writer")
        else {
            panic!("expected R second");
        };
        assert!(r_turn.prompt.contains("[TermAl restart recovery]"));
        finish_active_session_turn(&boot.state, &target);
        let AcpRuntimeCommand::Prompt(w1_turn) =
            phase_sync::receive(&target_prompts, "W1 delivers third on live writer")
        else {
            panic!("expected W1 third");
        };
        assert!(w1_turn.prompt.contains("Live-writer rejected W1"));
        finish_active_session_turn(&boot.state, &target);
        let AcpRuntimeCommand::Prompt(w2_turn) =
            phase_sync::receive(&target_prompts, "W2 delivers fourth on live writer")
        else {
            panic!("expected W2 fourth");
        };
        assert!(w2_turn.prompt.contains("Live-writer rejected W2"));
        finish_active_session_turn(&boot.state, &target);
        let AcpRuntimeCommand::Prompt(u_turn) =
            phase_sync::receive(&target_prompts, "U delivers fifth on live writer")
        else {
            panic!("expected U fifth");
        };
        assert!(u_turn.prompt.contains("Protected user barrier"));
        finish_active_session_turn(&boot.state, &target);
        assert!(target_prompts.try_recv().is_err());
        drop(_clear_hook);
        boot.state.shutdown_persist_blocking();
    }

    // Subcase A2: Controlled live-writer partial ACK (`W1` succeeds, `W2`
    // fails) -> barrier stays closed -> retry retries ONLY `W2` at the same ID
    // and FIFO position with a fresh nonce (never touching `W1` or duplicating
    // `M`/`R`) -> stale ACK with old nonce is ignored -> fresh live-writer ACK
    // opens the barrier and delivers M -> R -> W1 -> W2 -> U once.
    {
        let label = "boot-rejected-wait-live-writer-partial-ack-retry";
        let (temp, _project_root, target, mailbox_id, _wait_id, _run_id) =
            seed_persisted_boot_wait(label, true, false, true);
        let mailbox_id = mailbox_id.expect("unread mailbox created");
        let state_path = temp.path().join("termal.sqlite");
        {
            let mut inner = load_state(&state_path).unwrap().expect("persisted state");
            inner.test_run_waits.clear();
            let idx = inner.find_session_index(&target).unwrap();
            let w1_rec = crate::tests::session_stop_idle_wait::seeded_delegation_wait(
                "partial-ack-w1",
                &target,
            );
            let w2_rec = crate::tests::session_stop_idle_wait::seeded_delegation_wait(
                "partial-ack-w2",
                &target,
            );
            let w1_id = crate::prompt_queue::wait_delivery::queue(
                &mut inner,
                idx,
                crate::prompt_queue::wait_delivery::Source::Delegation(&w1_rec),
                "Partial-ACK W1".to_owned(),
            )
            .expect("queue W1");
            let w2_id = crate::prompt_queue::wait_delivery::queue(
                &mut inner,
                idx,
                crate::prompt_queue::wait_delivery::Source::Delegation(&w2_rec),
                "Partial-ACK W2".to_owned(),
            )
            .expect("queue W2");
            inner.wait_rows.delegations.clear();
            let record = inner.session_mut_by_index(idx).unwrap();
            for (seq, wid) in [(1_u64, &w1_id), (2_u64, &w2_id)] {
                let pos = record
                    .queued_prompts
                    .iter()
                    .position(|q| q.pending_prompt.id == *wid)
                    .expect("wait in queue");
                let entry = record.queued_prompts.remove(pos).unwrap();
                record.queued_prompt_durability_holds.remove(wid);
                let delivery = record.prompt_deliveries.get_mut(wid).unwrap();
                delivery.disposition = PromptDeliveryDisposition::Rejected;
                delivery.sequence = seq;
                delivery.reason = Some("runtime unavailable".to_owned());
                delivery.entry = Some(entry);
                delivery.turn_generation = Some(seq);
            }
            sync_pending_prompts(record);
            record.session.status = SessionStatus::Active;
            persist_state(&state_path, &inner).expect("persist partial-ack state");
        }

        let boot = boot_before_listen(temp.path());
        let (target_runtime, target_prompts) = test_acp_runtime_handle(AcpAgent::Cursor, label);
        boot.state
            .install_test_acp_runtime_override(AcpAgent::Cursor, target_runtime);

        let observed_fences: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
        let (w1_ok_tx, w1_ok_rx) = mpsc::channel();
        let (w2_fail_tx, w2_fail_rx) = mpsc::channel();
        let (w2_retry_gate_tx, w2_retry_gate_rx) = mpsc::channel();
        let (w2_retry_release_tx, w2_retry_release_rx) = mpsc::channel();
        let w2_retry_release_rx = Arc::new(Mutex::new(w2_retry_release_rx));
        let w2_id_slot: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let failed_w2_once = Arc::new(std::sync::atomic::AtomicBool::new(false));

        let observed_for_hook = observed_fences.clone();
        let target_for_hook = target.clone();
        let w2_id_for_hook = w2_id_slot.clone();
        let failed_w2_for_hook = failed_w2_once.clone();
        let release_for_hook = w2_retry_release_rx.clone();
        let state_for_hook = boot.state.clone();
        crate::TEST_QUEUED_PROMPT_DURABILITY_RESULT_HOOK.with(|slot| {
            *slot.borrow_mut() = Some(Arc::new(move |sid, pid, nonce, res| {
                if sid != target_for_hook {
                    return res;
                }
                let prompt_text = {
                    let inner = state_for_hook.inner.lock().unwrap();
                    inner
                        .find_session_index(sid)
                        .and_then(|idx| {
                            inner.sessions[idx]
                                .queued_prompts
                                .iter()
                                .find(|q| q.pending_prompt.id == pid)
                                .map(|q| q.pending_prompt.text.clone())
                        })
                        .unwrap_or_default()
                };
                if prompt_text.contains("Partial-ACK W1") {
                    observed_for_hook
                        .lock()
                        .unwrap()
                        .push((pid.to_owned(), nonce.to_owned()));
                    let _ = w1_ok_tx.send((pid.to_owned(), nonce.to_owned()));
                    return res;
                }
                if !prompt_text.contains("Partial-ACK W2") {
                    return res;
                }
                observed_for_hook
                    .lock()
                    .unwrap()
                    .push((pid.to_owned(), nonce.to_owned()));
                *w2_id_for_hook.lock().unwrap() = Some(pid.to_owned());
                if !failed_w2_for_hook.swap(true, std::sync::atomic::Ordering::SeqCst) {
                    let _ = w2_fail_tx.send((pid.to_owned(), nonce.to_owned()));
                    return Err(crate::persist::PersistFenceError::WriteFailed(
                        "injected controlled W2 proof failure".to_owned(),
                    ));
                }
                let _ = w2_retry_gate_tx.send((pid.to_owned(), nonce.to_owned()));
                phase_sync::receive(
                    &release_for_hook.lock().unwrap(),
                    "release gated W2 fresh live-writer proof",
                );
                res
            }));
        });
        let (after_settle_tx, after_settle_rx) = mpsc::channel();
        let target_for_after = target.clone();
        crate::TEST_QUEUED_PROMPT_DURABILITY_AFTER_SETTLE.with(|slot| {
            *slot.borrow_mut() = Some(Arc::new(move |sid, pid, _nonce| {
                if sid == target_for_after {
                    let _ = after_settle_tx.send(pid.to_owned());
                }
            }));
        });
        let _clear_hook = ClearDurabilityResultHook;

        boot.state
            .run_post_listen_boot()
            .expect("post-listen boot completes");

        let (w1_new_id, w1_nonce) =
            phase_sync::receive(&w1_ok_rx, "W1 live-writer fence resolved Ok");
        let (w2_new_id, w2_old_nonce) =
            phase_sync::receive(&w2_fail_rx, "W2 live-writer fence failed once");

        // Wait deterministically for ALL 3 initial settlements (R, W1, W2) to finish.
        let _ = phase_sync::receive(&after_settle_rx, "first initial settlement finished");
        let _ = phase_sync::receive(&after_settle_rx, "second initial settlement finished");
        let _ = phase_sync::receive(&after_settle_rx, "third initial settlement finished");
        {
            let inner = boot.state.inner.lock().unwrap();
            let record = &inner.sessions[inner.find_session_index(&target).unwrap()];
            assert!(
                record
                    .queued_prompt_durability_holds
                    .get(&w1_new_id)
                    .is_some_and(|h| h.acknowledged && h.failure.is_none()),
                "W1 must be acknowledged on live writer"
            );
            assert!(
                record
                    .queued_prompt_durability_holds
                    .get(&w2_new_id)
                    .is_some_and(|h| !h.acknowledged && h.failure.is_some()),
                "W2 must record failure while staying unacknowledged"
            );
        }

        let w2_pos_before_retry = {
            let inner = boot.state.inner.lock().unwrap();
            assert!(
                !inner.boot_queue_predecessors_ready_for_session(&target),
                "barrier must remain closed after partial ACK (W1 ok, W2 failed)"
            );
            let record = &inner.sessions[inner.find_session_index(&target).unwrap()];
            record
                .queued_prompts
                .iter()
                .position(|q| q.pending_prompt.id == w2_new_id)
                .expect("W2 remains queued at its FIFO slot")
        };
        assert!(
            target_prompts.try_recv().is_err(),
            "target must not dispatch while W2 proof failed"
        );

        // Retry tick MUST retry ONLY W2 at the same ID & FIFO position with a
        // fresh nonce, leaving W1 untouched and never duplicating M or R.
        observed_fences.lock().unwrap().clear();
        boot.state.provider_capacity_retry_tick(chrono::Utc::now());

        let (w2_retry_id, w2_new_nonce) =
            phase_sync::receive(&w2_retry_gate_rx, "W2 retry fence reached settlement");
        assert_eq!(w2_retry_id, w2_new_id, "retry must reuse W2's exact ID");
        assert_ne!(
            w2_new_nonce, w2_old_nonce,
            "retry must bind a fresh proof nonce for W2"
        );
        {
            let seen = observed_fences.lock().unwrap();
            assert_eq!(
                seen.len(),
                1,
                "retry must request proof ONLY for failed W2, never W1: {seen:?}"
            );
            assert_eq!(seen[0].0, w2_new_id);
        }

        // Inject a stale ACK carrying W2's old nonce while the fresh proof is
        // still gated: MUST be ignored and keep the barrier closed!
        boot.state
            .settle_queued_prompt_durability(&target, &w2_new_id, &w2_old_nonce, Ok(()));
        {
            let inner = boot.state.inner.lock().unwrap();
            assert!(
                !inner.boot_queue_predecessors_ready_for_session(&target),
                "stale ACK with old nonce must NOT open boot barrier"
            );
            let record = &inner.sessions[inner.find_session_index(&target).unwrap()];
            assert_eq!(
                record
                    .queued_prompts
                    .iter()
                    .position(|q| q.pending_prompt.id == w2_new_id),
                Some(w2_pos_before_retry),
                "W2 must stay at its exact FIFO position"
            );
            assert_eq!(
                record
                    .queued_prompt_durability_holds
                    .get(&w1_new_id)
                    .map(|h| (h.acknowledged, h.nonce.as_str())),
                Some((true, w1_nonce.as_str())),
                "W1 must remain untouched and acknowledged"
            );
            assert_eq!(
                record
                    .queued_prompts
                    .iter()
                    .filter(|q| q.source.is_mailbox())
                    .count(),
                1,
                "retry must never duplicate M"
            );
            assert_eq!(
                record
                    .queued_prompts
                    .iter()
                    .filter(|q| q.pending_prompt.text.contains("[TermAl restart recovery]"))
                    .count(),
                1,
                "retry must never duplicate R"
            );
        }
        assert!(target_prompts.try_recv().is_err());

        // Release W2's real live-writer fresh proof -> barrier opens -> M->R->W1->W2->U once!
        w2_retry_release_tx.send(()).unwrap();
        let AcpRuntimeCommand::Prompt(m_turn) =
            phase_sync::receive(&target_prompts, "M delivers first after fresh W2 ACK")
        else {
            panic!("expected M first");
        };
        assert!(m_turn.prompt.contains(&mailbox_id));
        finish_active_session_turn(&boot.state, &target);
        let AcpRuntimeCommand::Prompt(r_turn) =
            phase_sync::receive(&target_prompts, "R delivers second after fresh W2 ACK")
        else {
            panic!("expected R second");
        };
        assert!(r_turn.prompt.contains("[TermAl restart recovery]"));
        finish_active_session_turn(&boot.state, &target);
        let AcpRuntimeCommand::Prompt(w1_turn) =
            phase_sync::receive(&target_prompts, "W1 delivers third after fresh W2 ACK")
        else {
            panic!("expected W1 third");
        };
        assert!(w1_turn.prompt.contains("Partial-ACK W1"));
        finish_active_session_turn(&boot.state, &target);
        let AcpRuntimeCommand::Prompt(w2_turn) =
            phase_sync::receive(&target_prompts, "W2 delivers fourth after fresh W2 ACK")
        else {
            panic!("expected W2 fourth");
        };
        assert!(w2_turn.prompt.contains("Partial-ACK W2"));
        finish_active_session_turn(&boot.state, &target);
        let AcpRuntimeCommand::Prompt(u_turn) =
            phase_sync::receive(&target_prompts, "U delivers fifth after fresh W2 ACK")
        else {
            panic!("expected U fifth");
        };
        assert!(u_turn.prompt.contains("Protected user barrier"));
        finish_active_session_turn(&boot.state, &target);
        assert!(target_prompts.try_recv().is_err());
        drop(_clear_hook);
        boot.state.shutdown_persist_blocking();
    }

    // Subcase A3: Confirmed withdrawal (`cancel_queued_prompt`) of the last
    // pending boot-placed W opens the barrier ONLY AFTER withdrawal proof
    // succeeds, then delivers M -> R -> U cleanly without W.
    {
        let label = "boot-rejected-wait-withdrawal-releases-barrier";
        let (temp, _project_root, target, mailbox_id, _wait_id, _run_id) =
            seed_persisted_boot_wait(label, true, false, true);
        let mailbox_id = mailbox_id.expect("unread mailbox created");
        let state_path = temp.path().join("termal.sqlite");
        {
            let mut inner = load_state(&state_path).unwrap().expect("persisted state");
            inner.test_run_waits.clear();
            let idx = inner.find_session_index(&target).unwrap();
            let w1_rec = crate::tests::session_stop_idle_wait::seeded_delegation_wait(
                "withdraw-last-w1",
                &target,
            );
            let w1_id = crate::prompt_queue::wait_delivery::queue(
                &mut inner,
                idx,
                crate::prompt_queue::wait_delivery::Source::Delegation(&w1_rec),
                "Withdrawn boot W1".to_owned(),
            )
            .expect("queue W1");
            inner.wait_rows.delegations.clear();
            let record = inner.session_mut_by_index(idx).unwrap();
            let pos = record
                .queued_prompts
                .iter()
                .position(|q| q.pending_prompt.id == w1_id)
                .expect("wait in queue");
            let entry = record.queued_prompts.remove(pos).unwrap();
            record.queued_prompt_durability_holds.remove(&w1_id);
            let delivery = record.prompt_deliveries.get_mut(&w1_id).unwrap();
            delivery.disposition = PromptDeliveryDisposition::Rejected;
            delivery.sequence = 1;
            delivery.reason = Some("runtime unavailable".to_owned());
            delivery.entry = Some(entry);
            delivery.turn_generation = Some(1);
            sync_pending_prompts(record);
            record.session.status = SessionStatus::Active;
            persist_state(&state_path, &inner).expect("persist withdrawal-boot state");
        }

        let boot = boot_before_listen(temp.path());
        let (target_runtime, target_prompts) = test_acp_runtime_handle(AcpAgent::Cursor, label);
        boot.state
            .install_test_acp_runtime_override(AcpAgent::Cursor, target_runtime);

        let (w_fail_tx, w_fail_rx) = mpsc::channel();
        let target_for_hook = target.clone();
        let state_for_a3 = boot.state.clone();
        crate::TEST_QUEUED_PROMPT_DURABILITY_RESULT_HOOK.with(|slot| {
            *slot.borrow_mut() = Some(Arc::new(move |sid, pid, _nonce, res| {
                if sid == target_for_hook {
                    let is_w1 = {
                        let inner = state_for_a3.inner.lock().unwrap();
                        inner
                            .find_session_index(sid)
                            .and_then(|idx| {
                                inner.sessions[idx]
                                    .queued_prompts
                                    .iter()
                                    .find(|q| q.pending_prompt.id == pid)
                                    .map(|q| q.pending_prompt.text.contains("Withdrawn boot W1"))
                            })
                            .unwrap_or(false)
                    };
                    if is_w1 {
                        let _ = w_fail_tx.send(pid.to_owned());
                        return Err(crate::persist::PersistFenceError::WriteFailed(
                            "injected failure before operator cancel".to_owned(),
                        ));
                    }
                }
                res
            }));
        });
        let (after_settle_tx, after_settle_rx) = mpsc::channel();
        let target_for_after = target.clone();
        crate::TEST_QUEUED_PROMPT_DURABILITY_AFTER_SETTLE.with(|slot| {
            *slot.borrow_mut() = Some(Arc::new(move |sid, pid, _nonce| {
                if sid == target_for_after {
                    let _ = after_settle_tx.send(pid.to_owned());
                }
            }));
        });
        let _clear_hook = ClearDurabilityResultHook;

        boot.state
            .run_post_listen_boot()
            .expect("post-listen boot completes");

        let w1_new_id = phase_sync::receive(&w_fail_rx, "boot W1 fence failed once");
        let s1 = phase_sync::receive(
            &after_settle_rx,
            "first initial settlement (R or W1) finished before operator cancel",
        );
        let s2 = phase_sync::receive(
            &after_settle_rx,
            "second initial settlement (R or W1) finished before operator cancel",
        );
        assert!(s1 == w1_new_id || s2 == w1_new_id);
        {
            let inner = boot.state.inner.lock().unwrap();
            let record = &inner.sessions[inner.find_session_index(&target).unwrap()];
            assert!(
                record
                    .queued_prompt_durability_holds
                    .get(&w1_new_id)
                    .is_some_and(|h| !h.acknowledged && h.failure.is_some()),
                "W1 must be held with failure before operator cancel"
            );
        }
        assert!(target_prompts.try_recv().is_err());

        boot.state
            .cancel_queued_prompt(&target, &w1_new_id)
            .expect("cancel last pending boot W1 succeeds with withdrawal proof");

        let AcpRuntimeCommand::Prompt(m_turn) = phase_sync::receive(
            &target_prompts,
            "confirmed withdrawal of last boot W releases barrier and delivers M",
        ) else {
            panic!("expected M first");
        };
        assert!(m_turn.prompt.contains(&mailbox_id));
        finish_active_session_turn(&boot.state, &target);
        let AcpRuntimeCommand::Prompt(r_turn) =
            phase_sync::receive(&target_prompts, "R delivers second after W1 withdrawal")
        else {
            panic!("expected R second");
        };
        assert!(r_turn.prompt.contains("[TermAl restart recovery]"));
        finish_active_session_turn(&boot.state, &target);
        let AcpRuntimeCommand::Prompt(u_turn) =
            phase_sync::receive(&target_prompts, "U delivers third without withdrawn W1")
        else {
            panic!("expected U third");
        };
        assert!(u_turn.prompt.contains("Protected user barrier"));
        finish_active_session_turn(&boot.state, &target);
        assert!(target_prompts.try_recv().is_err());
        drop(_clear_hook);
        boot.state.shutdown_persist_blocking();
    }
}

#[test]
fn boot_rejected_wait_held_non_terminal_child_reconciles_grandchild_wait() {
    // Non-terminal delegation child held in `RejectedWaitPlacement` owns a
    // registered delegation wait on an already-completed grandchild. After the
    // child's W placement retry succeeds and opens the barrier,
    // `reconcile_delegation_waits_after_boot_for_session` MUST resolve the
    // grandchild wait on `child` (without running `AllUnread` or
    // `restart_recovery` on `child`).
    let label = "boot-rejected-wait-held-child-grandchild-wait";
    let temp = TestTempRoot::create(label);
    let state_path = temp.path().join("termal.sqlite");
    let project_root = temp.path().join("repo");
    std::fs::create_dir_all(&project_root).unwrap();
    let (child_sid, grandchild_wait_id) = {
        let boot0 = boot_before_listen(temp.path());
        let root_sid = create_cursor_session(&boot0.state, "root-parent");
        let child_sid = create_cursor_session(&boot0.state, "non-terminal-child");
        let grandchild_sid = create_cursor_session(&boot0.state, "completed-grandchild");
        let grandchild_wait_id = "delegation-wait-grandchild-settled".to_owned();
        {
            let mut inner = boot0.state.inner.lock().unwrap();
            // Running delegation: root -> child (non-terminal child!).
            inner.delegations.push(DelegationRecord {
                project_basis_recorded: false,
                original_project_id: None,
                id: "del-root-to-child".to_owned(),
                parent_session_id: root_sid.clone(),
                child_session_id: child_sid.clone(),
                mode: DelegationMode::Explorer,
                status: DelegationStatus::Running,
                title: "Running child".to_owned(),
                prompt: "child work".to_owned(),
                cwd: project_root.to_string_lossy().into_owned(),
                agent: Agent::Cursor,
                model: None,
                write_policy: DelegationWritePolicy::ReadOnly,
                base_revision: None,
                created_at: stamp_now(),
                started_at: Some(stamp_now()),
                completed_at: None,
                result: None,
                submitted_review_result: None,
                post_submission_transport_error: None,
                review_result_recovery_probe_attempt: None,
                review_result_recovery_error: None,
                review_result_schema_version: None,
                queued_followup_prompt_id: Some("child-queued-u".to_owned()),
                review_result_submission_attempt: 0,
                acceptance_evaluation: None,
                attempt: DelegationAttemptState::default(),
            });
            // Completed delegation: child -> grandchild (already terminal!).
            inner.delegations.push(DelegationRecord {
                project_basis_recorded: false,
                original_project_id: None,
                id: "del-child-to-grandchild".to_owned(),
                parent_session_id: child_sid.clone(),
                child_session_id: grandchild_sid.clone(),
                mode: DelegationMode::Explorer,
                status: DelegationStatus::Completed,
                title: "Completed grandchild".to_owned(),
                prompt: "grandchild work".to_owned(),
                cwd: project_root.to_string_lossy().into_owned(),
                agent: Agent::Cursor,
                model: None,
                write_policy: DelegationWritePolicy::ReadOnly,
                base_revision: None,
                created_at: stamp_now(),
                started_at: Some(stamp_now()),
                completed_at: Some(stamp_now()),
                result: None,
                submitted_review_result: None,
                post_submission_transport_error: None,
                review_result_recovery_probe_attempt: None,
                review_result_recovery_error: None,
                review_result_schema_version: None,
                queued_followup_prompt_id: None,
                review_result_submission_attempt: 0,
                acceptance_evaluation: None,
                attempt: DelegationAttemptState::default(),
            });
            inner.delegation_waits.push(DelegationWaitRecord {
                id: grandchild_wait_id.clone(),
                parent_session_id: child_sid.clone(),
                delegation_ids: vec!["del-child-to-grandchild".to_owned()],
                mode: DelegationWaitMode::All,
                created_at: stamp_now(),
                title: Some("Resume child with completed grandchild".to_owned()),
            });

            let c_idx = inner.find_session_index(&child_sid).unwrap();
            inner.sessions[c_idx].session.parent_delegation_id =
                Some("del-root-to-child".to_owned());
            let gc_idx = inner.find_session_index(&grandchild_sid).unwrap();
            inner.sessions[gc_idx].session.parent_delegation_id =
                Some("del-child-to-grandchild".to_owned());

            let w_child_rec = crate::tests::session_stop_idle_wait::seeded_delegation_wait(
                "child-rejected-w1",
                &child_sid,
            );
            let w_child_id = crate::prompt_queue::wait_delivery::queue(
                &mut inner,
                c_idx,
                crate::prompt_queue::wait_delivery::Source::Delegation(&w_child_rec),
                "Child rejected wait W".to_owned(),
            )
            .expect("queue child W");
            inner.wait_rows.delegations.clear();
            let c_record = inner.session_mut_by_index(c_idx).unwrap();
            for msg_id in ["cbody-0", "cbody-1", "cbody-2"] {
                push_message_on_record(
                    c_record,
                    Message::Text {
                        id: msg_id.to_owned(),
                        timestamp: stamp_now(),
                        author: Author::Assistant,
                        text: format!("retained {msg_id}"),
                        expanded_text: None,
                        source: None,
                        attachments: Vec::new(),
                    },
                );
            }
            let pos = c_record
                .queued_prompts
                .iter()
                .position(|q| q.pending_prompt.id == w_child_id)
                .unwrap();
            let entry = c_record.queued_prompts.remove(pos).unwrap();
            c_record.queued_prompt_durability_holds.remove(&w_child_id);
            let delivery = c_record.prompt_deliveries.get_mut(&w_child_id).unwrap();
            delivery.disposition = PromptDeliveryDisposition::Rejected;
            delivery.sequence = 1;
            delivery.reason = Some("runtime unavailable".to_owned());
            delivery.entry = Some(entry);
            delivery.turn_generation = Some(1);
            // Keep a queued follow-up on `child_sid` so `refresh_delegation_from_child_locked`
            // keeps `del-root-to-child` genuinely non-terminal (`Running`) across restart.
            queue_prompt_on_record_with_source(
                c_record,
                PendingPrompt {
                    id: "child-queued-u".to_owned(),
                    timestamp: stamp_now(),
                    text: "Child queued follow-up U".to_owned(),
                    expanded_text: None,
                    attachments: Vec::new(),
                    source: None,
                    engram_interrupted: false,
                    is_engram_retained: false,
                },
                Vec::new(),
                QueuedPromptSource::User,
            );
            sync_pending_prompts(c_record);
            persist_state(&state_path, &inner).expect("persist held-child state");
        }
        boot0.state.shutdown_persist_blocking();
        (child_sid, grandchild_wait_id)
    };

    let mut boot = boot_before_listen(temp.path());
    let (dead_tx, dead_rx) = mpsc::channel();
    drop(dead_rx);
    let live_tx = std::mem::replace(&mut boot.state.persist_tx, dead_tx);
    {
        let mut inner = boot.state.inner.lock().unwrap();
        let c_idx = inner.find_session_index(&child_sid).unwrap();
        let c_record = inner.session_mut_by_index(c_idx).unwrap();
        c_record.session.messages.remove(0);
        push_message_on_record(
            c_record,
            Message::Text {
                id: "cbody-2".to_owned(),
                timestamp: stamp_now(),
                author: Author::You,
                text: "conflicting cbody-2".to_owned(),
                expanded_text: None,
                source: None,
                attachments: Vec::new(),
            },
        );
    }

    boot.state
        .run_post_listen_boot()
        .expect("post-listen boot completes");

    // Child stays held behind RejectedWaitPlacement; grandchild wait stays pending.
    {
        let inner = boot.state.inner.lock().unwrap();
        assert!(!inner.boot_queue_predecessors_ready_for_session(&child_sid));
        assert!(
            inner
                .delegation_waits
                .iter()
                .any(|w| w.id == grandchild_wait_id),
            "grandchild wait must stay registered while child is held"
        );
    }

    // Lift row conflict on child and retry while still on synchronous fallback:
    // child's W commits & settles passively without `WorkerStopped`, barrier
    // opens, and `reconcile_delegation_waits_after_boot_for_session` MUST
    // consume the completed grandchild wait without running `AllUnread` or
    // `restart_recovery` on the child!
    {
        let mut inner = boot.state.inner.lock().unwrap();
        let c_idx = inner.find_session_index(&child_sid).unwrap();
        let c_record = inner.session_mut_by_index(c_idx).unwrap();
        let last = c_record.session.messages.len() - 1;
        c_record.session.messages.remove(last);
        c_record.session.messages.insert(
            0,
            Message::Text {
                id: "cbody-0".to_owned(),
                timestamp: stamp_now(),
                author: Author::Assistant,
                text: "retained cbody-0".to_owned(),
                expanded_text: None,
                source: None,
                attachments: Vec::new(),
            },
        );
        c_record.message_positions = build_message_positions(&c_record.session.messages);
    }

    boot.state.provider_capacity_retry_tick(chrono::Utc::now());
    {
        let inner = boot.state.inner.lock().unwrap();
        assert!(
            inner.boot_queue_predecessors_ready_for_session(&child_sid),
            "held non-terminal child's boot barrier must open after retry succeeds"
        );
        assert!(
            !inner
                .delegation_waits
                .iter()
                .any(|w| w.id == grandchild_wait_id),
            "completed grandchild wait must be reconciled once held non-terminal child's placement retry succeeds"
        );
        let c_record = &inner.sessions[inner.find_session_index(&child_sid).unwrap()];
        let child_w_id = c_record
            .queued_prompts
            .iter()
            .find(|q| q.pending_prompt.text.contains("Child rejected wait W"))
            .map(|q| q.pending_prompt.id.clone())
            .expect("child rejected wait W placed in queue");
        assert!(
            c_record
                .queued_prompt_durability_holds
                .get(&child_w_id)
                .is_some_and(|h| h.acknowledged && h.failure.is_none()),
            "synchronous fallback must passively ACK child W without WorkerStopped"
        );
        assert!(
            !c_record.queued_prompts.iter().any(|q| q
                .pending_prompt
                .text
                .contains("[TermAl restart recovery]")
                || q.source.is_mailbox()),
            "child recovery must keep AllUnread and restart_recovery strictly root-only"
        );
    }
    boot.state.persist_tx = live_tx;
    boot.state.shutdown_persist_blocking();
}

#[test]
fn boot_rejected_wait_cancel_pending_and_failed_withdrawal_holds_barrier() {
    struct ClearHooks;
    impl Drop for ClearHooks {
        fn drop(&mut self) {
            crate::TEST_QUEUED_PROMPT_DURABILITY_RESULT_HOOK.with(|slot| *slot.borrow_mut() = None);
            crate::TEST_QUEUED_PROMPT_DURABILITY_AFTER_SETTLE
                .with(|slot| *slot.borrow_mut() = None);
            crate::prompt_queue::wait_delivery::TEST_CONFIRM_WAIT_WITHDRAWAL_HOOK
                .with(|slot| *slot.borrow_mut() = None);
        }
    }

    let seed_held_boot_w = |label: &str| {
        let (temp, _project_root, target, mailbox_id, _wait_id, _run_id) =
            seed_persisted_boot_wait(label, true, false, true);
        let mailbox_id = mailbox_id.expect("unread mailbox created");
        let state_path = temp.path().join("termal.sqlite");
        {
            let mut inner = load_state(&state_path).unwrap().expect("persisted state");
            inner.test_run_waits.clear();
            let idx = inner.find_session_index(&target).unwrap();
            let w1_rec = crate::tests::session_stop_idle_wait::seeded_delegation_wait(
                &format!("{label}-w1"),
                &target,
            );
            let w1_id = crate::prompt_queue::wait_delivery::queue(
                &mut inner,
                idx,
                crate::prompt_queue::wait_delivery::Source::Delegation(&w1_rec),
                "Boot cancel-barrier W1".to_owned(),
            )
            .expect("queue W1");
            inner.wait_rows.delegations.clear();
            let record = inner.session_mut_by_index(idx).unwrap();
            let pos = record
                .queued_prompts
                .iter()
                .position(|q| q.pending_prompt.id == w1_id)
                .unwrap();
            let entry = record.queued_prompts.remove(pos).unwrap();
            record.queued_prompt_durability_holds.remove(&w1_id);
            let delivery = record.prompt_deliveries.get_mut(&w1_id).unwrap();
            delivery.disposition = PromptDeliveryDisposition::Rejected;
            delivery.sequence = 1;
            delivery.reason = Some("runtime unavailable".to_owned());
            delivery.entry = Some(entry);
            delivery.turn_generation = Some(1);
            sync_pending_prompts(record);
            record.session.status = SessionStatus::Active;
            persist_state(&state_path, &inner).expect("persist state");
        }
        let boot = boot_before_listen(temp.path());
        let (target_runtime, target_prompts) = test_acp_runtime_handle(AcpAgent::Cursor, label);
        boot.state
            .install_test_acp_runtime_override(AcpAgent::Cursor, target_runtime);

        let (w_fail_tx, w_fail_rx) = mpsc::channel();
        let (after_tx, after_rx) = mpsc::channel();
        let target_for_hook = target.clone();
        let state_for_hook = boot.state.clone();
        crate::TEST_QUEUED_PROMPT_DURABILITY_RESULT_HOOK.with(|slot| {
            *slot.borrow_mut() = Some(Arc::new(move |sid, pid, nonce, res| {
                if sid == target_for_hook {
                    let is_w1 = {
                        let inner = state_for_hook.inner.lock().unwrap();
                        inner
                            .find_session_index(sid)
                            .and_then(|idx| {
                                inner.sessions[idx]
                                    .queued_prompts
                                    .iter()
                                    .find(|q| q.pending_prompt.id == pid)
                                    .map(|q| {
                                        q.pending_prompt.text.contains("Boot cancel-barrier W1")
                                    })
                            })
                            .unwrap_or(false)
                    };
                    if is_w1 {
                        let _ = w_fail_tx.send((pid.to_owned(), nonce.to_owned()));
                        return Err(crate::persist::PersistFenceError::WriteFailed(
                            "injected initial W1 proof failure".to_owned(),
                        ));
                    }
                }
                res
            }));
        });
        let target_for_after = target.clone();
        crate::TEST_QUEUED_PROMPT_DURABILITY_AFTER_SETTLE.with(|slot| {
            *slot.borrow_mut() = Some(Arc::new(move |sid, pid, _nonce| {
                if sid == target_for_after {
                    let _ = after_tx.send(pid.to_owned());
                }
            }));
        });
        boot.state
            .run_post_listen_boot()
            .expect("post-listen boot completes");
        let (w1_new_id, w1_nonce) = phase_sync::receive(&w_fail_rx, "boot W1 fence failed once");
        let _ = phase_sync::receive(&after_rx, "first initial settlement finished");
        let _ = phase_sync::receive(&after_rx, "second initial settlement finished");
        crate::TEST_QUEUED_PROMPT_DURABILITY_RESULT_HOOK.with(|slot| *slot.borrow_mut() = None);
        crate::TEST_QUEUED_PROMPT_DURABILITY_AFTER_SETTLE.with(|slot| *slot.borrow_mut() = None);
        (
            temp,
            boot,
            target,
            mailbox_id,
            target_prompts,
            w1_new_id,
            w1_nonce,
        )
    };

    // Pending Cancel confirmation: Orphaned ACK and retry tick MUST NOT open
    // the boot barrier until withdrawal confirmation succeeds.
    {
        let _clear = ClearHooks;
        let (_temp, boot, target, mailbox_id, target_prompts, w1_new_id, w1_nonce) =
            seed_held_boot_w("boot-cancel-pending-withdrawal");
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let state_cancel = boot.state.clone();
        let target_cancel = target.clone();
        let w1_cancel = w1_new_id.clone();
        let cancel_thread = std::thread::spawn(move || {
            let entered_tx = Mutex::new(entered_tx);
            let release_rx = Mutex::new(release_rx);
            crate::prompt_queue::wait_delivery::TEST_CONFIRM_WAIT_WITHDRAWAL_HOOK.with(|slot| {
                *slot.borrow_mut() = Some(Arc::new(move || {
                    let _ = entered_tx.lock().unwrap().send(());
                    let rx = release_rx.lock().unwrap();
                    phase_sync::receive(&rx, "release pending cancel confirmation");
                    None
                }));
            });
            state_cancel.cancel_queued_prompt(&target_cancel, &w1_cancel)
        });
        phase_sync::receive(
            &entered_rx,
            "cancel entered off-lock withdrawal confirmation",
        );

        // Re-arm a fresh hold failure/nonce check via Orphaned settlement AND
        // run retry tick while Cancel confirmation is still pending.
        boot.state
            .settle_queued_prompt_durability(&target, &w1_new_id, &w1_nonce, Ok(()));
        boot.state.provider_capacity_retry_tick(chrono::Utc::now());

        let barrier_closed_while_pending = {
            let inner = boot.state.inner.lock().unwrap();
            !inner.boot_queue_predecessors_ready_for_session(&target)
        };
        let prompt_started_while_pending = target_prompts.try_recv().is_ok();
        let _ = release_tx.send(());
        let cancel_res = cancel_thread.join().expect("cancel thread joins");

        assert!(
            barrier_closed_while_pending,
            "pending Cancel withdrawal confirmation must keep boot barrier closed across Orphaned ACK and retry tick"
        );
        assert!(
            !prompt_started_while_pending,
            "session must not dispatch while Cancel withdrawal confirmation is pending"
        );
        cancel_res.expect("released Cancel confirmation succeeds");

        let AcpRuntimeCommand::Prompt(m_turn) = phase_sync::receive(
            &target_prompts,
            "confirmed Cancel releases boot barrier and delivers M",
        ) else {
            panic!("expected M first");
        };
        assert!(m_turn.prompt.contains(&mailbox_id));
        finish_active_session_turn(&boot.state, &target);
        let AcpRuntimeCommand::Prompt(r_turn) =
            phase_sync::receive(&target_prompts, "R delivers second after confirmed Cancel")
        else {
            panic!("expected R second");
        };
        assert!(r_turn.prompt.contains("[TermAl restart recovery]"));
        finish_active_session_turn(&boot.state, &target);
        let AcpRuntimeCommand::Prompt(u_turn) =
            phase_sync::receive(&target_prompts, "U delivers third after confirmed Cancel")
        else {
            panic!("expected U third");
        };
        assert!(u_turn.prompt.contains("Protected user barrier"));
        finish_active_session_turn(&boot.state, &target);
        assert!(target_prompts.try_recv().is_err());
        boot.state.shutdown_persist_blocking();
    }

    // Failed Cancel confirmation: Orphaned ACK, dependent retirement, and retry
    // tick MUST keep the failed mark and boot barrier closed with zero dispatch.
    {
        let _clear = ClearHooks;
        let (_temp, boot, target, mailbox_id, target_prompts, w1_new_id, w1_nonce) =
            seed_held_boot_w("boot-cancel-failed-withdrawal");
        {
            let mut inner = boot.state.inner.lock().unwrap();
            inner.record_wait_predecessor_dependencies(
                &target,
                "synthetic-dependent",
                crate::delegations::WaitPredecessorList::from(vec![w1_new_id.clone()]),
            );
        }
        crate::prompt_queue::wait_delivery::TEST_CONFIRM_WAIT_WITHDRAWAL_HOOK.with(|slot| {
            *slot.borrow_mut() = Some(Arc::new(|| {
                Some(ApiError::internal("injected cancel withdrawal failure"))
            }));
        });
        let cancel_err = boot.state.cancel_queued_prompt(&target, &w1_new_id);
        assert!(
            cancel_err.is_err(),
            "injected cancel withdrawal failure must error"
        );

        // Retiring the last dependent must NOT prune the failed mark while W1
        // is still tracked in `pending_boot_rejected_proofs`.
        {
            let mut inner = boot.state.inner.lock().unwrap();
            inner.retire_wait_predecessor_dependency(&target, "synthetic-dependent");
        }
        // Keep the withdrawal confirmation failing through the FIRST retry tick
        // too: Orphaned ACK and failed retry MUST preserve the failed mark and
        // keep the boot barrier closed with zero dispatch.
        crate::prompt_queue::wait_delivery::TEST_CONFIRM_WAIT_WITHDRAWAL_HOOK.with(|slot| {
            *slot.borrow_mut() = Some(Arc::new(|| {
                Some(ApiError::internal(
                    "injected retry cancel withdrawal failure",
                ))
            }));
        });
        boot.state
            .settle_queued_prompt_durability(&target, &w1_new_id, &w1_nonce, Ok(()));
        boot.state.provider_capacity_retry_tick(chrono::Utc::now());

        {
            let inner = boot.state.inner.lock().unwrap();
            assert!(
                !inner.boot_queue_predecessors_ready_for_session(&target),
                "failed Cancel withdrawal must keep boot barrier closed across Orphaned ACK and failed first retry tick"
            );
            assert!(
                inner.has_failed_wait_withdrawal_predecessor(&target, &w1_new_id),
                "failed withdrawal mark must survive dependent retirement while W1 remains tracked"
            );
        }
        assert!(
            target_prompts.try_recv().is_err(),
            "session must never dispatch after failed Cancel withdrawal"
        );

        // Clear the injected failure so SQLite's real WaitWithdrawal proof can
        // succeed on the subsequent retry tick: opens ONLY the boot barrier and
        // delivers M -> R -> U cleanly (W1 zero).
        crate::prompt_queue::wait_delivery::TEST_CONFIRM_WAIT_WITHDRAWAL_HOOK
            .with(|slot| *slot.borrow_mut() = None);
        boot.state.provider_capacity_retry_tick(chrono::Utc::now());
        {
            let poll = phase_sync::PollGuard::new();
            loop {
                let ready = {
                    let inner = boot.state.inner.lock().unwrap();
                    inner.boot_queue_predecessors_ready_for_session(&target)
                };
                if ready {
                    break;
                }
                poll.wait("subsequent real WaitWithdrawal confirmation on retry releases boot barrier after transient Cancel failure");
            }
            let inner = boot.state.inner.lock().unwrap();
            assert!(
                !inner.has_failed_wait_withdrawal_predecessor(&target, &w1_new_id),
                "confirmed retry must clear its own failed withdrawal mark"
            );
        }
        let AcpRuntimeCommand::Prompt(m_turn) = phase_sync::receive(
            &target_prompts,
            "confirmed Cancel retry releases boot barrier and delivers M",
        ) else {
            panic!("expected M first");
        };
        assert!(m_turn.prompt.contains(&mailbox_id));
        finish_active_session_turn(&boot.state, &target);
        let AcpRuntimeCommand::Prompt(r_turn) = phase_sync::receive(
            &target_prompts,
            "R delivers second after confirmed Cancel retry",
        ) else {
            panic!("expected R second");
        };
        assert!(r_turn.prompt.contains("[TermAl restart recovery]"));
        finish_active_session_turn(&boot.state, &target);
        let AcpRuntimeCommand::Prompt(u_turn) = phase_sync::receive(
            &target_prompts,
            "U delivers third after confirmed Cancel retry",
        ) else {
            panic!("expected U third");
        };
        assert!(u_turn.prompt.contains("Protected user barrier"));
        finish_active_session_turn(&boot.state, &target);
        assert!(target_prompts.try_recv().is_err());
        boot.state.shutdown_persist_blocking();
    }
}

#[test]
fn boot_rejected_wait_stop_pending_failed_and_sync_withdrawal_holds_barrier() {
    struct ClearHooks;
    impl Drop for ClearHooks {
        fn drop(&mut self) {
            crate::TEST_QUEUED_PROMPT_DURABILITY_RESULT_HOOK.with(|slot| *slot.borrow_mut() = None);
            crate::TEST_QUEUED_PROMPT_DURABILITY_AFTER_SETTLE
                .with(|slot| *slot.borrow_mut() = None);
            crate::prompt_queue::wait_delivery::TEST_CONFIRM_WAIT_WITHDRAWAL_HOOK
                .with(|slot| *slot.borrow_mut() = None);
        }
    }

    let seed_idle_held_boot_w = |label: &str| {
        let (temp, _project_root, target, _mailbox_id, _wait_id, _run_id) =
            seed_persisted_boot_wait(label, true, false, true);
        let state_path = temp.path().join("termal.sqlite");
        {
            let mut inner = load_state(&state_path).unwrap().expect("persisted state");
            inner.test_run_waits.clear();
            let idx = inner.find_session_index(&target).unwrap();
            let w1_rec = crate::tests::session_stop_idle_wait::seeded_delegation_wait(
                &format!("{label}-w1"),
                &target,
            );
            let w1_id = crate::prompt_queue::wait_delivery::queue(
                &mut inner,
                idx,
                crate::prompt_queue::wait_delivery::Source::Delegation(&w1_rec),
                "Boot stop-barrier W1".to_owned(),
            )
            .expect("queue W1");
            inner.wait_rows.delegations.clear();
            let record = inner.session_mut_by_index(idx).unwrap();
            let pos = record
                .queued_prompts
                .iter()
                .position(|q| q.pending_prompt.id == w1_id)
                .unwrap();
            let entry = record.queued_prompts.remove(pos).unwrap();
            record.queued_prompt_durability_holds.remove(&w1_id);
            let delivery = record.prompt_deliveries.get_mut(&w1_id).unwrap();
            delivery.disposition = PromptDeliveryDisposition::Rejected;
            delivery.sequence = 1;
            delivery.reason = Some("runtime unavailable".to_owned());
            delivery.entry = Some(entry);
            delivery.turn_generation = Some(1);
            sync_pending_prompts(record);
            record.session.status = SessionStatus::Idle;
            persist_state(&state_path, &inner).expect("persist state");
        }
        let boot = boot_before_listen(temp.path());
        let (target_runtime, target_prompts) = test_acp_runtime_handle(AcpAgent::Cursor, label);
        boot.state
            .install_test_acp_runtime_override(AcpAgent::Cursor, target_runtime);

        let (w_fail_tx, w_fail_rx) = mpsc::channel();
        let (after_tx, after_rx) = mpsc::channel();
        let target_for_hook = target.clone();
        crate::TEST_QUEUED_PROMPT_DURABILITY_RESULT_HOOK.with(|slot| {
            *slot.borrow_mut() = Some(Arc::new(move |sid, pid, nonce, res| {
                if sid == target_for_hook {
                    let _ = w_fail_tx.send((pid.to_owned(), nonce.to_owned()));
                    return Err(crate::persist::PersistFenceError::WriteFailed(
                        "injected W1 failure before Stop".to_owned(),
                    ));
                }
                res
            }));
        });
        let target_for_after = target.clone();
        crate::TEST_QUEUED_PROMPT_DURABILITY_AFTER_SETTLE.with(|slot| {
            *slot.borrow_mut() = Some(Arc::new(move |sid, pid, _nonce| {
                if sid == target_for_after {
                    let _ = after_tx.send(pid.to_owned());
                }
            }));
        });
        boot.state
            .run_post_listen_boot()
            .expect("post-listen boot completes");
        let (w1_new_id, w1_nonce) = phase_sync::receive(&w_fail_rx, "boot W1 failed before Stop");
        let _ = phase_sync::receive(&after_rx, "boot W1 failure settled before Stop");
        crate::TEST_QUEUED_PROMPT_DURABILITY_RESULT_HOOK.with(|slot| *slot.borrow_mut() = None);
        crate::TEST_QUEUED_PROMPT_DURABILITY_AFTER_SETTLE.with(|slot| *slot.borrow_mut() = None);
        (temp, boot, target, target_prompts, w1_new_id, w1_nonce)
    };

    // Pending idle Stop confirmation: Orphaned ACK and retry tick MUST keep the
    // boot barrier closed; confirming Stop opens the boot barrier while keeping
    // the operator Stop pause intact (zero auto-dispatch).
    {
        let _clear = ClearHooks;
        let (_temp, boot, target, target_prompts, w1_new_id, w1_nonce) =
            seed_idle_held_boot_w("boot-stop-pending-withdrawal");
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let state_stop = boot.state.clone();
        let target_stop = target.clone();
        let stop_thread = std::thread::spawn(move || {
            let entered_tx = Mutex::new(entered_tx);
            let release_rx = Mutex::new(release_rx);
            crate::prompt_queue::wait_delivery::TEST_CONFIRM_WAIT_WITHDRAWAL_HOOK.with(|slot| {
                *slot.borrow_mut() = Some(Arc::new(move || {
                    let _ = entered_tx.lock().unwrap().send(());
                    let rx = release_rx.lock().unwrap();
                    phase_sync::receive(&rx, "release pending stop confirmation");
                    None
                }));
            });
            state_stop.request_stop_session(&target_stop)
        });
        phase_sync::receive(&entered_rx, "idle Stop entered withdrawal confirmation");

        boot.state
            .settle_queued_prompt_durability(&target, &w1_new_id, &w1_nonce, Ok(()));
        boot.state.provider_capacity_retry_tick(chrono::Utc::now());

        let barrier_closed_while_pending = {
            let inner = boot.state.inner.lock().unwrap();
            !inner.boot_queue_predecessors_ready_for_session(&target)
        };
        let _ = release_tx.send(());
        let stop_res = stop_thread.join().expect("stop thread joins");

        assert!(
            barrier_closed_while_pending,
            "pending Stop withdrawal confirmation must keep boot barrier closed across Orphaned ACK and retry tick"
        );
        stop_res.expect("released idle Stop succeeds");
        {
            let inner = boot.state.inner.lock().unwrap();
            assert!(
                inner.boot_queue_predecessors_ready_for_session(&target),
                "confirmed idle Stop must reconcile and open boot barrier"
            );
            let record = &inner.sessions[inner.find_session_index(&target).unwrap()];
            assert!(
                record.orchestrator_auto_dispatch_blocked,
                "confirmed Stop must preserve operator pause"
            );
        }
        assert!(target_prompts.try_recv().is_err());
        boot.state.shutdown_persist_blocking();
    }

    // Failed idle Stop confirmation: Orphaned ACK and retry tick MUST keep boot
    // barrier closed.
    {
        let _clear = ClearHooks;
        let (_temp, boot, target, target_prompts, w1_new_id, w1_nonce) =
            seed_idle_held_boot_w("boot-stop-failed-withdrawal");
        crate::prompt_queue::wait_delivery::TEST_CONFIRM_WAIT_WITHDRAWAL_HOOK.with(|slot| {
            *slot.borrow_mut() = Some(Arc::new(|| {
                Some(ApiError::internal("injected stop withdrawal failure"))
            }));
        });
        assert!(
            boot.state.request_stop_session(&target).is_err(),
            "injected Stop withdrawal failure must return Err"
        );
        // Keep the confirmation hook failing across the first retry tick.
        crate::prompt_queue::wait_delivery::TEST_CONFIRM_WAIT_WITHDRAWAL_HOOK.with(|slot| {
            *slot.borrow_mut() = Some(Arc::new(|| {
                Some(ApiError::internal("injected retry stop withdrawal failure"))
            }));
        });
        boot.state
            .settle_queued_prompt_durability(&target, &w1_new_id, &w1_nonce, Ok(()));
        boot.state.provider_capacity_retry_tick(chrono::Utc::now());
        {
            let inner = boot.state.inner.lock().unwrap();
            assert!(
                !inner.boot_queue_predecessors_ready_for_session(&target),
                "failed Stop withdrawal must keep boot barrier closed across Orphaned ACK and failed first retry tick"
            );
        }
        assert!(target_prompts.try_recv().is_err());

        // Clear the injected failure so SQLite's real WaitWithdrawal fence
        // confirms on the next retry tick: opens ONLY the boot barrier while
        // preserving operator Stop pause (zero auto-dispatch).
        crate::prompt_queue::wait_delivery::TEST_CONFIRM_WAIT_WITHDRAWAL_HOOK
            .with(|slot| *slot.borrow_mut() = None);
        boot.state.provider_capacity_retry_tick(chrono::Utc::now());
        {
            let poll = phase_sync::PollGuard::new();
            loop {
                let ready = {
                    let inner = boot.state.inner.lock().unwrap();
                    inner.boot_queue_predecessors_ready_for_session(&target)
                };
                if ready {
                    break;
                }
                poll.wait("subsequent real WaitWithdrawal confirmation on retry releases boot barrier after transient Stop failure");
            }
            let inner = boot.state.inner.lock().unwrap();
            let record = &inner.sessions[inner.find_session_index(&target).unwrap()];
            assert!(
                record.orchestrator_auto_dispatch_blocked,
                "confirmed Stop retry must preserve operator Stop pause"
            );
        }
        assert!(
            target_prompts.try_recv().is_err(),
            "confirmed Stop retry must never auto-dispatch while paused"
        );
        boot.state.shutdown_persist_blocking();
    }

    // Synchronous idle Stop (`PersistDispatch::Synchronous`): settles exact
    // withdrawn boot W IDs without sending a fence (`WorkerStopped`) and opens
    // the boot barrier while preserving operator pause.
    {
        let _clear = ClearHooks;
        let (_temp, mut boot, target, target_prompts, _w1_new_id, _w1_nonce) =
            seed_idle_held_boot_w("boot-stop-sync-withdrawal");
        let (dead_tx, dead_rx) = mpsc::channel();
        drop(dead_rx);
        let live_tx = std::mem::replace(&mut boot.state.persist_tx, dead_tx);
        boot.state
            .request_stop_session(&target)
            .expect("synchronous idle Stop succeeds without sending fence");
        {
            let inner = boot.state.inner.lock().unwrap();
            assert!(
                inner.boot_queue_predecessors_ready_for_session(&target),
                "synchronous idle Stop must settle withdrawn boot W IDs and open boot barrier"
            );
            let record = &inner.sessions[inner.find_session_index(&target).unwrap()];
            assert!(record.orchestrator_auto_dispatch_blocked);
        }
        assert!(target_prompts.try_recv().is_err());
        boot.state.persist_tx = live_tx;
        boot.state.shutdown_persist_blocking();
    }
}

#[test]
fn boot_all_unread_isolated_own_row_rejection_rolls_back_without_marking_recovered() {
    let label = "boot-all-unread-isolated-row-reject";
    let (temp, project_root, target, _seeded_mailbox_id, _wait_id, _run_id) =
        seed_persisted_boot_wait(label, false, false, false);
    let state_path = temp.path().join("termal.sqlite");
    let (target_mailbox_id, neighbor, neighbor_mailbox_id) = {
        let mut inner = load_state(&state_path).unwrap().expect("persisted state");
        inner.test_run_waits.clear();
        let idx = inner.find_session_index(&target).unwrap();
        let record = inner.session_mut_by_index(idx).unwrap();
        for msg_id in ["body-0", "body-1", "body-2"] {
            push_message_on_record(
                record,
                Message::Text {
                    id: msg_id.to_owned(),
                    timestamp: stamp_now(),
                    author: Author::Assistant,
                    text: format!("retained {msg_id}"),
                    expanded_text: None,
                    source: None,
                    attachments: Vec::new(),
                },
            );
        }
        let sender = inner
            .create_session(
                Agent::Claude,
                None,
                project_root.to_string_lossy().into_owned(),
                None,
                None,
            )
            .session
            .id;
        let neighbor = inner
            .create_session(
                Agent::Gemini,
                None,
                project_root.to_string_lossy().into_owned(),
                None,
                None,
            )
            .session
            .id;
        // Seed an orphaned workflow prompt behind each session's unread mail so
        // boot recovery automatically drains each healthy session's mailbox head.
        for (sid, text) in [
            (&target, "Target workflow behind unread mail"),
            (&neighbor, "Neighbor workflow behind unread mail"),
        ] {
            let s_idx = inner.find_session_index(sid).unwrap();
            let orch_id = inner.next_message_id();
            let s_record = inner.session_mut_by_index(s_idx).unwrap();
            queue_prompt_on_record_with_source(
                s_record,
                PendingPrompt {
                    id: orch_id,
                    timestamp: stamp_now(),
                    text: text.to_owned(),
                    expanded_text: None,
                    attachments: Vec::new(),
                    source: None,
                    engram_interrupted: false,
                    is_engram_retained: false,
                },
                Vec::new(),
                QueuedPromptSource::Orchestrator,
            );
            sync_pending_prompts(s_record);
        }
        persist_state(&state_path, &inner).expect("persist two-session state");

        let boot_seed = boot_before_listen(temp.path());
        let target_appended = boot_seed
            .state
            .mailbox_store
            .append(&MailboxAppendInput {
                sender_session_id: sender.clone(),
                sender_name: "Sender".to_owned(),
                target_session_id: target.clone(),
                target_name: "Target".to_owned(),
                body: "Target unread mail awaiting AllUnreadAfterBoot".to_owned(),
                idempotency_key: format!("{label}-target-mail"),
                topic: Some("Target unread topic".to_owned()),
                state_stamp: None,
            })
            .expect("append target unread mail");
        let appended = boot_seed
            .state
            .mailbox_store
            .append(&MailboxAppendInput {
                sender_session_id: sender,
                sender_name: "Sender".to_owned(),
                target_session_id: neighbor.clone(),
                target_name: "Neighbor".to_owned(),
                body: "Healthy neighbor unread mail".to_owned(),
                idempotency_key: format!("{label}-neighbor-mail"),
                topic: Some("Healthy neighbor topic".to_owned()),
                state_stamp: None,
            })
            .expect("append neighbor unread mail");
        boot_seed.state.shutdown_persist_blocking();
        (
            target_appended.mailbox_id.clone(),
            neighbor,
            appended.mailbox_id.clone(),
        )
    };

    let mut boot = boot_before_listen(temp.path());
    let (target_runtime, target_prompts) = test_acp_runtime_handle(AcpAgent::Cursor, label);
    let (neighbor_runtime, neighbor_prompts) =
        test_acp_runtime_handle(AcpAgent::Gemini, &format!("{label}-neighbor"));
    boot.state
        .install_test_acp_runtime_override(AcpAgent::Cursor, target_runtime);
    boot.state
        .install_test_acp_runtime_override(AcpAgent::Gemini, neighbor_runtime);

    // Route through synchronous fallback and corrupt ONLY `target`'s row while
    // leaving `neighbor` healthy.
    let (dead_tx, dead_rx) = mpsc::channel();
    drop(dead_rx);
    let live_tx = std::mem::replace(&mut boot.state.persist_tx, dead_tx);
    {
        let mut inner = boot.state.inner.lock().unwrap();
        let idx = inner.find_session_index(&target).unwrap();
        let record = inner.session_mut_by_index(idx).unwrap();
        record.session.messages.remove(0);
        push_message_on_record(
            record,
            Message::Text {
                id: "body-2".to_owned(),
                timestamp: stamp_now(),
                author: Author::You,
                text: "conflicting body-2".to_owned(),
                expanded_text: None,
                source: None,
                attachments: Vec::new(),
            },
        );
    }

    boot.state
        .run_post_listen_boot()
        .expect("post-listen boot completes");

    // Healthy neighbor must recover its unread mail immediately despite target's own-row rejection.
    let AcpRuntimeCommand::Prompt(neighbor_turn) = phase_sync::receive(
        &neighbor_prompts,
        "healthy neighbor recovers and starts unread mail despite target row rejection",
    ) else {
        panic!("expected neighbor mail turn");
    };
    assert!(neighbor_turn.prompt.contains(&neighbor_mailbox_id));
    finish_active_session_turn(&boot.state, &neighbor);

    // Target MUST have rolled back its queue, MUST remain held in AllUnreadMailbox,
    // and MUST NOT have marked its mailbox wake recovered in mailbox_store.
    {
        let inner = boot.state.inner.lock().unwrap();
        assert!(
            !inner.boot_queue_predecessors_ready_for_session(&target),
            "target must stay held behind boot barrier on isolated AllUnread own-row rejection"
        );
        let record = &inner.sessions[inner.find_session_index(&target).unwrap()];
        assert!(
            !record.queued_prompts.iter().any(|q| q.source.is_mailbox()),
            "isolated AllUnread own-row rejection must roll back queued mailbox wake"
        );
    }
    let unrecovered = boot
        .state
        .mailbox_store
        .unread_wakeups_for_session(&target)
        .expect("query unrecovered target wakeups");
    assert!(
        unrecovered
            .iter()
            .any(|w| w.mailbox_id == target_mailbox_id),
        "isolated AllUnread own-row rejection must NOT mark mailbox wake recovered"
    );
    assert!(target_prompts.try_recv().is_err());

    // Repair target's row and retry: recovers target's mailbox wake and delivers once.
    {
        let mut inner = boot.state.inner.lock().unwrap();
        let idx = inner.find_session_index(&target).unwrap();
        let record = inner.session_mut_by_index(idx).unwrap();
        let last = record.session.messages.len() - 1;
        record.session.messages.remove(last);
        record.session.messages.insert(
            0,
            Message::Text {
                id: "body-0".to_owned(),
                timestamp: stamp_now(),
                author: Author::Assistant,
                text: "retained body-0".to_owned(),
                expanded_text: None,
                source: None,
                attachments: Vec::new(),
            },
        );
        record.message_positions = build_message_positions(&record.session.messages);
    }
    boot.state.provider_capacity_retry_tick(chrono::Utc::now());
    let AcpRuntimeCommand::Prompt(target_turn) = phase_sync::receive(
        &target_prompts,
        "repaired target recovers and delivers unread mail once on retry",
    ) else {
        panic!("expected target mail turn");
    };
    assert!(target_turn.prompt.contains(&target_mailbox_id));
    finish_active_session_turn(&boot.state, &target);
    let AcpRuntimeCommand::Prompt(target_workflow_turn) = phase_sync::receive(
        &target_prompts,
        "target workflow prompt runs once after recovered unread mail",
    ) else {
        panic!("expected target workflow prompt after mail");
    };
    assert!(
        target_workflow_turn
            .prompt
            .contains("Target workflow behind unread mail")
    );
    finish_active_session_turn(&boot.state, &target);
    assert!(target_prompts.try_recv().is_err());
    let unrecovered_after_retry = boot
        .state
        .mailbox_store
        .unread_wakeups_for_session(&target)
        .expect("query target wakeups after repaired retry");
    assert!(
        unrecovered_after_retry.is_empty(),
        "repaired AllUnread retry must mark target mailbox wake recovered"
    );
    boot.state.persist_tx = live_tx;
    boot.state.shutdown_persist_blocking();

    // Live-writer subcase (`PersistDispatch::BackgroundQueued`): an invalid row
    // rejected by the live persistence worker MUST NOT prematurely mark
    // `recoveredWake` or release `target`'s boot barrier, and MUST NOT block
    // healthy `neighbor` during initial boot or unrelated `retry_peer` during
    // `provider_capacity_retry_tick` while the scripted clock stays completely
    // frozen. After advancing the clock past the fence budget and repairing
    // `target`'s row, retry confirms durability (even with deduplicated
    // `changed == false`), marks recovered, and delivers M -> R -> W once in
    // FIFO order.
    {
        let label = "boot-all-unread-live-writer-row-reject";
        let (temp, project_root, target, _seeded_mailbox_id, _wait_id, _run_id) =
            seed_persisted_boot_wait(label, false, false, false);
        let state_path = temp.path().join("termal.sqlite");
        let (target_mailbox_id, neighbor, neighbor_mailbox_id, retry_peer, retry_peer_mailbox_id) = {
            let mut inner = load_state(&state_path).unwrap().expect("persisted state");
            inner.test_run_waits.clear();
            let idx = inner.find_session_index(&target).unwrap();
            let w_rec = crate::tests::session_stop_idle_wait::seeded_delegation_wait(
                "live-all-unread-w1",
                &target,
            );
            let w_id = crate::prompt_queue::wait_delivery::queue(
                &mut inner,
                idx,
                crate::prompt_queue::wait_delivery::Source::Delegation(&w_rec),
                "Live-writer M->R->W rejected wait W".to_owned(),
            )
            .expect("queue W");
            inner.wait_rows.delegations.clear();
            let record = inner.session_mut_by_index(idx).unwrap();
            for msg_id in ["body-0", "body-1", "body-2"] {
                push_message_on_record(
                    record,
                    Message::Text {
                        id: msg_id.to_owned(),
                        timestamp: stamp_now(),
                        author: Author::Assistant,
                        text: format!("retained {msg_id}"),
                        expanded_text: None,
                        source: None,
                        attachments: Vec::new(),
                    },
                );
            }
            let pos = record
                .queued_prompts
                .iter()
                .position(|q| q.pending_prompt.id == w_id)
                .unwrap();
            let entry = record.queued_prompts.remove(pos).unwrap();
            record.queued_prompt_durability_holds.remove(&w_id);
            let delivery = record.prompt_deliveries.get_mut(&w_id).unwrap();
            delivery.disposition = PromptDeliveryDisposition::Rejected;
            delivery.sequence = 1;
            delivery.reason = Some("runtime unavailable".to_owned());
            delivery.entry = Some(entry);
            delivery.turn_generation = Some(1);
            sync_pending_prompts(record);
            record.session.status = SessionStatus::Active;

            let sender = inner
                .create_session(
                    Agent::Claude,
                    None,
                    project_root.to_string_lossy().into_owned(),
                    None,
                    None,
                )
                .session
                .id;
            let neighbor = inner
                .create_session(
                    Agent::Gemini,
                    None,
                    project_root.to_string_lossy().into_owned(),
                    None,
                    None,
                )
                .session
                .id;
            let n_idx = inner.find_session_index(&neighbor).unwrap();
            let n_orch_id = inner.next_message_id();
            let n_record = inner.session_mut_by_index(n_idx).unwrap();
            queue_prompt_on_record_with_source(
                n_record,
                PendingPrompt {
                    id: n_orch_id,
                    timestamp: stamp_now(),
                    text: "Live-writer neighbor workflow".to_owned(),
                    expanded_text: None,
                    attachments: Vec::new(),
                    source: None,
                    engram_interrupted: false,
                    is_engram_retained: false,
                },
                Vec::new(),
                QueuedPromptSource::Orchestrator,
            );
            sync_pending_prompts(n_record);

            let retry_peer = inner
                .create_session(
                    Agent::OpenCode,
                    None,
                    project_root.to_string_lossy().into_owned(),
                    None,
                    None,
                )
                .session
                .id;
            let rp_idx = inner.find_session_index(&retry_peer).unwrap();
            let rp_orch_id = inner.next_message_id();
            let rp_record = inner.session_mut_by_index(rp_idx).unwrap();
            queue_prompt_on_record_with_source(
                rp_record,
                PendingPrompt {
                    id: rp_orch_id,
                    timestamp: stamp_now(),
                    text: "Live-writer retry-peer workflow".to_owned(),
                    expanded_text: None,
                    attachments: Vec::new(),
                    source: None,
                    engram_interrupted: false,
                    is_engram_retained: false,
                },
                Vec::new(),
                QueuedPromptSource::Orchestrator,
            );
            sync_pending_prompts(rp_record);

            persist_state(&state_path, &inner).expect("persist live-writer multi-session state");

            let boot_seed = boot_before_listen(temp.path());
            let target_appended = boot_seed
                .state
                .mailbox_store
                .append(&MailboxAppendInput {
                    sender_session_id: sender.clone(),
                    sender_name: "Sender".to_owned(),
                    target_session_id: target.clone(),
                    target_name: "Target".to_owned(),
                    body: "Live-writer target unread mail".to_owned(),
                    idempotency_key: format!("{label}-target-mail"),
                    topic: Some("Live-writer target topic".to_owned()),
                    state_stamp: None,
                })
                .expect("append target unread mail");
            let neighbor_appended = boot_seed
                .state
                .mailbox_store
                .append(&MailboxAppendInput {
                    sender_session_id: sender.clone(),
                    sender_name: "Sender".to_owned(),
                    target_session_id: neighbor.clone(),
                    target_name: "Neighbor".to_owned(),
                    body: "Live-writer neighbor unread mail".to_owned(),
                    idempotency_key: format!("{label}-neighbor-mail"),
                    topic: Some("Live-writer neighbor topic".to_owned()),
                    state_stamp: None,
                })
                .expect("append neighbor unread mail");
            let retry_peer_appended = boot_seed
                .state
                .mailbox_store
                .append(&MailboxAppendInput {
                    sender_session_id: sender,
                    sender_name: "Sender".to_owned(),
                    target_session_id: retry_peer.clone(),
                    target_name: "RetryPeer".to_owned(),
                    body: "Live-writer retry-peer unread mail".to_owned(),
                    idempotency_key: format!("{label}-retry-peer-mail"),
                    topic: Some("Live-writer retry-peer topic".to_owned()),
                    state_stamp: None,
                })
                .expect("append retry-peer unread mail");
            boot_seed.state.shutdown_persist_blocking();
            (
                target_appended.mailbox_id.clone(),
                neighbor,
                neighbor_appended.mailbox_id.clone(),
                retry_peer,
                retry_peer_appended.mailbox_id.clone(),
            )
        };

        let boot = boot_before_listen(temp.path());
        let (target_runtime, target_prompts) = test_acp_runtime_handle(AcpAgent::Cursor, label);
        let (neighbor_runtime, neighbor_prompts) =
            test_acp_runtime_handle(AcpAgent::Gemini, &format!("{label}-neighbor"));
        let (retry_peer_runtime, retry_peer_prompts) =
            test_acp_runtime_handle(AcpAgent::OpenCode, &format!("{label}-retry-peer"));
        boot.state
            .install_test_acp_runtime_override(AcpAgent::Cursor, target_runtime);
        boot.state
            .install_test_acp_runtime_override(AcpAgent::Gemini, neighbor_runtime);
        boot.state
            .install_test_acp_runtime_override(AcpAgent::OpenCode, retry_peer_runtime);

        // Corrupt ONLY `target`'s row while keeping the LIVE persistence worker
        // and a COMPLETELY FROZEN scripted clock!
        {
            let mut inner = boot.state.inner.lock().unwrap();
            let idx = inner.find_session_index(&target).unwrap();
            let record = inner.session_mut_by_index(idx).unwrap();
            record.session.messages.remove(0);
            push_message_on_record(
                record,
                Message::Text {
                    id: "body-2".to_owned(),
                    timestamp: stamp_now(),
                    author: Author::You,
                    text: "conflicting body-2 live writer".to_owned(),
                    expanded_text: None,
                    source: None,
                    attachments: Vec::new(),
                },
            );
        }
        // Fail `retry_peer`'s initial boot recovery once so we prove an
        // unrelated session's `provider_capacity_retry_tick` recovers while
        // `target`'s `HumanPromptRow` fence is still pending with a frozen clock.
        let retry_peer_for_fault = retry_peer.clone();
        let mut retry_peer_faults = 0usize;
        AppState::set_test_boot_mailbox_recovery_fault_hook(Some(Box::new(
            move |sid, recovery| {
                if sid == retry_peer_for_fault
                    && recovery == MailboxWakeupRecovery::AllUnreadAfterBoot
                {
                    retry_peer_faults += 1;
                    if retry_peer_faults == 1 {
                        return Some(anyhow::anyhow!(
                            "transient initial boot fault for retry_peer"
                        ));
                    }
                }
                None
            },
        )));
        let _clear_boot_fault = DeferResetBootMailboxFaultHook;

        // Post-listen boot returns immediately WITHOUT advancing the clock!
        boot.state
            .run_post_listen_boot()
            .expect("post-listen boot completes on live writer with frozen clock");

        // Healthy neighbor recovers and delivers immediately with clock FROZEN.
        let AcpRuntimeCommand::Prompt(neighbor_turn) = phase_sync::receive(
            &neighbor_prompts,
            "healthy neighbor recovers on live writer while target proof is still pending and clock is frozen",
        ) else {
            panic!("expected neighbor mail turn");
        };
        assert!(neighbor_turn.prompt.contains(&neighbor_mailbox_id));
        finish_active_session_turn(&boot.state, &neighbor);

        // Unrelated `retry_peer` recovers on `provider_capacity_retry_tick`
        // while `target`'s proof is still pending and clock is STILL FROZEN.
        boot.state.provider_capacity_retry_tick(chrono::Utc::now());
        let AcpRuntimeCommand::Prompt(retry_peer_turn) = phase_sync::receive(
            &retry_peer_prompts,
            "unrelated retry_peer recovers on retry tick while target proof is pending and clock is frozen",
        ) else {
            panic!("expected retry_peer mail turn");
        };
        assert!(retry_peer_turn.prompt.contains(&retry_peer_mailbox_id));
        finish_active_session_turn(&boot.state, &retry_peer);

        // Observable checks while target's row proof is rejected / unresolved:
        // target stays held, retains existing M in memory, has zero dispatches,
        // and MUST NOT have marked `recoveredWake`!
        {
            let inner = boot.state.inner.lock().unwrap();
            assert!(
                !inner.boot_queue_predecessors_ready_for_session(&target),
                "live-writer own-row rejection must keep target held behind boot barrier"
            );
            let record = &inner.sessions[inner.find_session_index(&target).unwrap()];
            assert!(
                record.queued_prompts.iter().any(|q| q.source.is_mailbox()),
                "pending/failed own-row proof must preserve existing M in memory rather than deleting it blindly"
            );
        }
        let unrecovered = boot
            .state
            .mailbox_store
            .unread_wakeups_for_session(&target)
            .expect("query target unrecovered wakeups on live writer");
        assert!(
            unrecovered
                .iter()
                .any(|w| w.mailbox_id == target_mailbox_id),
            "live-writer own-row rejection must NOT prematurely mark mailbox wake recoveredWake"
        );
        assert!(target_prompts.try_recv().is_err());

        // Advance scripted clock past the HumanPromptRow budget to expire the
        // failed proof cleanly, then repair target's row in memory and retry:
        // confirms durability even when existing M deduplicates (`changed == false`),
        // marks recovered, places R and W, and delivers M -> R -> W once each.
        boot.state
            .engram_budget_clock()
            .advance(crate::prompt_queue::HUMAN_PROMPT_PERSISTENCE_BUDGET + Duration::from_secs(1));
        let _ = boot.state.persist_tx.send(PersistRequest::Delta);
        {
            let mut inner = boot.state.inner.lock().unwrap();
            let idx = inner.find_session_index(&target).unwrap();
            let record = inner.session_mut_by_index(idx).unwrap();
            let last = record.session.messages.len() - 1;
            record.session.messages.remove(last);
            record.session.messages.insert(
                0,
                Message::Text {
                    id: "body-0".to_owned(),
                    timestamp: stamp_now(),
                    author: Author::Assistant,
                    text: "retained body-0".to_owned(),
                    expanded_text: None,
                    source: None,
                    attachments: Vec::new(),
                },
            );
            record.message_positions = build_message_positions(&record.session.messages);
        }
        boot.state.provider_capacity_retry_tick(chrono::Utc::now());

        let AcpRuntimeCommand::Prompt(m_turn) = phase_sync::receive(
            &target_prompts,
            "repaired live-writer target delivers M first",
        ) else {
            panic!("expected M first");
        };
        assert!(m_turn.prompt.contains(&target_mailbox_id));
        finish_active_session_turn(&boot.state, &target);
        let AcpRuntimeCommand::Prompt(r_turn) = phase_sync::receive(
            &target_prompts,
            "repaired live-writer target delivers R second",
        ) else {
            panic!("expected R second");
        };
        assert!(r_turn.prompt.contains("[TermAl restart recovery]"));
        finish_active_session_turn(&boot.state, &target);
        let AcpRuntimeCommand::Prompt(w_turn) = phase_sync::receive(
            &target_prompts,
            "repaired live-writer target delivers W third",
        ) else {
            panic!("expected W third");
        };
        assert!(
            w_turn
                .prompt
                .contains("Live-writer M->R->W rejected wait W")
        );
        finish_active_session_turn(&boot.state, &target);
        assert!(target_prompts.try_recv().is_err());
        assert!(
            boot.state
                .mailbox_store
                .unread_wakeups_for_session(&target)
                .expect("query wakeups after live-writer retry")
                .is_empty(),
            "repaired live-writer retry must mark target mailbox wake recovered"
        );
        boot.state.shutdown_persist_blocking();
    }

    // First-pass live-dedup subcase (no prior pending-proof map entry):
    // a live typed mailbox send queues its carrier on a Codex root via
    // BackgroundQueued before `AllUnreadAfterBoot` runs, while the session's
    // row is rejected by the live persistence worker. `AllUnreadAfterBoot`
    // sees `changed == false` with no prior pending entry, yet MUST NOT mark
    // `recoveredWake` or release the boot barrier before own-row durability
    // is proven.
    {
        let label = "boot-all-unread-live-dedup-unproved-carrier";
        let (temp, project_root, _cursor_target, _seeded_mb, _wait_id, _run_id) =
            seed_persisted_boot_wait(label, false, false, false);
        let state_path = temp.path().join("termal.sqlite");
        let (codex_target, sender) = {
            let mut inner = load_state(&state_path).unwrap().expect("persisted state");
            inner.test_run_waits.clear();
            let codex_target = inner
                .create_session(
                    Agent::Codex,
                    Some("CodexDedupTarget".to_owned()),
                    project_root.to_string_lossy().into_owned(),
                    None,
                    None,
                )
                .session
                .id;
            let idx = inner.find_session_index(&codex_target).unwrap();
            let record = inner.session_mut_by_index(idx).unwrap();
            for msg_id in ["dbody-0", "dbody-1", "dbody-2"] {
                push_message_on_record(
                    record,
                    Message::Text {
                        id: msg_id.to_owned(),
                        timestamp: stamp_now(),
                        author: Author::Assistant,
                        text: format!("retained {msg_id}"),
                        expanded_text: None,
                        source: None,
                        attachments: Vec::new(),
                    },
                );
            }
            let sender = inner
                .create_session(
                    Agent::Claude,
                    Some("DedupSender".to_owned()),
                    project_root.to_string_lossy().into_owned(),
                    None,
                    None,
                )
                .session
                .id;
            persist_state(&state_path, &inner).expect("persist codex dedup state");
            (codex_target, sender)
        };

        let boot = boot_before_listen(temp.path());
        // Corrupt codex_target's row BEFORE live send + AllUnreadAfterBoot, and
        // mark it busy so live `dispatch_turn` queues its carrier via
        // BackgroundQueued with no prior pending-proof map entry.
        {
            let mut inner = boot.state.inner.lock().unwrap();
            let idx = inner.find_session_index(&codex_target).unwrap();
            let record = inner.session_mut_by_index(idx).unwrap();
            record.session.status = SessionStatus::Active;
            record.session.messages.remove(0);
            push_message_on_record(
                record,
                Message::Text {
                    id: "dbody-2".to_owned(),
                    timestamp: stamp_now(),
                    author: Author::You,
                    text: "conflicting dbody-2 live dedup".to_owned(),
                    expanded_text: None,
                    source: None,
                    attachments: Vec::new(),
                },
            );
        }
        // Live typed mailbox append + notify queues the real TypedMailbox
        // carrier via BackgroundQueued (`dispatch_typed_mailbox_turn`) before
        // `AllUnreadAfterBoot` runs.
        boot.state
            .load_delegation_inventory_observed(|_| {})
            .expect("load delegation inventory before typed mailbox custody");
        let typed_req =
            crate::tests::mailboxes::test_request::typed_request(MailboxTestMode::Focused);
        let typed_input = SendMailboxMessageRequest {
            target_session_id: codex_target.clone(),
            message: "typed request queued before AllUnreadAfterBoot".to_owned(),
            idempotency_key: format!("{label}-typed-mail"),
            topic: Some("Typed live dedup".to_owned()),
            state_stamp: None,
            class: Some("routine".to_owned()),
        };
        let custody = boot
            .state
            .prepare_mailbox_test_request(&sender, &typed_input.idempotency_key, Some(&typed_req))
            .expect("prepare typed test request custody")
            .expect("typed custody created");
        let appended = boot
            .state
            .append_native_mailbox_message_with_test_custody(
                &sender,
                typed_input,
                NativeMailboxNamespace::Local,
                Some(custody),
            )
            .expect("append and dispatch real typed mailbox wake before boot readiness");
        {
            let inner = boot.state.inner.lock().unwrap();
            let record = &inner.sessions[inner.find_session_index(&codex_target).unwrap()];
            assert!(
                record.queued_prompts.iter().any(|q| {
                    q.source == QueuedPromptSource::TypedMailbox
                        && q.pending_prompt
                            .source
                            .as_ref()
                            .and_then(|s| s.mailbox.as_ref())
                            .is_some_and(|m| m.message_id == appended.message_id)
                }),
                "live typed append must queue a real TypedMailbox carrier"
            );
        }

        // Run post-listen boot with clock FROZEN: AllUnreadAfterBoot sees the
        // already-queued TypedMailbox carrier (`changed == false`) with no
        // prior pending-proof map entry, yet MUST NOT mark `recoveredWake` or
        // release codex_target's boot barrier while its row is rejected!
        boot.state
            .run_post_listen_boot()
            .expect("post-listen boot returns without blocking on rejected row");
        {
            let inner = boot.state.inner.lock().unwrap();
            assert!(
                !inner.boot_queue_predecessors_ready_for_session(&codex_target),
                "first-pass live dedup on rejected row MUST NOT release boot barrier before own-row proof"
            );
        }
        let stored_before_proof = boot
            .state
            .mailbox_store
            .read_message(&codex_target, &appended.message_id)
            .expect("read typed message after rejected live dedup");
        assert_ne!(
            stored_before_proof.notification_state, "recoveredWake",
            "first-pass live dedup on rejected row MUST NOT mark recoveredWake before own-row proof"
        );

        // Explicitly hold `codex_target`'s repaired proof callback on a channel
        // with the scripted clock frozen, verify `codex_target` still has no
        // `recoveredWake` while held, then release the held proof and confirm
        // `codex_target` completes and marks `recoveredWake` cleanly.
        struct ClearBootRowProofHook {
            release: Option<mpsc::Sender<()>>,
        }
        impl Drop for ClearBootRowProofHook {
            fn drop(&mut self) {
                AppState::set_test_boot_all_unread_row_proof_result_hook(None);
                if let Some(tx) = self.release.take() {
                    let _ = tx.send(());
                }
            }
        }
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let mut clear_boot_row_proof_hook = ClearBootRowProofHook {
            release: Some(release_tx),
        };
        let release_rx = Arc::new(Mutex::new(release_rx));
        let codex_for_hook = codex_target.clone();
        AppState::set_test_boot_all_unread_row_proof_result_hook(Some(Arc::new(
            move |sid, _attempt_id, res| {
                if sid == codex_for_hook && res.is_ok() {
                    let _ = entered_tx.send(());
                    let _ = release_rx.lock().unwrap().recv();
                }
                res
            },
        )));
        boot.state
            .engram_budget_clock()
            .advance(crate::prompt_queue::HUMAN_PROMPT_PERSISTENCE_BUDGET + Duration::from_secs(1));
        let _ = boot.state.persist_tx.send(PersistRequest::Delta);
        {
            let mut inner = boot.state.inner.lock().unwrap();
            let idx = inner.find_session_index(&codex_target).unwrap();
            let record = inner.session_mut_by_index(idx).unwrap();
            let last = record.session.messages.len() - 1;
            record.session.messages.remove(last);
            record.session.messages.insert(
                0,
                Message::Text {
                    id: "dbody-0".to_owned(),
                    timestamp: stamp_now(),
                    author: Author::Assistant,
                    text: "retained dbody-0".to_owned(),
                    expanded_text: None,
                    source: None,
                    attachments: Vec::new(),
                },
            );
            record.message_positions = build_message_positions(&record.session.messages);
        }
        boot.state.provider_capacity_retry_tick(chrono::Utc::now());
        phase_sync::receive(
            &entered_rx,
            "repaired live-dedup proof reached settlement callback",
        );
        assert_ne!(
            boot.state
                .mailbox_store
                .read_message(&codex_target, &appended.message_id)
                .expect("read typed message while proof held")
                .notification_state,
            "recoveredWake",
            "while own-row proof settlement is held, recoveredWake must remain unmarked"
        );
        if let Some(tx) = clear_boot_row_proof_hook.release.take() {
            tx.send(())
                .expect("release held live-dedup proof settlement");
        }
        AppState::set_test_boot_all_unread_row_proof_result_hook(None);
        boot.state.shutdown_persist_blocking();
        assert_eq!(
            boot.state
                .mailbox_store
                .read_message(&codex_target, &appended.message_id)
                .expect("read typed message after held proof released")
                .notification_state,
            "recoveredWake",
            "after releasing held live-dedup proof, recoveredWake must be marked"
        );
    }
}

#[test]
fn boot_rejected_wait_workflow_stop_reconciles_with_healthy_neighbor() {
    struct ClearHooks;
    impl Drop for ClearHooks {
        fn drop(&mut self) {
            crate::TEST_QUEUED_PROMPT_DURABILITY_RESULT_HOOK.with(|slot| *slot.borrow_mut() = None);
            crate::TEST_QUEUED_PROMPT_DURABILITY_AFTER_SETTLE
                .with(|slot| *slot.borrow_mut() = None);
            crate::prompt_queue::wait_delivery::TEST_CONFIRM_WAIT_WITHDRAWAL_HOOK
                .with(|slot| *slot.borrow_mut() = None);
        }
    }

    // `stop_orchestrator_instance` with a member holding a boot-placed rejected
    // wait W1 and a healthy sibling member confirms W1's withdrawal and releases
    // the member's boot barrier (never stranding in RejectedWaitPlacement).
    {
        let _clear = ClearHooks;
        let label = "boot-workflow-stop-reconciles";
        let (temp, project_root, target, mailbox_id, _wait_id, _run_id) =
            seed_persisted_boot_wait(label, true, false, true);
        let mailbox_id = mailbox_id.expect("unread mailbox seeded");
        let state_path = temp.path().join("termal.sqlite");
        let neighbor = {
            let mut inner = load_state(&state_path).unwrap().expect("persisted state");
            inner.test_run_waits.clear();
            let idx = inner.find_session_index(&target).unwrap();
            let w1_rec = crate::tests::session_stop_idle_wait::seeded_delegation_wait(
                "workflow-stop-boot-w1",
                &target,
            );
            let w1_id = crate::prompt_queue::wait_delivery::queue(
                &mut inner,
                idx,
                crate::prompt_queue::wait_delivery::Source::Delegation(&w1_rec),
                "Workflow-stop boot W1".to_owned(),
            )
            .expect("queue W1");
            inner.wait_rows.delegations.clear();
            let record = inner.session_mut_by_index(idx).unwrap();
            let pos = record
                .queued_prompts
                .iter()
                .position(|q| q.pending_prompt.id == w1_id)
                .unwrap();
            let entry = record.queued_prompts.remove(pos).unwrap();
            record.queued_prompt_durability_holds.remove(&w1_id);
            let delivery = record.prompt_deliveries.get_mut(&w1_id).unwrap();
            delivery.disposition = PromptDeliveryDisposition::Rejected;
            delivery.sequence = 1;
            delivery.reason = Some("runtime unavailable".to_owned());
            delivery.entry = Some(entry);
            delivery.turn_generation = Some(1);
            sync_pending_prompts(record);
            record.session.status = SessionStatus::Idle;

            let neighbor = inner
                .create_session(
                    Agent::Gemini,
                    None,
                    project_root.to_string_lossy().into_owned(),
                    None,
                    None,
                )
                .session
                .id;
            inner.orchestrator_instances.push(
                serde_json::from_value(json!({
                    "id": "workflow-boot-stop",
                    "templateId": "template",
                    "status": "running",
                    "createdAt": stamp_now(),
                    "templateSnapshot": {
                        "id": "template",
                        "name": "Workflow",
                        "createdAt": stamp_now(),
                        "updatedAt": stamp_now()
                    },
                    "sessionInstances": [
                        { "templateSessionId": "member-0", "sessionId": target },
                        { "templateSessionId": "member-1", "sessionId": neighbor }
                    ]
                }))
                .unwrap(),
            );
            persist_state(&state_path, &inner).expect("persist workflow-stop state");
            neighbor
        };

        let boot = boot_before_listen(temp.path());
        let (target_runtime, target_prompts) = test_acp_runtime_handle(AcpAgent::Cursor, label);
        let (neighbor_runtime, _neighbor_prompts) =
            test_acp_runtime_handle(AcpAgent::Gemini, &format!("{label}-neighbor"));
        boot.state
            .install_test_acp_runtime_override(AcpAgent::Cursor, target_runtime);
        boot.state
            .install_test_acp_runtime_override(AcpAgent::Gemini, neighbor_runtime);

        let (w_fail_tx, w_fail_rx) = mpsc::channel();
        let (after_tx, after_rx) = mpsc::channel();
        let target_for_hook = target.clone();
        crate::TEST_QUEUED_PROMPT_DURABILITY_RESULT_HOOK.with(|slot| {
            *slot.borrow_mut() = Some(Arc::new(move |sid, pid, nonce, res| {
                if sid == target_for_hook {
                    let _ = w_fail_tx.send((pid.to_owned(), nonce.to_owned()));
                    return Err(crate::persist::PersistFenceError::WriteFailed(
                        "injected W1 failure before Workflow stop".to_owned(),
                    ));
                }
                res
            }));
        });
        let target_for_after = target.clone();
        crate::TEST_QUEUED_PROMPT_DURABILITY_AFTER_SETTLE.with(|slot| {
            *slot.borrow_mut() = Some(Arc::new(move |sid, pid, _nonce| {
                if sid == target_for_after {
                    let _ = after_tx.send(pid.to_owned());
                }
            }));
        });
        boot.state
            .run_post_listen_boot()
            .expect("post-listen boot completes");
        let (w1_new_id, _w1_nonce) =
            phase_sync::receive(&w_fail_rx, "boot W1 failed before workflow stop");
        let _ = phase_sync::receive(&after_rx, "boot W1 failure settled before workflow stop");
        crate::TEST_QUEUED_PROMPT_DURABILITY_RESULT_HOOK.with(|slot| *slot.borrow_mut() = None);
        crate::TEST_QUEUED_PROMPT_DURABILITY_AFTER_SETTLE.with(|slot| *slot.borrow_mut() = None);

        {
            let inner = boot.state.inner.lock().unwrap();
            assert!(!inner.boot_queue_predecessors_ready_for_session(&target));
            assert!(inner.boot_queue_predecessors_ready_for_session(&neighbor));
        }

        boot.state
            .stop_orchestrator_instance("workflow-boot-stop")
            .expect("stop_orchestrator_instance succeeds");

        {
            let inner = boot.state.inner.lock().unwrap();
            assert!(
                inner.boot_queue_predecessors_ready_for_session(&target),
                "confirmed Workflow stop must reconcile withdrawn boot W1 and open target's boot barrier"
            );
            assert!(inner.boot_queue_predecessors_ready_for_session(&neighbor));
            let record = &inner.sessions[inner.find_session_index(&target).unwrap()];
            assert!(
                !record
                    .queued_prompts
                    .iter()
                    .any(|q| q.pending_prompt.id == w1_new_id),
                "withdrawn boot W1 must stay removed from queue"
            );
        }

        let started = boot
            .state
            .dispatch_next_queued_turn_with_prompt(&target, true)
            .expect("explicit Resume succeeds after Workflow stop reconciled boot W1")
            .expect(
                "explicit Resume must start M after confirmed Workflow stop reconciled boot W1",
            );
        let _ = deliver_turn_dispatch(&boot.state, started.dispatch);
        let AcpRuntimeCommand::Prompt(m_turn) = phase_sync::receive(
            &target_prompts,
            "after Workflow stop reconciled boot W1, target delivers M",
        ) else {
            panic!("expected M turn");
        };
        assert!(m_turn.prompt.contains(&mailbox_id));
        finish_active_session_turn(&boot.state, &target);
        boot.state.shutdown_persist_blocking();
    }

    // Subcase 2: Locked-only `clear_stopped_orchestrator_queued_prompts`
    // (matching the stopped-orchestrator clear helper in `orchestrators/mod.rs`
    // and the deadlock-stop loop in `orchestrators/transitions.rs`) stages
    // the withdrawn boot W1 proof under `StateInner` without I/O, and the
    // existing retry tick confirms it off-lock and opens the boot barrier.
    {
        let _clear = ClearHooks;
        let label = "boot-workflow-stop-locked-only-reconciles";
        let (temp, _project_root, target, _mailbox_id, _wait_id, _run_id) =
            seed_persisted_boot_wait(label, true, false, true);
        let state_path = temp.path().join("termal.sqlite");
        {
            let mut inner = load_state(&state_path).unwrap().expect("persisted state");
            inner.test_run_waits.clear();
            let idx = inner.find_session_index(&target).unwrap();
            let w1_rec = crate::tests::session_stop_idle_wait::seeded_delegation_wait(
                "workflow-locked-only-w1",
                &target,
            );
            let w1_id = crate::prompt_queue::wait_delivery::queue(
                &mut inner,
                idx,
                crate::prompt_queue::wait_delivery::Source::Delegation(&w1_rec),
                "Locked-only workflow-stop boot W1".to_owned(),
            )
            .expect("queue W1");
            inner.wait_rows.delegations.clear();
            let record = inner.session_mut_by_index(idx).unwrap();
            let pos = record
                .queued_prompts
                .iter()
                .position(|q| q.pending_prompt.id == w1_id)
                .unwrap();
            let entry = record.queued_prompts.remove(pos).unwrap();
            record.queued_prompt_durability_holds.remove(&w1_id);
            let delivery = record.prompt_deliveries.get_mut(&w1_id).unwrap();
            delivery.disposition = PromptDeliveryDisposition::Rejected;
            delivery.sequence = 1;
            delivery.reason = Some("runtime unavailable".to_owned());
            delivery.entry = Some(entry);
            delivery.turn_generation = Some(1);
            sync_pending_prompts(record);
            record.session.status = SessionStatus::Idle;
            persist_state(&state_path, &inner).expect("persist locked-only state");
        }
        let boot = boot_before_listen(temp.path());
        let (target_runtime, _target_prompts) = test_acp_runtime_handle(AcpAgent::Cursor, label);
        boot.state
            .install_test_acp_runtime_override(AcpAgent::Cursor, target_runtime);

        let (w_fail_tx, w_fail_rx) = mpsc::channel();
        let (after_tx, after_rx) = mpsc::channel();
        let target_for_hook = target.clone();
        crate::TEST_QUEUED_PROMPT_DURABILITY_RESULT_HOOK.with(|slot| {
            *slot.borrow_mut() = Some(Arc::new(move |sid, pid, nonce, res| {
                if sid == target_for_hook {
                    let _ = w_fail_tx.send((pid.to_owned(), nonce.to_owned()));
                    return Err(crate::persist::PersistFenceError::WriteFailed(
                        "injected W1 failure before locked-only clear_workflow".to_owned(),
                    ));
                }
                res
            }));
        });
        let target_for_after = target.clone();
        crate::TEST_QUEUED_PROMPT_DURABILITY_AFTER_SETTLE.with(|slot| {
            *slot.borrow_mut() = Some(Arc::new(move |sid, pid, _nonce| {
                if sid == target_for_after {
                    let _ = after_tx.send(pid.to_owned());
                }
            }));
        });
        boot.state
            .run_post_listen_boot()
            .expect("post-listen boot completes");
        let _ = phase_sync::receive(&w_fail_rx, "boot W1 failed before locked-only clear");
        let _ = phase_sync::receive(
            &after_rx,
            "boot W1 failure settled before locked-only clear",
        );
        crate::TEST_QUEUED_PROMPT_DURABILITY_RESULT_HOOK.with(|slot| *slot.borrow_mut() = None);
        crate::TEST_QUEUED_PROMPT_DURABILITY_AFTER_SETTLE.with(|slot| *slot.borrow_mut() = None);

        {
            let mut inner = boot.state.inner.lock().unwrap();
            let idx = inner.find_session_index(&target).unwrap();
            assert!(
                crate::session::clear_stopped_orchestrator_queued_prompts(&mut inner, idx),
                "locked-only clear_stopped_orchestrator_queued_prompts must still return bool true"
            );
            boot.state.commit_locked(&mut inner).unwrap();
            assert!(
                !inner.boot_queue_predecessors_ready_for_session(&target),
                "locked-only helper must not open barrier before off-lock confirmation"
            );
        }
        boot.state.provider_capacity_retry_tick(chrono::Utc::now());
        {
            let poll = phase_sync::PollGuard::new();
            loop {
                let ready = {
                    let inner = boot.state.inner.lock().unwrap();
                    inner.boot_queue_predecessors_ready_for_session(&target)
                };
                if ready {
                    break;
                }
                poll.wait("retry tick confirms staged locked-only workflow withdrawal and opens boot barrier");
            }
        }
        boot.state.shutdown_persist_blocking();
    }
}

#[test]
fn boot_all_unread_mark_failure_does_not_reuse_old_proof_for_new_live_carrier_and_pass2_handles_retryable_tick()
 {
    // Part 1: After `AllUnreadAfterBoot` proves boundary A's row and `mark`
    // fails, a live send B arriving while `target` stays boot-held mutates /
    // coalesces the queued carrier. With `target`'s row now blocked from
    // committing, retrying `AllUnreadAfterBoot` MUST NOT reuse A's proof to
    // mark B `recoveredWake` or release `target`'s boot barrier.
    {
        let label = "boot-all-unread-mark-fail-live-b";
        let (temp, project_root, target, _seeded_mb, _wait_id, _run_id) =
            seed_persisted_boot_wait(label, false, false, false);
        let state_path = temp.path().join("termal.sqlite");
        let (sender, mailbox_id_a) = {
            let mut inner = load_state(&state_path).unwrap().expect("persisted state");
            inner.test_run_waits.clear();
            let idx = inner.find_session_index(&target).unwrap();
            let record = inner.session_mut_by_index(idx).unwrap();
            for msg_id in ["m1-body-0", "m1-body-1", "m1-body-2"] {
                push_message_on_record(
                    record,
                    Message::Text {
                        id: msg_id.to_owned(),
                        timestamp: stamp_now(),
                        author: Author::Assistant,
                        text: format!("retained {msg_id}"),
                        expanded_text: None,
                        source: None,
                        attachments: Vec::new(),
                    },
                );
            }
            let sender = inner
                .create_session(
                    Agent::Claude,
                    Some("MarkFailSender".to_owned()),
                    project_root.to_string_lossy().into_owned(),
                    None,
                    None,
                )
                .session
                .id;
            persist_state(&state_path, &inner).expect("persist mark-fail live-b state");
            let boot_seed = boot_before_listen(temp.path());
            let mail_a = boot_seed
                .state
                .mailbox_store
                .append(&MailboxAppendInput {
                    sender_session_id: sender.clone(),
                    sender_name: "MarkFailSender".to_owned(),
                    target_session_id: target.clone(),
                    target_name: "Target".to_owned(),
                    body: "Initial unread mail A".to_owned(),
                    idempotency_key: format!("{label}-mail-a"),
                    topic: Some("Topic A".to_owned()),
                    state_stamp: None,
                })
                .expect("append mail A");
            boot_seed.state.shutdown_persist_blocking();
            (sender, mail_a.mailbox_id.clone())
        };

        let boot = boot_before_listen(temp.path());
        let (target_runtime, target_prompts) = test_acp_runtime_handle(AcpAgent::Cursor, label);
        boot.state
            .install_test_acp_runtime_override(AcpAgent::Cursor, target_runtime);

        let (mark_failed_tx, mark_failed_rx) = mpsc::channel();
        let target_for_mark = target.clone();
        let mut failed_once = false;
        AppState::set_test_wake_queue_mark_fault_hook(Some(Box::new(move |sid, _mb, recovery| {
            if sid == target_for_mark
                && recovery == MailboxWakeupRecovery::AllUnreadAfterBoot
                && !failed_once
            {
                failed_once = true;
                let _ = mark_failed_tx.send(());
                Some(anyhow::anyhow!("injected mark failure on A"))
            } else {
                None
            }
        })));
        let _clear = DeferResetBootMailboxFaultHook;

        boot.state
            .run_post_listen_boot()
            .expect("post-listen boot completes");
        phase_sync::receive(
            &mark_failed_rx,
            "mail A proved and reached injected mark fault",
        );
        AppState::set_test_wake_queue_mark_fault_hook(None);

        // Corrupt target's row so any subsequent write for B is rejected by the
        // live persist worker, then append & live-coalesce mail B while target
        // is still boot-held in AllUnreadMailbox.
        {
            let mut inner = boot.state.inner.lock().unwrap();
            assert!(!inner.boot_queue_predecessors_ready_for_session(&target));
            let idx = inner.find_session_index(&target).unwrap();
            let record = inner.session_mut_by_index(idx).unwrap();
            record.session.messages.remove(0);
            push_message_on_record(
                record,
                Message::Text {
                    id: "m1-body-2".to_owned(),
                    timestamp: stamp_now(),
                    author: Author::You,
                    text: "conflicting m1-body-2 before live B".to_owned(),
                    expanded_text: None,
                    source: None,
                    attachments: Vec::new(),
                },
            );
        }
        let mail_b = boot
            .state
            .append_mailbox_message_and_notify(
                &sender,
                SendMailboxMessageRequest {
                    target_session_id: target.clone(),
                    message: "Second live mail B coalescing while held".to_owned(),
                    idempotency_key: format!("{label}-mail-b"),
                    topic: Some("Topic B".to_owned()),
                    state_stamp: None,
                    class: Some("routine".to_owned()),
                },
            )
            .expect("append and notify live mail B");
        assert_eq!(mail_b.mailbox_id, mailbox_id_a);
        assert!(mail_b.sequence >= 2);

        // Retry with clock FROZEN while B's row cannot persist: MUST NOT reuse
        // A's proof to mark B recoveredWake or release target!
        boot.state.provider_capacity_retry_tick(chrono::Utc::now());
        {
            let inner = boot.state.inner.lock().unwrap();
            assert!(
                !inner.boot_queue_predecessors_ready_for_session(&target),
                "retry after mark failure on A must NOT release target using A's proof once live B arrived unproved"
            );
        }
        let stored_b_before = boot
            .state
            .mailbox_store
            .read_message(&target, &mail_b.message_id)
            .expect("read mail B while B is unproved");
        assert_ne!(
            stored_b_before.notification_state, "recoveredWake",
            "retry after mark failure on A must NOT mark live mail B recoveredWake before B's own row proof"
        );
        assert!(target_prompts.try_recv().is_err());

        // Advance clock past budget, repair target's row, and retry: now B's
        // own row commits, B is marked recoveredWake, and target delivers B once!
        boot.state
            .engram_budget_clock()
            .advance(crate::prompt_queue::HUMAN_PROMPT_PERSISTENCE_BUDGET + Duration::from_secs(1));
        let _ = boot.state.persist_tx.send(PersistRequest::Delta);
        {
            let mut inner = boot.state.inner.lock().unwrap();
            let idx = inner.find_session_index(&target).unwrap();
            let record = inner.session_mut_by_index(idx).unwrap();
            let last = record.session.messages.len() - 1;
            record.session.messages.remove(last);
            record.session.messages.insert(
                0,
                Message::Text {
                    id: "m1-body-0".to_owned(),
                    timestamp: stamp_now(),
                    author: Author::Assistant,
                    text: "retained m1-body-0".to_owned(),
                    expanded_text: None,
                    source: None,
                    attachments: Vec::new(),
                },
            );
            record.message_positions = build_message_positions(&record.session.messages);
        }
        boot.state.provider_capacity_retry_tick(chrono::Utc::now());
        let AcpRuntimeCommand::Prompt(delivered_b) = phase_sync::receive(
            &target_prompts,
            "repaired target proves B, marks recovered, and delivers B once",
        ) else {
            panic!("expected delivered mail B prompt");
        };
        assert!(delivered_b.prompt.contains(&mail_b.mailbox_id));
        assert!(
            delivered_b
                .prompt
                .contains(&format!("#{}", mail_b.sequence))
        );
        finish_active_session_turn(&boot.state, &target);
        assert!(target_prompts.try_recv().is_err());
        let stored_b_after = boot
            .state
            .mailbox_store
            .read_message(&target, &mail_b.message_id)
            .expect("read mail B after B recovery");
        assert!(
            matches!(
                stored_b_after.notification_state.as_str(),
                "recoveredWake" | "deliveredToIdleSession"
            ),
            "repaired B must be marked recoveredWake/delivered after own-row proof, got {}",
            stored_b_after.notification_state
        );
        boot.state.shutdown_persist_blocking();
    }

    // Part 2: Boot Pass 2 `tick_settled()` must recognize a fence whose first
    // retryable/unmatched tick already completed (`last_tick.is_some()`) even
    // after `mark_in_tick` moves it back into `InTick` or a retryable error
    // returns it to `Accepted`, while never treating untouched `Accepted`/`InTick`
    // (`last_tick == None`) as settled.
    {
        let clock = crate::engram::host_adapter::EngramBudgetClock::Real;
        let deadline = clock.now() + crate::prompt_queue::HUMAN_PROMPT_PERSISTENCE_BUDGET;
        let (fence, waiter) = crate::persist::PersistFence::new_with_clock(
            crate::persist::PersistFenceTarget::HumanPromptRow {
                session_id: "session-pass2-tick".to_owned(),
                minimum: crate::persist::PersistSessionWriteStamp {
                    incarnation: Arc::new(()),
                    mutation_stamp: 1,
                },
            },
            deadline,
            clock,
        );
        assert!(
            !AppState::test_boot_all_unread_fence_tick_settled(&waiter),
            "Queued fence without completed tick must not report tick_settled"
        );
        {
            let mut progress = waiter.completion.progress();
            progress.phase = crate::persist::PersistFencePhase::Accepted;
            progress.last_tick = None;
        }
        assert!(
            !AppState::test_boot_all_unread_fence_tick_settled(&waiter),
            "Accepted fence with no prior completed tick must not report tick_settled"
        );
        {
            let mut progress = waiter.completion.progress();
            progress.phase = crate::persist::PersistFencePhase::InTick;
            progress.last_tick = None;
        }
        assert!(
            !AppState::test_boot_all_unread_fence_tick_settled(&waiter),
            "InTick fence with no prior completed tick must not report tick_settled"
        );
        {
            let mut progress = waiter.completion.progress();
            progress.phase = crate::persist::PersistFencePhase::Accepted;
            progress.last_tick = Some((None, crate::persist::PersistTickTimings::default()));
        }
        assert!(
            AppState::test_boot_all_unread_fence_tick_settled(&waiter),
            "Accepted fence whose first retryable tick completed (last_tick.is_some()) must release Pass 2"
        );
        {
            let mut progress = waiter.completion.progress();
            progress.phase = crate::persist::PersistFencePhase::InTick;
        }
        assert!(
            AppState::test_boot_all_unread_fence_tick_settled(&waiter),
            "fence already back in next InTick after a completed first tick (last_tick.is_some()) must release Pass 2"
        );
        assert!(
            waiter.completion.result.lock().unwrap().is_none(),
            "completed retryable/next-InTick observation must NOT grant ACK"
        );
        drop(fence);
    }
}

#[test]
fn boot_withdrawal_retry_is_non_blocking_and_double_stop_failure_clears_only_own_deps() {
    struct ClearHooks;
    impl Drop for ClearHooks {
        fn drop(&mut self) {
            crate::TEST_QUEUED_PROMPT_DURABILITY_RESULT_HOOK.with(|slot| *slot.borrow_mut() = None);
            crate::TEST_QUEUED_PROMPT_DURABILITY_AFTER_SETTLE
                .with(|slot| *slot.borrow_mut() = None);
            crate::prompt_queue::wait_delivery::TEST_CONFIRM_WAIT_WITHDRAWAL_HOOK
                .with(|slot| *slot.borrow_mut() = None);
            AppState::set_test_boot_mailbox_recovery_fault_hook(None);
            AppState::set_test_wake_queue_commit_fault_hook(None);
            AppState::set_test_wake_queue_mark_fault_hook(None);
        }
    }
    let _clear_hooks = ClearHooks;

    // Part 1: A held `WaitWithdrawal` retry for `target` in `RejectedWaitPlacement`
    // MUST NOT block `provider_capacity_retry_tick` from serving an unrelated
    // healthy session (`peer`, which sorts AFTER `target`) while the clock is
    // frozen, and releasing the held `WaitWithdrawal` fence must release `target`
    // and deliver its remaining work exactly once.
    {
        let label = "boot-withdrawal-nonblocking-retry";
        let (temp, project_root, target, _seeded_mb, _wait_id, _run_id) =
            seed_persisted_boot_wait(label, false, false, false);
        let state_path = temp.path().join("termal.sqlite");
        let (peer, peer_mailbox_id) = {
            let mut inner = load_state(&state_path).unwrap().expect("persisted state");
            inner.test_run_waits.clear();
            let idx = inner.find_session_index(&target).unwrap();
            let w_rec = crate::tests::session_stop_idle_wait::seeded_delegation_wait(
                "nonblock-wd-w1",
                &target,
            );
            let w_id = crate::prompt_queue::wait_delivery::queue(
                &mut inner,
                idx,
                crate::prompt_queue::wait_delivery::Source::Delegation(&w_rec),
                "Non-blocking boot withdrawal wait W1".to_owned(),
            )
            .expect("queue W1");
            inner.wait_rows.delegations.clear();
            let record = inner.session_mut_by_index(idx).unwrap();
            let pos = record
                .queued_prompts
                .iter()
                .position(|q| q.pending_prompt.id == w_id)
                .unwrap();
            let entry = record.queued_prompts.remove(pos).unwrap();
            record.queued_prompt_durability_holds.remove(&w_id);
            let delivery = record.prompt_deliveries.get_mut(&w_id).unwrap();
            delivery.disposition = PromptDeliveryDisposition::Rejected;
            delivery.sequence = 1;
            delivery.reason = Some("runtime unavailable".to_owned());
            delivery.entry = Some(entry);
            delivery.turn_generation = Some(1);
            sync_pending_prompts(record);

            let sender = inner
                .create_session(
                    Agent::Claude,
                    Some("NonBlockSender".to_owned()),
                    project_root.to_string_lossy().into_owned(),
                    None,
                    None,
                )
                .session
                .id;
            let peer = inner
                .create_session(
                    Agent::Gemini,
                    Some("NonBlockPeer".to_owned()),
                    project_root.to_string_lossy().into_owned(),
                    None,
                    None,
                )
                .session
                .id;
            assert!(
                target < peer,
                "target ({target}) must sort before peer ({peer}) so retry tick visits target first"
            );
            let p_idx = inner.find_session_index(&peer).unwrap();
            let p_orch_id = inner.next_message_id();
            let p_rec = inner.session_mut_by_index(p_idx).unwrap();
            queue_prompt_on_record_with_source(
                p_rec,
                PendingPrompt {
                    id: p_orch_id,
                    timestamp: stamp_now(),
                    text: "Peer workflow after unread mail".to_owned(),
                    expanded_text: None,
                    attachments: Vec::new(),
                    source: None,
                    engram_interrupted: false,
                    is_engram_retained: false,
                },
                Vec::new(),
                QueuedPromptSource::Orchestrator,
            );
            sync_pending_prompts(p_rec);
            persist_state(&state_path, &inner).expect("persist nonblock withdrawal state");

            let boot_seed = boot_before_listen(temp.path());
            let peer_mail = boot_seed
                .state
                .mailbox_store
                .append(&MailboxAppendInput {
                    sender_session_id: sender,
                    sender_name: "NonBlockSender".to_owned(),
                    target_session_id: peer.clone(),
                    target_name: "NonBlockPeer".to_owned(),
                    body: "Healthy peer unread mail".to_owned(),
                    idempotency_key: format!("{label}-peer-mail"),
                    topic: Some("Peer topic".to_owned()),
                    state_stamp: None,
                })
                .expect("append peer mail");
            boot_seed.state.shutdown_persist_blocking();
            (peer, peer_mail.mailbox_id.clone())
        };

        let mut boot = boot_before_listen(temp.path());
        let (target_runtime, target_prompts) = test_acp_runtime_handle(AcpAgent::Cursor, label);
        let (peer_runtime, peer_prompts) =
            test_acp_runtime_handle(AcpAgent::Gemini, &format!("{label}-peer"));
        boot.state
            .install_test_acp_runtime_override(AcpAgent::Cursor, target_runtime);
        boot.state
            .install_test_acp_runtime_override(AcpAgent::Gemini, peer_runtime);

        // Fail peer's initial boot recovery once so peer also sits in
        // `boot_mailbox_recovery_failed_sessions` behind `target`.
        let peer_for_fault = peer.clone();
        let mut peer_faulted = false;
        AppState::set_test_boot_mailbox_recovery_fault_hook(Some(Box::new(move |sid, rec| {
            if sid == peer_for_fault
                && rec == MailboxWakeupRecovery::AllUnreadAfterBoot
                && !peer_faulted
            {
                peer_faulted = true;
                Some(anyhow::anyhow!("transient peer initial boot fault"))
            } else {
                None
            }
        })));
        // Fail W1's initial boot durability proof so target stays in
        // `RejectedWaitPlacement`, then Stop target with failed withdrawal
        // confirmation so W1 enters `boot_withdrawal_proof_retries`.
        let (w_fail_tx, w_fail_rx) = mpsc::channel();
        let (after_tx, after_rx) = mpsc::channel();
        let target_for_hook = target.clone();
        crate::TEST_QUEUED_PROMPT_DURABILITY_RESULT_HOOK.with(|slot| {
            *slot.borrow_mut() = Some(Arc::new(move |sid, pid, _nonce, res| {
                if sid == target_for_hook {
                    let _ = w_fail_tx.send(pid.to_owned());
                    return Err(crate::persist::PersistFenceError::WriteFailed(
                        "injected W1 proof failure before Stop".to_owned(),
                    ));
                }
                res
            }));
        });
        let target_for_after = target.clone();
        crate::TEST_QUEUED_PROMPT_DURABILITY_AFTER_SETTLE.with(|slot| {
            *slot.borrow_mut() = Some(Arc::new(move |sid, pid, _nonce| {
                if sid == target_for_after {
                    let _ = after_tx.send(pid.to_owned());
                }
            }));
        });
        boot.state
            .run_post_listen_boot()
            .expect("post-listen boot completes");
        let _ = phase_sync::receive(&w_fail_rx, "W1 proof failed");
        let _ = phase_sync::receive(&after_rx, "W1 proof failure settled");
        crate::TEST_QUEUED_PROMPT_DURABILITY_RESULT_HOOK.with(|slot| *slot.borrow_mut() = None);
        crate::TEST_QUEUED_PROMPT_DURABILITY_AFTER_SETTLE.with(|slot| *slot.borrow_mut() = None);

        // Stop target while withdrawal confirmation fails -> W1 moves into
        // `boot_withdrawal_proof_retries` and target stays held.
        crate::prompt_queue::wait_delivery::TEST_CONFIRM_WAIT_WITHDRAWAL_HOOK.with(|slot| {
            *slot.borrow_mut() = Some(Arc::new(|| {
                Some(ApiError::internal("injected initial Stop withdrawal fail"))
            }));
        });
        let _ = boot.state.request_stop_session(&target);
        crate::prompt_queue::wait_delivery::TEST_CONFIRM_WAIT_WITHDRAWAL_HOOK
            .with(|slot| *slot.borrow_mut() = None);

        // Queue a fresh post-Stop orchestrator prompt behind target's boot
        // barrier so releasing target delivers it exactly once.
        {
            let mut inner = boot.state.inner.lock().unwrap();
            assert!(!inner.boot_queue_predecessors_ready_for_session(&target));
            let idx = inner.find_session_index(&target).unwrap();
            let orch_id = inner.next_message_id();
            let rec = inner.session_mut_by_index(idx).unwrap();
            rec.set_auto_dispatch_blocked(false);
            queue_prompt_on_record_with_source(
                rec,
                PendingPrompt {
                    id: orch_id,
                    timestamp: stamp_now(),
                    text: "Target post-withdrawal prompt".to_owned(),
                    expanded_text: None,
                    attachments: Vec::new(),
                    source: None,
                    engram_interrupted: false,
                    is_engram_retained: false,
                },
                Vec::new(),
                QueuedPromptSource::Orchestrator,
            );
            sync_pending_prompts(rec);
        }

        // Attach DeliveryWriter holding `WaitWithdrawal` fences open!
        let writer =
            crate::tests::prompt_delivery::DeliveryWriter::controlled(&mut boot.state, true);

        // Run `provider_capacity_retry_tick` on a worker thread so we can
        // prove it returns WITHOUT blocking on target's held withdrawal fence
        // AND serves `peer` immediately while `held_withdrawal` stays open!
        let state_for_tick = boot.state.clone();
        let (tick_done_tx, tick_done_rx) = mpsc::channel();
        let tick_handle = std::thread::spawn(move || {
            state_for_tick.provider_capacity_retry_tick(chrono::Utc::now());
            let _ = tick_done_tx.send(());
        });

        let held_withdrawal = writer.take(crate::tests::prompt_delivery::HeldFence::Withdrawal);
        phase_sync::receive(
            &tick_done_rx,
            "retry tick must return without blocking on held target WaitWithdrawal fence",
        );
        tick_handle.join().expect("retry tick thread joined");

        // Unrelated healthy `peer` MUST have recovered and delivered its unread
        // mail while `target`'s withdrawal fence is STILL held open!
        let AcpRuntimeCommand::Prompt(peer_turn) = phase_sync::receive(
            &peer_prompts,
            "healthy peer recovers on retry tick while target WaitWithdrawal fence is still held",
        ) else {
            panic!("expected peer mail turn");
        };
        assert!(peer_turn.prompt.contains(&peer_mailbox_id));
        finish_active_session_turn(&boot.state, &peer);

        // Target MUST still be held with zero dispatches while withdrawal is held.
        {
            let inner = boot.state.inner.lock().unwrap();
            assert!(!inner.boot_queue_predecessors_ready_for_session(&target));
        }
        assert!(target_prompts.try_recv().is_err());

        // Release target's held WaitWithdrawal fence -> target releases and
        // delivers its queued prompt EXACTLY ONCE!
        held_withdrawal.finish(Ok(()));
        let AcpRuntimeCommand::Prompt(target_turn) = phase_sync::receive(
            &target_prompts,
            "target releases and delivers post-withdrawal prompt once after held WaitWithdrawal confirms",
        ) else {
            panic!("expected target post-withdrawal prompt");
        };
        assert!(target_turn.prompt.contains("Target post-withdrawal prompt"));
        finish_active_session_turn(&boot.state, &target);
        assert!(target_prompts.try_recv().is_err());
        drop(writer);
        boot.state.shutdown_persist_blocking();
    }

    // Part 2: Double persistence failure — non-boot Cancel fails on predecessor P
    // (`failed_wait_withdrawal_predecessors` has P), then a Stop commit fails on
    // boot-tracked D (`note_failed_boot_withdrawals_locked`):
    // - (a) When no other successor depends on P, D's own dependency on P is
    //   cleared and P's failed mark prunes, so D's withdrawal retry succeeds
    //   and Resume is NOT permanently refused.
    // - (b) When another live queued successor E also depends on P, D's own
    //   dependency on P is cleared while P's failed mark is PRESERVED for E
    //   and D's own withdrawal obligation remains active.
    for keep_live_successor_e in [false, true] {
        let label = if keep_live_successor_e {
            "boot-double-stop-keep-e-barrier"
        } else {
            "boot-double-stop-prune-p-unblock-d"
        };
        let (temp, _project_root, target, _seeded_mb, _wait_id, _run_id) =
            seed_persisted_boot_wait(label, false, false, false);
        let state_path = temp.path().join("termal.sqlite");
        {
            let mut inner = load_state(&state_path).unwrap().expect("persisted state");
            inner.test_run_waits.clear();
            let idx = inner.find_session_index(&target).unwrap();
            let w_rec = crate::tests::session_stop_idle_wait::seeded_delegation_wait(
                "double-stop-d",
                &target,
            );
            let d_id = crate::prompt_queue::wait_delivery::queue(
                &mut inner,
                idx,
                crate::prompt_queue::wait_delivery::Source::Delegation(&w_rec),
                "Boot-tracked wait D behind failed predecessor P".to_owned(),
            )
            .expect("queue D");
            inner.wait_rows.delegations.clear();
            let record = inner.session_mut_by_index(idx).unwrap();
            let pos = record
                .queued_prompts
                .iter()
                .position(|q| q.pending_prompt.id == d_id)
                .unwrap();
            let entry = record.queued_prompts.remove(pos).unwrap();
            record.queued_prompt_durability_holds.remove(&d_id);
            let delivery = record.prompt_deliveries.get_mut(&d_id).unwrap();
            delivery.disposition = PromptDeliveryDisposition::Rejected;
            delivery.sequence = 1;
            delivery.reason = Some("runtime unavailable".to_owned());
            delivery.entry = Some(entry);
            delivery.turn_generation = Some(1);
            sync_pending_prompts(record);
            persist_state(&state_path, &inner).expect("persist double-stop state");
        }

        let boot = boot_before_listen(temp.path());
        let (w_fail_tx, w_fail_rx) = mpsc::channel();
        let (after_tx, after_rx) = mpsc::channel();
        let target_for_hook = target.clone();
        crate::TEST_QUEUED_PROMPT_DURABILITY_RESULT_HOOK.with(|slot| {
            *slot.borrow_mut() = Some(Arc::new(move |sid, pid, _nonce, res| {
                if sid == target_for_hook {
                    let _ = w_fail_tx.send(pid.to_owned());
                    return Err(crate::persist::PersistFenceError::WriteFailed(
                        "injected D proof failure before double Stop".to_owned(),
                    ));
                }
                res
            }));
        });
        let target_for_after = target.clone();
        crate::TEST_QUEUED_PROMPT_DURABILITY_AFTER_SETTLE.with(|slot| {
            *slot.borrow_mut() = Some(Arc::new(move |sid, pid, _nonce| {
                if sid == target_for_after {
                    let _ = after_tx.send(pid.to_owned());
                }
            }));
        });
        boot.state
            .run_post_listen_boot()
            .expect("post-listen boot completes");
        let d_id = phase_sync::receive(&w_fail_rx, "boot D proof failed");
        let _ = phase_sync::receive(&after_rx, "boot D proof failure settled");
        crate::TEST_QUEUED_PROMPT_DURABILITY_RESULT_HOOK.with(|slot| *slot.borrow_mut() = None);
        crate::TEST_QUEUED_PROMPT_DURABILITY_AFTER_SETTLE.with(|slot| *slot.borrow_mut() = None);

        // Simulate failed non-boot Cancel of predecessor P and record D's
        // dependency on P (plus optionally another live successor E's dependency on P).
        let pred_p = "pred-p-failed-cancel".to_owned();
        let succ_e = "succ-e-live".to_owned();
        {
            let mut inner = boot.state.inner.lock().unwrap();
            inner.note_failed_wait_withdrawal_predecessor(&target, &pred_p);
            inner.record_wait_predecessor_dependencies(&target, &d_id, vec![pred_p.clone()]);
            if keep_live_successor_e {
                inner.record_wait_predecessor_dependencies(&target, &succ_e, vec![pred_p.clone()]);
            }
            // Withdraw D via Stop and simulate Stop commit failure via
            // `note_failed_boot_withdrawals_locked`.
            let idx = inner.find_session_index(&target).unwrap();
            let withdrawal = crate::prompt_queue::wait_delivery::Withdrawal::stop(&mut inner, idx)
                .expect("Stop withdraws boot-tracked D");
            withdrawal.note_failed_boot_withdrawals_locked(&mut inner);

            // D's own dependency on P MUST be gone; D's own withdrawal
            // obligation MUST remain active; P's failed mark MUST be pruned
            // iff no live successor E still depends on P!
            assert!(
                !inner.prompt_blocked_by_wait_withdrawal(&target, &d_id),
                "withdrawn D must not stay blocked by its own retired dependency on P"
            );
            assert!(
                inner.has_failed_wait_withdrawal_predecessor(&target, &d_id),
                "D's own unconfirmed withdrawal mark must remain active"
            );
            assert_eq!(
                inner.has_failed_wait_withdrawal_predecessor(&target, &pred_p),
                keep_live_successor_e,
                "P's failed mark must be preserved iff live successor E still depends on P"
            );
            if keep_live_successor_e {
                assert!(
                    inner.prompt_blocked_by_wait_withdrawal(&target, &succ_e),
                    "live successor E must remain blocked behind failed predecessor P"
                );
            }
        }

        // Retry tick must now confirm D's withdrawal and open `target`'s boot
        // barrier (instead of wedging in RejectedWaitPlacement forever).
        boot.state.provider_capacity_retry_tick(chrono::Utc::now());
        let poll = phase_sync::PollGuard::new();
        loop {
            let ready = {
                let inner = boot.state.inner.lock().unwrap();
                inner.boot_queue_predecessors_ready_for_session(&target)
            };
            if ready {
                break;
            }
            poll.wait("D's withdrawal retry settles and opens target boot barrier");
        }
        {
            let inner = boot.state.inner.lock().unwrap();
            assert!(!inner.has_failed_wait_withdrawal_predecessor(&target, &d_id));
            assert_eq!(
                inner.has_failed_wait_withdrawal_predecessor(&target, &pred_p),
                keep_live_successor_e,
                "settling D must never erase another successor E's failed predecessor barrier"
            );
        }
        boot.state.shutdown_persist_blocking();
    }
}

#[test]
fn boot_all_unread_identical_retry_after_mark_failure_reuses_proof_without_recommit_or_duplicate() {
    struct ClearHooks;
    impl Drop for ClearHooks {
        fn drop(&mut self) {
            AppState::set_test_boot_mailbox_recovery_fault_hook(None);
            AppState::set_test_wake_queue_commit_fault_hook(None);
            AppState::set_test_wake_queue_mark_fault_hook(None);
            AppState::set_test_boot_all_unread_row_proof_result_hook(None);
        }
    }
    let _clear_hooks = ClearHooks;

    // Ordinary mail A: own-row proof settles, `mark` fails once -> identical
    // retry must reuse the proven row with ZERO extra commits/fences, mark A,
    // release target, and deliver A once with no duplicates.
    {
        let label = "boot-all-unread-ordinary-proof-reuse";
        let (temp, project_root, target, _seeded_mb, _wait_id, _run_id) =
            seed_persisted_boot_wait(label, false, false, false);
        let state_path = temp.path().join("termal.sqlite");
        let (mailbox_id_a, message_id_a) = {
            let mut inner = load_state(&state_path).unwrap().expect("persisted state");
            inner.test_run_waits.clear();
            let sender = inner
                .create_session(
                    Agent::Claude,
                    Some("ReuseSender".to_owned()),
                    project_root.to_string_lossy().into_owned(),
                    None,
                    None,
                )
                .session
                .id;
            persist_state(&state_path, &inner).expect("persist ordinary proof reuse state");
            let boot_seed = boot_before_listen(temp.path());
            let mail_a = boot_seed
                .state
                .mailbox_store
                .append(&MailboxAppendInput {
                    sender_session_id: sender,
                    sender_name: "ReuseSender".to_owned(),
                    target_session_id: target.clone(),
                    target_name: "Target".to_owned(),
                    body: "Ordinary mail A for identical retry proof reuse".to_owned(),
                    idempotency_key: format!("{label}-mail-a"),
                    topic: Some("Topic Reuse A".to_owned()),
                    state_stamp: None,
                })
                .expect("append mail A");
            boot_seed.state.shutdown_persist_blocking();
            (mail_a.mailbox_id.clone(), mail_a.message_id.clone())
        };

        let boot = boot_before_listen(temp.path());
        let (target_runtime, target_prompts) = test_acp_runtime_handle(AcpAgent::Cursor, label);
        boot.state
            .install_test_acp_runtime_override(AcpAgent::Cursor, target_runtime);

        let (mark_failed_tx, mark_failed_rx) = mpsc::channel();
        let target_for_mark = target.clone();
        let mut failed_once = false;
        AppState::set_test_wake_queue_mark_fault_hook(Some(Box::new(move |sid, _mb, recovery| {
            if sid == target_for_mark
                && recovery == MailboxWakeupRecovery::AllUnreadAfterBoot
                && !failed_once
            {
                failed_once = true;
                let _ = mark_failed_tx.send(());
                Some(anyhow::anyhow!("injected single mark failure on A"))
            } else {
                None
            }
        })));

        boot.state
            .run_post_listen_boot()
            .expect("post-listen boot completes");
        phase_sync::receive(
            &mark_failed_rx,
            "ordinary mail A proved and hit single mark failure",
        );
        AppState::set_test_wake_queue_mark_fault_hook(None);

        let stamp_before = {
            let inner = boot.state.inner.lock().unwrap();
            assert!(!inner.boot_queue_predecessors_ready_for_session(&target));
            let idx = inner.find_session_index(&target).unwrap();
            assert_eq!(inner.sessions[idx].queued_prompts.len(), 1);
            crate::persist::PersistSessionWriteStamp::capture(&inner.sessions[idx])
        };

        let extra_commits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let extra_fences = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let extra_commits_hook = Arc::clone(&extra_commits);
        let target_for_commit = target.clone();
        AppState::set_test_wake_queue_commit_fault_hook(Some(Box::new(move |sid, recovery| {
            if sid == target_for_commit && recovery == MailboxWakeupRecovery::AllUnreadAfterBoot {
                extra_commits_hook.fetch_add(1, Ordering::SeqCst);
                Some(anyhow::anyhow!(
                    "unexpected extra commit on identical AllUnreadAfterBoot retry"
                ))
            } else {
                None
            }
        })));
        let extra_fences_hook = Arc::clone(&extra_fences);
        let target_for_fence = target.clone();
        AppState::set_test_boot_all_unread_row_proof_result_hook(Some(Arc::new(
            move |sid, _attempt_id, res| {
                if sid == target_for_fence {
                    extra_fences_hook.fetch_add(1, Ordering::SeqCst);
                }
                res
            },
        )));

        boot.state.provider_capacity_retry_tick(chrono::Utc::now());

        assert_eq!(
            extra_commits.load(Ordering::SeqCst),
            0,
            "identical ordinary carrier retry after mark failure must not re-commit"
        );
        assert_eq!(
            extra_fences.load(Ordering::SeqCst),
            0,
            "identical ordinary carrier retry after mark failure must not spawn another row fence"
        );
        {
            let inner = boot.state.inner.lock().unwrap();
            assert!(
                inner.boot_queue_predecessors_ready_for_session(&target),
                "identical retry after mark failure must reuse proof, mark A, and release target"
            );
            let idx = inner.find_session_index(&target).unwrap();
            let stamp_after =
                crate::persist::PersistSessionWriteStamp::capture(&inner.sessions[idx]);
            assert!(
                stamp_before.covers(&stamp_after),
                "identical ordinary carrier retry must not bump session mutation_stamp (before={}, after={})",
                stamp_before.mutation_stamp,
                stamp_after.mutation_stamp
            );
            assert_eq!(
                inner.sessions[idx].queued_prompts.len(),
                1,
                "identical retry must not duplicate queued mail A"
            );
        }
        let stored_a = boot
            .state
            .mailbox_store
            .read_message(&target, &message_id_a)
            .expect("read mail A after retry");
        assert!(
            matches!(
                stored_a.notification_state.as_str(),
                "recoveredWake" | "deliveredToIdleSession"
            ),
            "re-marked A must be recoveredWake/delivered, got {}",
            stored_a.notification_state
        );
        let started_a = boot
            .state
            .dispatch_next_queued_turn_with_prompt(&target, false)
            .expect("dispatch recovered mail A")
            .expect("mail A ready to dispatch");
        boot.state.deliver_queued_turn_dispatch(started_a);
        let AcpRuntimeCommand::Prompt(delivered_a) = phase_sync::receive(
            &target_prompts,
            "identical retry delivers mail A once after release",
        ) else {
            panic!("expected delivered mail A prompt");
        };
        assert!(delivered_a.prompt.contains(&mailbox_id_a));
        finish_active_session_turn(&boot.state, &target);
        assert!(target_prompts.try_recv().is_err());
        AppState::set_test_wake_queue_commit_fault_hook(None);
        AppState::set_test_boot_all_unread_row_proof_result_hook(None);
        boot.state.shutdown_persist_blocking();
    }
}

#[test]
fn boot_all_unread_live_coalesce_during_off_lock_mark_blocks_release_until_b_proved() {
    struct ClearHooks;
    impl Drop for ClearHooks {
        fn drop(&mut self) {
            AppState::set_test_boot_mailbox_recovery_fault_hook(None);
            AppState::set_test_wake_queue_commit_fault_hook(None);
            AppState::set_test_wake_queue_mark_fault_hook(None);
            AppState::set_test_boot_all_unread_row_proof_result_hook(None);
        }
    }
    let _clear_hooks = ClearHooks;

    // Part 1: Async own-row proof path (`settle_boot_all_unread_row_proof` +
    // Pass 2): pause during off-lock `mark` of A, corrupt target's row and
    // live-coalesce B into A's slot, then let `mark` of A succeed. Target MUST
    // NOT release, MUST NOT mark B `recoveredWake`, and MUST NOT dispatch until
    // target's row is repaired and B's own proof succeeds -> then B delivers once.
    {
        let label = "boot-all-unread-async-mark-race";
        let (temp, project_root, target, _seeded_mb, _wait_id, _run_id) =
            seed_persisted_boot_wait(label, false, false, false);
        let state_path = temp.path().join("termal.sqlite");
        let (sender, mailbox_id_a) = {
            let mut inner = load_state(&state_path).unwrap().expect("persisted state");
            inner.test_run_waits.clear();
            let idx = inner.find_session_index(&target).unwrap();
            let record = inner.session_mut_by_index(idx).unwrap();
            for msg_id in ["amr-body-0", "amr-body-1", "amr-body-2"] {
                push_message_on_record(
                    record,
                    Message::Text {
                        id: msg_id.to_owned(),
                        timestamp: stamp_now(),
                        author: Author::Assistant,
                        text: format!("retained {msg_id}"),
                        expanded_text: None,
                        source: None,
                        attachments: Vec::new(),
                    },
                );
            }
            let sender = inner
                .create_session(
                    Agent::Claude,
                    Some("AsyncMarkSender".to_owned()),
                    project_root.to_string_lossy().into_owned(),
                    None,
                    None,
                )
                .session
                .id;
            persist_state(&state_path, &inner).expect("persist async mark race state");
            let boot_seed = boot_before_listen(temp.path());
            let mail_a = boot_seed
                .state
                .mailbox_store
                .append(&MailboxAppendInput {
                    sender_session_id: sender.clone(),
                    sender_name: "AsyncMarkSender".to_owned(),
                    target_session_id: target.clone(),
                    target_name: "Target".to_owned(),
                    body: "Initial unread mail A for async mark race".to_owned(),
                    idempotency_key: format!("{label}-mail-a"),
                    topic: Some("Topic AsyncRace A".to_owned()),
                    state_stamp: None,
                })
                .expect("append mail A");
            boot_seed.state.shutdown_persist_blocking();
            (sender, mail_a.mailbox_id.clone())
        };

        let boot = boot_before_listen(temp.path());
        let (target_runtime, target_prompts) = test_acp_runtime_handle(AcpAgent::Cursor, label);
        boot.state
            .install_test_acp_runtime_override(AcpAgent::Cursor, target_runtime);

        let (mark_entered_tx, mark_entered_rx) = mpsc::channel();
        let (release_mark_tx, release_mark_rx) = mpsc::channel();
        let release_mark_rx = Arc::new(Mutex::new(release_mark_rx));
        let target_for_mark = target.clone();
        let boot_state = boot.state.clone();
        let boot_handle = std::thread::spawn(move || {
            let mut paused_once = false;
            AppState::set_test_wake_queue_mark_fault_hook(Some(Box::new(
                move |sid, _mb, recovery| {
                    if sid == target_for_mark
                        && recovery == MailboxWakeupRecovery::AllUnreadAfterBoot
                        && !paused_once
                    {
                        paused_once = true;
                        let _ = mark_entered_tx.send(());
                        let _ = release_mark_rx.lock().unwrap().recv();
                    }
                    None
                },
            )));
            let result = boot_state.run_post_listen_boot();
            AppState::set_test_wake_queue_mark_fault_hook(None);
            result
        });

        phase_sync::receive(
            &mark_entered_rx,
            "off-lock mark of A paused inside settle_boot_all_unread_row_proof",
        );

        // Corrupt target's row so B's subsequent write fails, then live-coalesce
        // B into A's queued slot while `mark` of A is paused!
        {
            let mut inner = boot.state.inner.lock().unwrap();
            let idx = inner.find_session_index(&target).unwrap();
            let record = inner.session_mut_by_index(idx).unwrap();
            record.session.messages.remove(0);
            push_message_on_record(
                record,
                Message::Text {
                    id: "amr-body-2".to_owned(),
                    timestamp: stamp_now(),
                    author: Author::You,
                    text: "conflicting amr-body-2 during paused mark".to_owned(),
                    expanded_text: None,
                    source: None,
                    attachments: Vec::new(),
                },
            );
        }
        let mail_b = boot
            .state
            .append_mailbox_message_and_notify(
                &sender,
                SendMailboxMessageRequest {
                    target_session_id: target.clone(),
                    message: "Live mail B coalesced during paused mark of A".to_owned(),
                    idempotency_key: format!("{label}-mail-b"),
                    topic: Some("Topic AsyncRace B".to_owned()),
                    state_stamp: None,
                    class: Some("routine".to_owned()),
                },
            )
            .expect("append and coalesce live mail B");
        assert_eq!(mail_b.mailbox_id, mailbox_id_a);
        assert!(mail_b.sequence >= 2);

        // Release `mark` of A and join `run_post_listen_boot()`.
        release_mark_tx.send(()).expect("release paused mark");
        boot_handle
            .join()
            .expect("boot thread joined")
            .expect("post-listen boot completes");

        // Target MUST stay held (A's proof no longer matches live carrier B),
        // B MUST NOT be marked recoveredWake, and ZERO prompts dispatched!
        {
            let inner = boot.state.inner.lock().unwrap();
            assert!(
                !inner.boot_queue_predecessors_ready_for_session(&target),
                "target must NOT release after A's mark when live B coalesced into A's slot"
            );
        }
        assert!(
            target_prompts.try_recv().is_err(),
            "zero prompts may dispatch while unproved B holds target"
        );
        let stored_b_before = boot
            .state
            .mailbox_store
            .read_message(&target, &mail_b.message_id)
            .expect("read mail B while B is unproved");
        assert_ne!(
            stored_b_before.notification_state, "recoveredWake",
            "live B must NOT be marked recoveredWake before B's own proof"
        );

        // Repair target's row and retry: B proves, marks recovered, and delivers once.
        {
            let mut inner = boot.state.inner.lock().unwrap();
            let idx = inner.find_session_index(&target).unwrap();
            let record = inner.session_mut_by_index(idx).unwrap();
            let last = record.session.messages.len() - 1;
            record.session.messages.remove(last);
            record.session.messages.insert(
                0,
                Message::Text {
                    id: "amr-body-0".to_owned(),
                    timestamp: stamp_now(),
                    author: Author::Assistant,
                    text: "retained amr-body-0".to_owned(),
                    expanded_text: None,
                    source: None,
                    attachments: Vec::new(),
                },
            );
            record.message_positions = build_message_positions(&record.session.messages);
        }
        boot.state.provider_capacity_retry_tick(chrono::Utc::now());
        let AcpRuntimeCommand::Prompt(delivered_b) = phase_sync::receive(
            &target_prompts,
            "repaired target proves B and delivers B once",
        ) else {
            panic!("expected delivered mail B prompt");
        };
        assert!(delivered_b.prompt.contains(&mail_b.mailbox_id));
        assert!(
            delivered_b
                .prompt
                .contains(&format!("#{}", mail_b.sequence))
        );
        finish_active_session_turn(&boot.state, &target);
        assert!(target_prompts.try_recv().is_err());
        let stored_b_after = boot
            .state
            .mailbox_store
            .read_message(&target, &mail_b.message_id)
            .expect("read mail B after B proof");
        assert!(
            matches!(
                stored_b_after.notification_state.as_str(),
                "recoveredWake" | "deliveredToIdleSession"
            ),
            "repaired B must be marked recoveredWake/delivered, got {}",
            stored_b_after.notification_state
        );
        boot.state.shutdown_persist_blocking();
    }

    // Part 2: Reuse/`Completed` path after off-lock `mark` in retry tick:
    // fail `mark` of A once so A is `already_proven`, then on retry let
    // off-lock `mark` of A run while live B coalesces into A's slot before
    // `Completed` returns to `retry_failed_boot_mailbox_recovery_tick`.
    // Target MUST stay held until B's own proof succeeds, then deliver B once!
    {
        let label = "boot-all-unread-reuse-completed-race";
        let (temp, project_root, target, _seeded_mb, _wait_id, _run_id) =
            seed_persisted_boot_wait(label, false, false, false);
        let state_path = temp.path().join("termal.sqlite");
        let (sender, mailbox_id_a) = {
            let mut inner = load_state(&state_path).unwrap().expect("persisted state");
            inner.test_run_waits.clear();
            let idx = inner.find_session_index(&target).unwrap();
            let record = inner.session_mut_by_index(idx).unwrap();
            for msg_id in ["rcr-body-0", "rcr-body-1", "rcr-body-2"] {
                push_message_on_record(
                    record,
                    Message::Text {
                        id: msg_id.to_owned(),
                        timestamp: stamp_now(),
                        author: Author::Assistant,
                        text: format!("retained {msg_id}"),
                        expanded_text: None,
                        source: None,
                        attachments: Vec::new(),
                    },
                );
            }
            let sender = inner
                .create_session(
                    Agent::Claude,
                    Some("ReuseCompletedSender".to_owned()),
                    project_root.to_string_lossy().into_owned(),
                    None,
                    None,
                )
                .session
                .id;
            persist_state(&state_path, &inner).expect("persist reuse completed race state");
            let boot_seed = boot_before_listen(temp.path());
            let mail_a = boot_seed
                .state
                .mailbox_store
                .append(&MailboxAppendInput {
                    sender_session_id: sender.clone(),
                    sender_name: "ReuseCompletedSender".to_owned(),
                    target_session_id: target.clone(),
                    target_name: "Target".to_owned(),
                    body: "Initial unread mail A for reuse completed race".to_owned(),
                    idempotency_key: format!("{label}-mail-a"),
                    topic: Some("Topic ReuseRace A".to_owned()),
                    state_stamp: None,
                })
                .expect("append mail A");
            boot_seed.state.shutdown_persist_blocking();
            (sender, mail_a.mailbox_id.clone())
        };

        let boot = boot_before_listen(temp.path());
        let (target_runtime, target_prompts) = test_acp_runtime_handle(AcpAgent::Cursor, label);
        boot.state
            .install_test_acp_runtime_override(AcpAgent::Cursor, target_runtime);

        let (mark_failed_tx, mark_failed_rx) = mpsc::channel();
        let target_for_mark = target.clone();
        let mut failed_once = false;
        AppState::set_test_wake_queue_mark_fault_hook(Some(Box::new(move |sid, _mb, recovery| {
            if sid == target_for_mark
                && recovery == MailboxWakeupRecovery::AllUnreadAfterBoot
                && !failed_once
            {
                failed_once = true;
                let _ = mark_failed_tx.send(());
                Some(anyhow::anyhow!("injected mark failure before reuse race"))
            } else {
                None
            }
        })));
        boot.state
            .run_post_listen_boot()
            .expect("post-listen boot completes");
        phase_sync::receive(&mark_failed_rx, "mail A proved and failed first mark");

        // On the reuse retry's off-lock `mark` of A, corrupt target's row and
        // live-coalesce B into A's slot, then let `mark` of A succeed!
        let mail_b_slot: Arc<Mutex<Option<(String, u64)>>> = Arc::new(Mutex::new(None));
        let mail_b_slot_hook = Arc::clone(&mail_b_slot);
        let state_for_hook = boot.state.clone();
        let sender_for_hook = sender.clone();
        let target_for_hook = target.clone();
        let label_for_hook = label.to_owned();
        let mut raced_once = false;
        AppState::set_test_wake_queue_mark_fault_hook(Some(Box::new(move |sid, _mb, recovery| {
            if sid == target_for_hook
                && recovery == MailboxWakeupRecovery::AllUnreadAfterBoot
                && !raced_once
            {
                raced_once = true;
                {
                    let mut inner = state_for_hook.inner.lock().unwrap();
                    let idx = inner.find_session_index(&target_for_hook).unwrap();
                    let record = inner.session_mut_by_index(idx).unwrap();
                    record.session.messages.remove(0);
                    push_message_on_record(
                        record,
                        Message::Text {
                            id: "rcr-body-2".to_owned(),
                            timestamp: stamp_now(),
                            author: Author::You,
                            text: "conflicting rcr-body-2 during reuse mark".to_owned(),
                            expanded_text: None,
                            source: None,
                            attachments: Vec::new(),
                        },
                    );
                }
                let mail_b = state_for_hook
                    .append_mailbox_message_and_notify(
                        &sender_for_hook,
                        SendMailboxMessageRequest {
                            target_session_id: target_for_hook.clone(),
                            message: "Live mail B coalesced during reuse mark of A".to_owned(),
                            idempotency_key: format!("{label_for_hook}-mail-b"),
                            topic: Some("Topic ReuseRace B".to_owned()),
                            state_stamp: None,
                            class: Some("routine".to_owned()),
                        },
                    )
                    .expect("append and coalesce live mail B during reuse mark");
                *mail_b_slot_hook.lock().unwrap() = Some((mail_b.message_id, mail_b.sequence));
            }
            None
        })));

        boot.state.provider_capacity_retry_tick(chrono::Utc::now());
        AppState::set_test_wake_queue_mark_fault_hook(None);

        let (mail_b_id, mail_b_seq) = mail_b_slot
            .lock()
            .unwrap()
            .clone()
            .expect("reuse mark hook ran and appended live B");
        assert!(mail_b_seq >= 2);
        {
            let inner = boot.state.inner.lock().unwrap();
            assert!(
                !inner.boot_queue_predecessors_ready_for_session(&target),
                "reuse Completed path must NOT release target when live B coalesced during off-lock mark"
            );
        }
        assert!(target_prompts.try_recv().is_err());
        let stored_b_before = boot
            .state
            .mailbox_store
            .read_message(&target, &mail_b_id)
            .expect("read mail B while unproved");
        assert_ne!(stored_b_before.notification_state, "recoveredWake");

        // Repair target's row and retry -> B proves and delivers once!
        {
            let mut inner = boot.state.inner.lock().unwrap();
            let idx = inner.find_session_index(&target).unwrap();
            let record = inner.session_mut_by_index(idx).unwrap();
            let last = record.session.messages.len() - 1;
            record.session.messages.remove(last);
            record.session.messages.insert(
                0,
                Message::Text {
                    id: "rcr-body-0".to_owned(),
                    timestamp: stamp_now(),
                    author: Author::Assistant,
                    text: "retained rcr-body-0".to_owned(),
                    expanded_text: None,
                    source: None,
                    attachments: Vec::new(),
                },
            );
            record.message_positions = build_message_positions(&record.session.messages);
        }
        boot.state.provider_capacity_retry_tick(chrono::Utc::now());
        let AcpRuntimeCommand::Prompt(delivered_b) = phase_sync::receive(
            &target_prompts,
            "repaired reuse target proves B and delivers B once",
        ) else {
            panic!("expected delivered mail B prompt");
        };
        assert!(delivered_b.prompt.contains(&mailbox_id_a));
        assert!(delivered_b.prompt.contains(&format!("#{mail_b_seq}")));
        finish_active_session_turn(&boot.state, &target);
        assert!(target_prompts.try_recv().is_err());
        boot.state.shutdown_persist_blocking();
    }
}

#[test]
fn boot_all_unread_non_codex_stored_typed_preserves_fifo_boundaries_without_widening_source() {
    let label = "boot-all-unread-non-codex-stored-typed";
    let (temp, project_root, target, _seeded_mb, _wait_id, _run_id) =
        seed_persisted_boot_wait(label, false, false, false);
    let state_path = temp.path().join("termal.sqlite");
    let (mailbox_id, msg_a_seq, msg_b_seq, msg_c_seq) = {
        let mut inner = load_state(&state_path).unwrap().expect("persisted state");
        inner.test_run_waits.clear();
        let sender = inner
            .create_session(
                Agent::Claude,
                Some("NonCodexTypedSender".to_owned()),
                project_root.to_string_lossy().into_owned(),
                None,
                None,
            )
            .session
            .id;
        persist_state(&state_path, &inner).expect("persist non-codex stored typed state");

        let boot_seed = boot_before_listen(temp.path());
        boot_seed
            .state
            .load_delegation_inventory_observed(|_| {})
            .expect("load inventory for typed test request");

        // 1. Ordinary unread mail A (seq 1)
        let mail_a = boot_seed
            .state
            .mailbox_store
            .append(&MailboxAppendInput {
                sender_session_id: sender.clone(),
                sender_name: "NonCodexTypedSender".to_owned(),
                target_session_id: target.clone(),
                target_name: "Target".to_owned(),
                body: "Ordinary mail A before stored typed B".to_owned(),
                idempotency_key: format!("{label}-mail-a"),
                topic: Some("Topic NonCodex A".to_owned()),
                state_stamp: None,
            })
            .expect("append ordinary mail A");

        // 2. Real stored typed test request B (seq 2) targeting non-Codex Cursor root!
        let typed_req =
            crate::tests::mailboxes::test_request::typed_request(MailboxTestMode::Focused);
        let typed_input = SendMailboxMessageRequest {
            target_session_id: target.clone(),
            message: "Stored typed test request B for non-Codex root".to_owned(),
            idempotency_key: format!("{label}-mail-b"),
            topic: Some("Topic NonCodex B".to_owned()),
            state_stamp: None,
            class: Some("routine".to_owned()),
        };
        let custody = boot_seed
            .state
            .prepare_mailbox_test_request(&sender, &typed_input.idempotency_key, Some(&typed_req))
            .expect("prepare typed test request custody")
            .expect("typed custody created");
        let mail_b = boot_seed
            .state
            .append_native_mailbox_message_with_test_custody(
                &sender,
                typed_input,
                NativeMailboxNamespace::Local,
                Some(custody),
            )
            .expect("append stored typed mail B");
        assert_eq!(mail_b.mailbox_id, mail_a.mailbox_id);
        assert_eq!(mail_b.sequence, mail_a.sequence + 1);

        // 3. Ordinary unread mail C (seq 3) after stored typed B
        let mail_c = boot_seed
            .state
            .mailbox_store
            .append(&MailboxAppendInput {
                sender_session_id: sender,
                sender_name: "NonCodexTypedSender".to_owned(),
                target_session_id: target.clone(),
                target_name: "Target".to_owned(),
                body: "Ordinary mail C after stored typed B".to_owned(),
                idempotency_key: format!("{label}-mail-c"),
                topic: Some("Topic NonCodex C".to_owned()),
                state_stamp: None,
            })
            .expect("append ordinary mail C");
        assert_eq!(mail_c.mailbox_id, mail_a.mailbox_id);
        assert_eq!(mail_c.sequence, mail_b.sequence + 1);

        boot_seed.state.shutdown_persist_blocking();
        // Reset target's persisted queue to empty so cold boot recovers all
        // three unread messages [A(1), B(2, stored typed), C(3)] via AllUnreadAfterBoot.
        {
            let mut inner = load_state(&state_path).unwrap().expect("persisted state");
            let idx = inner.find_session_index(&target).unwrap();
            let rec = inner.session_mut_by_index(idx).unwrap();
            rec.queued_prompts.clear();
            sync_pending_prompts(rec);
            persist_state(&state_path, &inner).expect("persist clean queue before cold boot");
        }
        (
            mail_a.mailbox_id.clone(),
            mail_a.sequence,
            mail_b.sequence,
            mail_c.sequence,
        )
    };

    // Cold boot with live persist writer on non-Codex Cursor root:
    let boot = boot_before_listen(temp.path());
    let (target_runtime, target_prompts) = test_acp_runtime_handle(AcpAgent::Cursor, label);
    boot.state
        .install_test_acp_runtime_override(AcpAgent::Cursor, target_runtime);
    boot.state
        .run_post_listen_boot()
        .expect("post-listen boot completes");

    // Recovery MUST complete cleanly (`boot_queue_predecessors_ready == true`)
    // with exact FIFO [A(1), B(2), C(3)] ALL as `QueuedPromptSource::Mailbox`
    // and ZERO `TypedMailbox` privilege widening!
    {
        let inner = boot.state.inner.lock().unwrap();
        assert!(
            inner.boot_queue_predecessors_ready_for_session(&target),
            "non-Codex boot recovery with ordinary A + stored typed B + ordinary C must complete cleanly"
        );
        let idx = inner.find_session_index(&target).unwrap();
        let record = &inner.sessions[idx];
        let queued_summary: Vec<(QueuedPromptSource, u64)> = record
            .queued_prompts
            .iter()
            .map(|q| {
                let seq = q
                    .pending_prompt
                    .source
                    .as_ref()
                    .and_then(|s| s.mailbox.as_ref())
                    .map(|m| m.sequence)
                    .unwrap_or(0);
                (q.source, seq)
            })
            .collect();
        assert_eq!(
            queued_summary,
            vec![
                (QueuedPromptSource::Mailbox, msg_a_seq),
                (QueuedPromptSource::Mailbox, msg_b_seq),
                (QueuedPromptSource::Mailbox, msg_c_seq),
            ],
            "recovered FIFO queue must be [A(Mailbox), B(Mailbox), C(Mailbox)] without overwriting A or widening B to TypedMailbox"
        );
    }

    // Re-running boot unread recovery MUST NOT duplicate A, B, or C!
    boot.state.reconcile_unread_mailbox_wakeups_after_boot();
    {
        let inner = boot.state.inner.lock().unwrap();
        let idx = inner.find_session_index(&target).unwrap();
        let queued_summary: Vec<(QueuedPromptSource, u64)> = inner.sessions[idx]
            .queued_prompts
            .iter()
            .map(|q| {
                let seq = q
                    .pending_prompt
                    .source
                    .as_ref()
                    .and_then(|s| s.mailbox.as_ref())
                    .map(|m| m.sequence)
                    .unwrap_or(0);
                (q.source, seq)
            })
            .collect();
        assert_eq!(
            queued_summary,
            vec![
                (QueuedPromptSource::Mailbox, msg_a_seq),
                (QueuedPromptSource::Mailbox, msg_b_seq),
                (QueuedPromptSource::Mailbox, msg_c_seq),
            ],
            "retrying AllUnreadAfterBoot on non-Codex root must not duplicate A, B, or C"
        );
    }

    // Resume delivers A (#1), then B (#2, exact stored typed boundary without
    // TypedMailbox privilege widening), then C (#3) in exact FIFO order once!
    let started_a = boot
        .state
        .dispatch_next_queued_turn_with_prompt(&target, false)
        .expect("dispatch recovered non-Codex mailbox FIFO")
        .expect("mail A ready to dispatch");
    boot.state.deliver_queued_turn_dispatch(started_a);
    let AcpRuntimeCommand::Prompt(turn_a) = phase_sync::receive(
        &target_prompts,
        "non-Codex root delivers ordinary mail A first in FIFO order",
    ) else {
        panic!("expected mail A turn");
    };
    assert!(turn_a.prompt.contains(&mailbox_id));
    assert!(
        turn_a.prompt.contains(&format!("#{msg_a_seq}")),
        "first turn must be ordinary A (#{msg_a_seq}), not overwritten by stored typed B; got: {}",
        turn_a.prompt
    );
    finish_active_session_turn(&boot.state, &target);
    let AcpRuntimeCommand::Prompt(turn_b) = phase_sync::receive(
        &target_prompts,
        "stored typed B delivers second as Mailbox without privilege widening",
    ) else {
        panic!("expected mail B turn");
    };
    assert!(turn_b.prompt.contains(&mailbox_id));
    assert!(
        turn_b.prompt.contains(&format!("#{msg_b_seq}")),
        "second turn must be B (#{msg_b_seq}); got: {}",
        turn_b.prompt
    );
    finish_active_session_turn(&boot.state, &target);
    let AcpRuntimeCommand::Prompt(turn_c) =
        phase_sync::receive(&target_prompts, "ordinary C delivers third after B")
    else {
        panic!("expected mail C turn");
    };
    assert!(turn_c.prompt.contains(&mailbox_id));
    assert!(
        turn_c.prompt.contains(&format!("#{msg_c_seq}")),
        "third turn must be C (#{msg_c_seq}); got: {}",
        turn_c.prompt
    );
    finish_active_session_turn(&boot.state, &target);
    assert!(target_prompts.try_recv().is_err());
    boot.state.shutdown_persist_blocking();
}
