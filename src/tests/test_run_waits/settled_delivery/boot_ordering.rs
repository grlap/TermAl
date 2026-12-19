//! Early-boot and post-boot settled-wait delivery ordering, boot readiness
//! gating, inventory fail-closed checks, reset-held interleavings, and
//! provider rejection requeue tests.
//!
//! Owns these tests only; shared fixtures live in `super` (`settled_delivery.rs`).

use super::*;

#[test]
fn early_boot_settled_wait_refresh_waits_for_boot_readiness_and_preceding_mail() {
    let (temp, _project_root, target, mailbox_id, wait_id, run_id) =
        seed_persisted_boot_wait("wait-boot-mail-order", true, false, false);
    let mailbox_id = mailbox_id.expect("unread mailbox created");

    let boot = boot_before_listen(temp.path());
    let (runtime, prompts) = test_acp_runtime_handle(AcpAgent::Cursor, "wait-boot-mail");
    boot.state
        .install_test_acp_runtime_override(AcpAgent::Cursor, runtime);

    // Deterministic early index scan + wait refresh before post-listen boot readiness.
    boot.state
        .refresh_test_runs_with(&|_, _| false, &|inner, event| {
            boot.state.publish_delta_locked(inner, event.clone())
        });
    let _ = boot.state.refresh_test_run_waits();

    let (boot_ready, deferred_refresh, waits_empty, status, queued_len) = {
        let inner = boot.state.inner.lock().unwrap();
        let record = &inner.sessions[inner.find_session_index(&target).unwrap()];
        (
            inner.boot_queue_predecessors_ready,
            inner.wait_rows.deferred_test_refresh,
            inner.test_run_waits.is_empty(),
            record.session.status,
            record.queued_prompts.len(),
        )
    };
    assert!(!boot_ready);
    assert!(deferred_refresh);
    assert!(!waits_empty);
    assert_eq!(status, SessionStatus::Idle);
    assert_eq!(queued_len, 0);
    assert!(
        prompts.try_recv().is_err(),
        "provider must receive nothing before post-listen boot readiness"
    );

    // Completing post-listen boot materializes the owed unread mailbox wake,
    // replays the deferred test-run wait behind it, settles its durability hold,
    // drains the mailbox wake first, and then opens the wait resume once.
    boot.state
        .run_post_listen_boot()
        .expect("post-listen boot completes");

    let AcpRuntimeCommand::Prompt(mail_turn) =
        phase_sync::receive(&prompts, "owed unread mailbox predecessor runs first")
    else {
        panic!("expected mailbox turn first");
    };
    assert!(mail_turn.prompt.contains(&mailbox_id));
    let wait_prompt_id = {
        let inner = boot.state.inner.lock().unwrap();
        let record = &inner.sessions[inner.find_session_index(&target).unwrap()];
        assert_eq!(record.session.status, SessionStatus::Active);
        assert_eq!(record.queued_prompts.len(), 1);
        assert!(
            record.queued_prompts[0]
                .pending_prompt
                .text
                .contains(&wait_id)
        );
        record.queued_prompts[0].pending_prompt.id.clone()
    };

    finish_active_session_turn(&boot.state, &target);

    let AcpRuntimeCommand::Prompt(wait_turn) = phase_sync::receive(
        &prompts,
        "settled wait resume starts at the first eligible FIFO-head boundary without another wake",
    ) else {
        panic!("expected wait resume turn second");
    };
    assert!(wait_turn.prompt.contains(&wait_id));
    assert!(wait_turn.prompt.contains(&run_id));
    let started_message_id = {
        let inner = boot.state.inner.lock().unwrap();
        let record = &inner.sessions[inner.find_session_index(&target).unwrap()];
        assert_eq!(record.session.status, SessionStatus::Active);
        assert!(record.queued_prompts.is_empty());
        record
            .session
            .messages
            .last()
            .map(|message| message.id().to_owned())
    };
    assert_eq!(
        started_message_id.as_deref(),
        Some(wait_prompt_id.as_str()),
        "the started turn must carry the exact queued wait prompt identity"
    );

    finish_active_session_turn(&boot.state, &target);
    boot.state.dispatch_orphaned_workflow_prompts();
    let _ = boot.state.refresh_test_run_waits();
    assert!(
        prompts.try_recv().is_err(),
        "repeated release must not start a duplicate turn"
    );
}

#[test]
fn early_boot_settled_wait_controls_no_predecessor_pause_and_user_barrier() {
    // Control 1: no predecessor -> held before boot readiness, starts once after post-listen boot.
    {
        let (temp, _project_root, target, mailbox_id, wait_id, run_id) =
            seed_persisted_boot_wait("wait-boot-no-predecessor", false, false, false);
        assert!(mailbox_id.is_none());
        let boot = boot_before_listen(temp.path());
        let (runtime, prompts) = test_acp_runtime_handle(AcpAgent::Cursor, "wait-boot-direct");
        boot.state
            .install_test_acp_runtime_override(AcpAgent::Cursor, runtime);

        boot.state
            .refresh_test_runs_with(&|_, _| false, &|inner, event| {
                boot.state.publish_delta_locked(inner, event.clone())
            });
        let _ = boot.state.refresh_test_run_waits();
        let (boot_ready, deferred_refresh, waits_empty, status, queued_len) = {
            let inner = boot.state.inner.lock().unwrap();
            let record = &inner.sessions[inner.find_session_index(&target).unwrap()];
            (
                inner.boot_queue_predecessors_ready,
                inner.wait_rows.deferred_test_refresh,
                inner.test_run_waits.is_empty(),
                record.session.status,
                record.queued_prompts.len(),
            )
        };
        assert!(!boot_ready);
        assert!(deferred_refresh);
        assert!(!waits_empty);
        assert_eq!(status, SessionStatus::Idle);
        assert_eq!(queued_len, 0);
        // Blocked boot readiness prevents every ordinary drain until post-listen boot finishes.
        boot.state.dispatch_orphaned_workflow_prompts();
        assert!(
            boot.state
                .dispatch_next_queued_turn(&target, false)
                .expect("blocked-boot dispatch check")
                .is_none(),
            "ordinary drain must not promote before boot readiness"
        );
        assert!(
            prompts.try_recv().is_err(),
            "no provider send before boot readiness even without predecessors"
        );

        boot.state
            .run_post_listen_boot()
            .expect("post-listen boot completes");
        let AcpRuntimeCommand::Prompt(wait_turn) = phase_sync::receive(
            &prompts,
            "wait resume starts once after boot readiness without unrelated wake",
        ) else {
            panic!("expected wait resume turn");
        };
        assert!(wait_turn.prompt.contains(&wait_id));
        assert!(wait_turn.prompt.contains(&run_id));
        let started_message = {
            let inner = boot.state.inner.lock().unwrap();
            inner.sessions[inner.find_session_index(&target).unwrap()]
                .session
                .messages
                .last()
                .cloned()
        };
        assert!(started_message.is_some());
        finish_active_session_turn(&boot.state, &target);
        boot.state.dispatch_orphaned_workflow_prompts();
        assert!(prompts.try_recv().is_err());
    }

    // Control 2: paused (Stop latch) prevents dispatch before and after post-listen boot,
    // preserves the original queued result, and explicit Resume starts it once.
    {
        struct FenceHookCleanup;
        impl Drop for FenceHookCleanup {
            fn drop(&mut self) {
                TEST_QUEUED_PROMPT_FENCE_CLOCK.with(|slot| *slot.borrow_mut() = None);
                TEST_QUEUED_PROMPT_SETTLEMENT.with(|slot| *slot.borrow_mut() = None);
            }
        }
        let _cleanup = FenceHookCleanup;
        let (temp, _project_root, target, _mailbox_id, wait_id, run_id) =
            seed_persisted_boot_wait("wait-boot-paused", false, true, false);
        let boot = boot_before_listen(temp.path());
        let (runtime, prompts) = test_acp_runtime_handle(AcpAgent::Cursor, "wait-boot-paused");
        boot.state
            .install_test_acp_runtime_override(AcpAgent::Cursor, runtime);

        boot.state
            .refresh_test_runs_with(&|_, _| false, &|inner, event| {
                boot.state.publish_delta_locked(inner, event.clone())
            });
        let _ = boot.state.refresh_test_run_waits();
        TEST_QUEUED_PROMPT_FENCE_CLOCK.with(|slot| {
            *slot.borrow_mut() = Some(EngramBudgetClock::scripted());
        });
        let wait_released = super::run_wait_evidence::observe_release();
        boot.state
            .run_post_listen_boot()
            .expect("post-listen boot completes");
        phase_sync::receive(&wait_released, "paused wait durability fence settles");

        assert!(
            prompts.try_recv().is_err(),
            "paused session must never auto-dispatch a settled wait resume"
        );
        let preserved_prompt_id = {
            let inner = boot.state.inner.lock().unwrap();
            let record = &inner.sessions[inner.find_session_index(&target).unwrap()];
            assert_eq!(record.session.status, SessionStatus::Idle);
            assert_eq!(record.queued_prompts.len(), 1);
            assert!(
                record.queued_prompts[0]
                    .pending_prompt
                    .text
                    .contains(&wait_id)
            );
            record.queued_prompts[0].pending_prompt.id.clone()
        };
        boot.state
            .resume_session_queue(&target)
            .expect("explicit Resume lifts pause and dispatches preserved wait resume");
        let AcpRuntimeCommand::Prompt(wait_turn) = phase_sync::receive(
            &prompts,
            "explicit Resume starts preserved wait resume once",
        ) else {
            panic!("expected wait resume after explicit Resume");
        };
        assert!(wait_turn.prompt.contains(&wait_id));
        assert!(wait_turn.prompt.contains(&run_id));
        let last_user_message_id = {
            let inner = boot.state.inner.lock().unwrap();
            let record = &inner.sessions[inner.find_session_index(&target).unwrap()];
            assert_eq!(record.session.status, SessionStatus::Active);
            assert!(record.queued_prompts.is_empty());
            record
                .session
                .messages
                .last()
                .map(|message| message.id().to_owned())
        };
        assert_eq!(
            last_user_message_id.as_deref(),
            Some(preserved_prompt_id.as_str())
        );
        finish_active_session_turn(&boot.state, &target);
        assert!(prompts.try_recv().is_err());
    }

    // Control 3: protected User predecessor prevents unauthorized dispatch before and after boot.
    {
        let (temp, _project_root, target, _mailbox_id, wait_id, _run_id) =
            seed_persisted_boot_wait("wait-boot-user-barrier", false, false, true);
        let boot = boot_before_listen(temp.path());
        let (runtime, prompts) = test_acp_runtime_handle(AcpAgent::Cursor, "wait-boot-user");
        boot.state
            .install_test_acp_runtime_override(AcpAgent::Cursor, runtime);

        boot.state
            .refresh_test_runs_with(&|_, _| false, &|inner, event| {
                boot.state.publish_delta_locked(inner, event.clone())
            });
        let _ = boot.state.refresh_test_run_waits();
        boot.state
            .run_post_listen_boot()
            .expect("post-listen boot completes");

        assert!(
            prompts.try_recv().is_err(),
            "protected User predecessor must prevent orphaned workflow dispatch"
        );
        let inner = boot.state.inner.lock().unwrap();
        let record = &inner.sessions[inner.find_session_index(&target).unwrap()];
        assert_eq!(record.session.status, SessionStatus::Idle);
        assert_eq!(record.queued_prompts.len(), 2);
        assert_eq!(record.queued_prompts[0].source, QueuedPromptSource::User);
        assert!(
            record.queued_prompts[1]
                .pending_prompt
                .text
                .contains(&wait_id)
        );
    }
}

#[test]
fn live_settled_wait_provider_refusal_is_not_a_start() {
    // Provider refusal on a settled wait's write-ahead handoff is not an
    // accepted turn start (direct and intervening-mail starts are covered at
    // the wire level by `settled_wait_acp_session_prompt_starts_once_directly_after_mail_and_not_on_repeat_release`).
    struct FenceHookCleanup;
    impl Drop for FenceHookCleanup {
        fn drop(&mut self) {
            TEST_QUEUED_PROMPT_FENCE_CLOCK.with(|slot| *slot.borrow_mut() = None);
            TEST_QUEUED_PROMPT_SETTLEMENT.with(|slot| *slot.borrow_mut() = None);
        }
    }
    let _cleanup = FenceHookCleanup;
    let temp = TestTempRoot::create("live-provider-refusal");
    let project_root = temp.path().join("repo");
    fs::create_dir_all(&project_root).expect("create project root");
    materialize_wait_fixture_git_repo(&project_root);
    let run_id = "test-live-refusal";
    write_settled_run(&project_root, run_id);

    let boot = boot_before_listen(temp.path());
    boot.state
        .run_post_listen_boot()
        .expect("post-listen boot completes");
    let project_id = create_test_project(&boot.state, &project_root, "Waits");
    let target =
        create_test_project_session(&boot.state, Agent::Cursor, &project_id, &project_root);
    boot.state
        .refresh_test_runs_with(&|_, _| false, &|inner, event| {
            boot.state.publish_delta_locked(inner, event.clone())
        });

    let (runtime, prompts) = test_acp_runtime_handle(AcpAgent::Cursor, "live-refusal");
    drop(prompts); // Close runtime channel so provider handoff synchronously refuses.
    {
        let mut inner = boot.state.inner.lock().unwrap();
        let index = inner.find_session_index(&target).unwrap();
        let record = inner.session_mut_by_index(index).unwrap();
        record.runtime = SessionRuntime::Acp(runtime);
        record.session.status = SessionStatus::Idle;
        boot.state.commit_locked(&mut inner).unwrap();
    }

    let mut events = boot.state.subscribe_events();
    let (refusal_tx, refusal_rx) = mpsc::channel();
    let state_for_events = boot.state.clone();
    let target_for_events = target.clone();
    let event_watcher = std::thread::spawn(move || {
        while events.blocking_recv().is_ok() {
            let is_error = {
                let inner = state_for_events.inner.lock().unwrap();
                inner
                    .find_session_index(&target_for_events)
                    .is_some_and(|idx| inner.sessions[idx].session.status == SessionStatus::Error)
            };
            if is_error {
                let _ = refusal_tx.send(());
                break;
            }
        }
    });
    TEST_QUEUED_PROMPT_FENCE_CLOCK.with(|slot| {
        *slot.borrow_mut() = Some(EngramBudgetClock::scripted());
    });
    let wait_released = super::run_wait_evidence::observe_release();
    let response = boot
        .state
        .create_test_run_wait_with(
            &target,
            serde_json::from_value(json!({ "runIds": [run_id], "mode": "all" })).unwrap(),
            &|| {},
        )
        .expect("register wait");
    assert!(response.resume_prompt_queued);
    assert!(response.resume_dispatch_requested);
    phase_sync::receive(&wait_released, "refusal wait durability fence settles");
    phase_sync::receive(
        &refusal_rx,
        "provider refusal publishes TestRunWaitResumeDispatchFailed after write-ahead fence",
    );
    let _ = event_watcher.join();
    let status = {
        let inner = boot.state.inner.lock().unwrap();
        inner.sessions[inner.find_session_index(&target).unwrap()]
            .session
            .status
    };
    assert_eq!(
        status,
        SessionStatus::Error,
        "provider refusal must fail the delivery into Error rather than leaving an Active turn"
    );
    boot.state.shutdown_persist_blocking();
}

#[test]
fn post_boot_settled_wait_behind_dormant_recovered_mailbox_starts_mailbox_then_wait_without_unrelated_wake()
 {
    let (temp, _project_root, target, mailbox_id, wait_id, run_id) =
        seed_persisted_boot_wait("wait-post-boot-dormant-mail", true, false, false);
    let mailbox_id = mailbox_id.expect("unread mailbox created");

    let boot = boot_before_listen(temp.path());
    let (runtime, prompts) = test_acp_runtime_handle(AcpAgent::Cursor, "wait-dormant-mail");
    boot.state
        .install_test_acp_runtime_override(AcpAgent::Cursor, runtime);

    // Post-listen boot completes BEFORE the test-run index scans the settled run.
    // Unread mailbox recovery leaves a dormant leading mailbox wake on the idle session.
    boot.state
        .run_post_listen_boot()
        .expect("post-listen boot completes");
    {
        let inner = boot.state.inner.lock().unwrap();
        assert!(inner.boot_queue_predecessors_ready);
        assert_eq!(inner.test_run_waits.len(), 1);
        let record = &inner.sessions[inner.find_session_index(&target).unwrap()];
        assert_eq!(record.session.status, SessionStatus::Idle);
        assert_eq!(record.queued_prompts.len(), 1);
        assert_eq!(record.queued_prompts[0].source, QueuedPromptSource::Mailbox);
    }
    assert!(
        prompts.try_recv().is_err(),
        "standalone recovered mailbox wake remains dormant until workflow activation"
    );

    // Now the settled test run is scanned and its wait refreshes after boot.
    // Mailbox priority is preserved (Turn 1 = mailbox wake), and Turn 1 completion
    // immediately delivers the settled wait resume (Turn 2) with no unrelated wake.
    boot.state
        .refresh_test_runs_with(&|_, _| false, &|inner, event| {
            boot.state.publish_delta_locked(inner, event.clone())
        });
    let _ = boot.state.refresh_test_run_waits();

    let AcpRuntimeCommand::Prompt(mail_turn) = phase_sync::receive(
        &prompts,
        "settling a wait behind a dormant mailbox wake must activate the leading mailbox wake without an unrelated wake",
    ) else {
        panic!("expected leading mailbox turn first");
    };
    assert!(mail_turn.prompt.contains(&mailbox_id));
    let wait_prompt_id = {
        let inner = boot.state.inner.lock().unwrap();
        assert!(inner.test_run_waits.is_empty());
        let record = &inner.sessions[inner.find_session_index(&target).unwrap()];
        assert_eq!(record.session.status, SessionStatus::Active);
        assert_eq!(record.queued_prompts.len(), 1);
        assert_eq!(
            record.queued_prompts[0].source,
            QueuedPromptSource::Orchestrator
        );
        assert!(
            record.queued_prompts[0]
                .pending_prompt
                .text
                .contains(&wait_id)
        );
        assert!(
            record.queued_prompts[0]
                .pending_prompt
                .text
                .contains(&run_id)
        );
        record.queued_prompts[0].pending_prompt.id.clone()
    };

    finish_active_session_turn(&boot.state, &target);

    let AcpRuntimeCommand::Prompt(wait_turn) = phase_sync::receive(
        &prompts,
        "settled wait resume starts once at the first eligible FIFO-head boundary after mailbox turn finishes",
    ) else {
        panic!("expected wait resume turn second");
    };
    assert!(wait_turn.prompt.contains(&wait_id));
    assert!(wait_turn.prompt.contains(&run_id));
    let started_message_id = {
        let inner = boot.state.inner.lock().unwrap();
        let record = &inner.sessions[inner.find_session_index(&target).unwrap()];
        assert_eq!(record.session.status, SessionStatus::Active);
        assert!(record.queued_prompts.is_empty());
        record
            .session
            .messages
            .last()
            .map(|message| message.id().to_owned())
    };
    assert_eq!(started_message_id.as_deref(), Some(wait_prompt_id.as_str()));

    finish_active_session_turn(&boot.state, &target);
    boot.state.dispatch_orphaned_workflow_prompts();
    let _ = boot.state.refresh_test_run_waits();
    assert!(
        prompts.try_recv().is_err(),
        "repeated release must not duplicate the delivered wait milestone"
    );
}

#[test]
fn durability_ack_on_both_sides_of_boot_predecessor_recovery_respects_boot_readiness() {
    struct FenceHookCleanup;
    impl Drop for FenceHookCleanup {
        fn drop(&mut self) {
            TEST_QUEUED_PROMPT_FENCE_CLOCK.with(|slot| *slot.borrow_mut() = None);
            TEST_QUEUED_PROMPT_SETTLEMENT.with(|slot| *slot.borrow_mut() = None);
        }
    }
    let _fence_cleanup = FenceHookCleanup;

    // Side A: durability ACK settles BEFORE boot_queue_predecessors_ready becomes true.
    // It must mark the hold acknowledged without dispatching early ahead of unread mail;
    // post-listen boot then runs unread mail first, followed by the acknowledged entry and wait resume.
    {
        let (temp, _project_root, target, mailbox_id, wait_id, run_id) =
            seed_persisted_boot_wait("wait-ack-before-boot-ready", true, false, false);
        let mailbox_id = mailbox_id.expect("unread mailbox created");

        let boot = boot_before_listen(temp.path());
        let (runtime, prompts) = test_acp_runtime_handle(AcpAgent::Cursor, "wait-ack-before");
        boot.state
            .install_test_acp_runtime_override(AcpAgent::Cursor, runtime);

        let held_id = {
            let mut inner = boot.state.inner.lock().unwrap();
            let index = inner.find_session_index(&target).unwrap();
            let prompt_id = inner.next_message_id();
            let record = inner.session_mut_by_index(index).unwrap();
            queue_durable_orchestrator_prompt_on_record(
                record,
                PendingPrompt {
                    id: prompt_id.clone(),
                    timestamp: stamp_now(),
                    text: "Held orchestrator prompt before boot readiness".to_owned(),
                    expanded_text: None,
                    source: None,
                    attachments: Vec::new(),
                    engram_interrupted: false,
                    is_engram_retained: false,
                },
                Vec::new(),
            );
            boot.state.commit_locked(&mut inner).unwrap();
            prompt_id
        };

        let (released_tx, released_rx) = mpsc::channel();
        TEST_QUEUED_PROMPT_FENCE_CLOCK.with(|slot| {
            *slot.borrow_mut() = Some(EngramBudgetClock::scripted());
        });
        TEST_QUEUED_PROMPT_SETTLEMENT.with(|slot| {
            *slot.borrow_mut() = Some(Arc::new(move |phase| {
                if phase == "released" {
                    let _ = released_tx.send(());
                }
            }));
        });
        assert!(
            boot.state
                .request_queued_prompt_durability(&target, &held_id)
        );
        phase_sync::receive(&released_rx, "durability ACK settles before boot readiness");

        let (boot_ready, status, acknowledged, queued_len) = {
            let inner = boot.state.inner.lock().unwrap();
            let record = &inner.sessions[inner.find_session_index(&target).unwrap()];
            (
                inner.boot_queue_predecessors_ready,
                record.session.status,
                record
                    .queued_prompt_durability_holds
                    .get(&held_id)
                    .is_some_and(|hold| hold.acknowledged),
                record.queued_prompts.len(),
            )
        };
        assert!(!boot_ready);
        assert!(acknowledged);
        assert_eq!(
            status,
            SessionStatus::Idle,
            "durability ACK before boot readiness must not start a turn"
        );
        assert_eq!(queued_len, 1);
        assert!(prompts.try_recv().is_err());

        // Early settled wait refresh queues behind the held prompt without dispatching.
        boot.state
            .refresh_test_runs_with(&|_, _| false, &|inner, event| {
                boot.state.publish_delta_locked(inner, event.clone())
            });
        let _ = boot.state.refresh_test_run_waits();
        assert!(prompts.try_recv().is_err());

        // Post-listen boot recovers unread mail ahead of both and drains in FIFO order.
        boot.state
            .run_post_listen_boot()
            .expect("post-listen boot completes");

        let AcpRuntimeCommand::Prompt(turn_1) =
            phase_sync::receive(&prompts, "unread mailbox wake runs first after boot")
        else {
            panic!("expected mailbox turn");
        };
        assert!(turn_1.prompt.contains(&mailbox_id));

        finish_active_session_turn(&boot.state, &target);
        let AcpRuntimeCommand::Prompt(turn_2) =
            phase_sync::receive(&prompts, "acknowledged held prompt runs second")
        else {
            panic!("expected acknowledged held prompt");
        };
        assert!(
            turn_2
                .prompt
                .contains("Held orchestrator prompt before boot readiness")
        );

        finish_active_session_turn(&boot.state, &target);
        let AcpRuntimeCommand::Prompt(turn_3) = phase_sync::receive(
            &prompts,
            "settled wait resume runs third without unrelated wake",
        ) else {
            panic!("expected wait resume third");
        };
        assert!(turn_3.prompt.contains(&wait_id));
        assert!(turn_3.prompt.contains(&run_id));

        finish_active_session_turn(&boot.state, &target);
        assert!(prompts.try_recv().is_err());
    }

    // Side B: durability ACK settles AFTER boot_queue_predecessors_ready becomes true
    // and after dispatch_orphaned_workflow_prompts ran while the head was still held.
    {
        let (temp, _project_root, target, mailbox_id, wait_id, run_id) =
            seed_persisted_boot_wait("wait-ack-after-boot-ready", false, false, false);
        assert!(mailbox_id.is_none());

        let mut boot = boot_before_listen(temp.path());
        let (persist_tx, persist_rx) = mpsc::channel::<PersistRequest>();
        let real_persist_tx = std::mem::replace(&mut boot.state.persist_tx, persist_tx);
        let (runtime, prompts) = test_acp_runtime_handle(AcpAgent::Cursor, "wait-ack-after");
        boot.state
            .install_test_acp_runtime_override(AcpAgent::Cursor, runtime);

        let held_id = {
            let mut inner = boot.state.inner.lock().unwrap();
            let index = inner.find_session_index(&target).unwrap();
            let prompt_id = inner.next_message_id();
            let record = inner.session_mut_by_index(index).unwrap();
            queue_durable_orchestrator_prompt_on_record(
                record,
                PendingPrompt {
                    id: prompt_id.clone(),
                    timestamp: stamp_now(),
                    text: "Held orchestrator prompt settled after boot readiness".to_owned(),
                    expanded_text: None,
                    source: None,
                    attachments: Vec::new(),
                    engram_interrupted: false,
                    is_engram_retained: false,
                },
                Vec::new(),
            );
            boot.state.commit_locked(&mut inner).unwrap();
            prompt_id
        };

        let (released_tx, released_rx) = mpsc::channel();
        TEST_QUEUED_PROMPT_FENCE_CLOCK.with(|slot| {
            *slot.borrow_mut() = Some(EngramBudgetClock::scripted());
        });
        TEST_QUEUED_PROMPT_SETTLEMENT.with(|slot| {
            *slot.borrow_mut() = Some(Arc::new(move |phase| {
                if phase == "released" {
                    let _ = released_tx.send(());
                }
            }));
        });
        assert!(
            boot.state
                .request_queued_prompt_durability(&target, &held_id)
        );
        let fence = loop {
            match phase_sync::receive(&persist_rx, "intercept durability fence before boot") {
                PersistRequest::Fence(fence) => break fence,
                other => {
                    let _ = real_persist_tx.send(other);
                }
            }
        };

        // Restore real persist channel for post-listen boot and settled wait enqueue while
        // keeping the exact durability fence held until after boot finishes.
        boot.state.persist_tx = real_persist_tx;
        boot.state
            .refresh_test_runs_with(&|_, _| false, &|inner, event| {
                boot.state.publish_delta_locked(inner, event.clone())
            });
        let _ = boot.state.refresh_test_run_waits();
        boot.state
            .run_post_listen_boot()
            .expect("post-listen boot completes");

        // Post-listen boot finished, but the held head blocks dispatch until its exact ACK.
        assert!(prompts.try_recv().is_err());
        {
            let inner = boot.state.inner.lock().unwrap();
            assert!(inner.boot_queue_predecessors_ready);
            let record = &inner.sessions[inner.find_session_index(&target).unwrap()];
            assert_eq!(record.session.status, SessionStatus::Idle);
            assert_eq!(record.queued_prompts.len(), 2);
            assert_eq!(record.queued_prompts[0].pending_prompt.id, held_id);
        }

        // Now deliver the durability ACK AFTER boot readiness: head starts once immediately,
        // and its completion starts the settled wait resume once without any unrelated wake.
        fence.finish(Ok(()));
        phase_sync::receive(&released_rx, "durability ACK settles after boot readiness");

        let AcpRuntimeCommand::Prompt(turn_1) = phase_sync::receive(
            &prompts,
            "post-boot durability ACK starts the held head immediately",
        ) else {
            panic!("expected held head turn");
        };
        assert!(
            turn_1
                .prompt
                .contains("Held orchestrator prompt settled after boot readiness")
        );

        finish_active_session_turn(&boot.state, &target);
        let AcpRuntimeCommand::Prompt(turn_2) = phase_sync::receive(
            &prompts,
            "settled wait resume runs immediately after held head completes",
        ) else {
            panic!("expected settled wait resume turn");
        };
        assert!(turn_2.prompt.contains(&wait_id));
        assert!(turn_2.prompt.contains(&run_id));

        finish_active_session_turn(&boot.state, &target);
        assert!(prompts.try_recv().is_err());
    }
}

#[test]
fn attached_live_runtime_human_turn_finishing_before_boot_readiness_drains_settled_wait_after_boot()
{
    for (label, with_unread_mail, pause_before_boot) in [
        ("live-rt-boot-with-mail", true, false),
        ("live-rt-boot-no-mail", false, false),
        ("live-rt-boot-paused", false, true),
    ] {
        let (temp, _project_root, target, mailbox_id, wait_id, run_id) =
            seed_persisted_boot_wait(label, with_unread_mail, false, false);
        let boot = boot_before_listen(temp.path());
        let (runtime, prompts) = test_acp_runtime_handle(AcpAgent::Cursor, label);
        boot.state
            .install_test_acp_runtime_override(AcpAgent::Cursor, runtime);

        // Inventory loads (HTTP guard opens), while boot_queue_predecessors_ready is still false.
        boot.state
            .load_delegation_inventory_after_listen()
            .expect("inventory loads");
        let dispatch = match boot
            .state
            .dispatch_human_turn(&target, human_send_request("Boot window Human prompt"))
            .expect("human turn starts on idle root")
        {
            DispatchTurnResult::Dispatched(d) | DispatchTurnResult::DispatchedAfterQueue(d) => d,
            DispatchTurnResult::Queued => panic!("empty queue should dispatch Human turn"),
        };
        assert!(matches!(
            deliver_turn_dispatch(&boot.state, dispatch),
            TurnDispatchDeliveryOutcome::Delivered
        ));
        let AcpRuntimeCommand::Prompt(human_turn) =
            phase_sync::receive(&prompts, "Human turn runs before boot readiness")
        else {
            panic!("expected Human prompt");
        };
        assert!(human_turn.prompt.contains("Boot window Human prompt"));

        // While the Human turn is Active before boot readiness, a persisted
        // workflow prompt is already queued in `record.queued_prompts`.
        let wait_prompt_id =
            seed_pre_boot_queued_workflow_prompt(&boot.state, &target, &wait_id, &run_id, false);
        {
            let inner = boot.state.inner.lock().unwrap();
            assert!(!inner.boot_queue_predecessors_ready);
            assert!(inner.test_run_waits.is_empty());
            let record = &inner.sessions[inner.find_session_index(&target).unwrap()];
            assert_eq!(record.session.status, SessionStatus::Active);
            assert_eq!(record.queued_prompts.len(), 1);
            assert!(
                record.queued_prompts[0]
                    .pending_prompt
                    .text
                    .contains(&wait_id)
            );
            assert_eq!(record.queued_prompts[0].pending_prompt.id, wait_prompt_id);
        }

        // Human turn finishes BEFORE boot_queue_predecessors_ready flips true.
        // The session becomes Idle with its live runtime still attached; the
        // ordinary drain is held by boot readiness and deferred for boot release.
        finish_active_session_turn(&boot.state, &target);
        let (status, runtime_attached, queued_len) = {
            let inner = boot.state.inner.lock().unwrap();
            let record = &inner.sessions[inner.find_session_index(&target).unwrap()];
            (
                record.session.status,
                !matches!(record.runtime, SessionRuntime::None),
                record.queued_prompts.len(),
            )
        };
        assert_eq!(status, SessionStatus::Idle);
        assert!(
            runtime_attached,
            "attached live runtime must still receive deferred boot activation"
        );
        assert_eq!(queued_len, 1);
        assert!(
            prompts.try_recv().is_err(),
            "settled wait must not dispatch before boot readiness"
        );

        if pause_before_boot {
            let mut inner = boot.state.inner.lock().unwrap();
            let index = inner.find_session_index(&target).unwrap();
            inner
                .session_mut_by_index(index)
                .unwrap()
                .set_auto_dispatch_blocked(true);
            boot.state.commit_locked(&mut inner).unwrap();
        }

        // Post-listen boot completes: materializes unread mail (if any), sets
        // boot_queue_predecessors_ready = true, and replays deferred activations.
        boot.state
            .run_post_listen_boot()
            .expect("post-listen boot completes");

        if pause_before_boot {
            assert!(
                prompts.try_recv().is_err(),
                "deferred boot wake must never bypass a Stop/pause latch"
            );
            let inner = boot.state.inner.lock().unwrap();
            let record = &inner.sessions[inner.find_session_index(&target).unwrap()];
            assert_eq!(record.session.status, SessionStatus::Idle);
            assert_eq!(record.queued_prompts.len(), 1);
            assert_eq!(record.queued_prompts[0].pending_prompt.id, wait_prompt_id);
            continue;
        }

        if let Some(mailbox_id) = mailbox_id {
            let AcpRuntimeCommand::Prompt(mail_turn) = phase_sync::receive(
                &prompts,
                "owed unread mailbox predecessor runs first on attached live runtime",
            ) else {
                panic!("expected mailbox turn first");
            };
            assert!(mail_turn.prompt.contains(&mailbox_id));
            finish_active_session_turn(&boot.state, &target);
        }

        let AcpRuntimeCommand::Prompt(wait_turn) = phase_sync::receive(
            &prompts,
            "settled wait resume starts once on attached live runtime without unrelated wake",
        ) else {
            panic!("expected wait resume turn");
        };
        assert!(wait_turn.prompt.contains(&wait_id));
        assert!(wait_turn.prompt.contains(&run_id));
        let started_message_id = {
            let inner = boot.state.inner.lock().unwrap();
            let record = &inner.sessions[inner.find_session_index(&target).unwrap()];
            assert_eq!(record.session.status, SessionStatus::Active);
            assert!(record.queued_prompts.is_empty());
            record
                .session
                .messages
                .last()
                .map(|message| message.id().to_owned())
        };
        assert_eq!(started_message_id.as_deref(), Some(wait_prompt_id.as_str()));

        finish_active_session_turn(&boot.state, &target);
        boot.state.dispatch_orphaned_workflow_prompts();
        let _ = boot.state.refresh_test_run_waits();
        assert!(prompts.try_recv().is_err());
    }
}

#[test]
fn send_behind_dormant_queue_head_during_boot_window_drains_after_boot_readiness() {
    // Subcase A: Human send behind a persisted dormant Mailbox head before boot readiness.
    {
        let temp = TestTempRoot::create("boot-window-human-behind-mail");
        let project_root = temp.path().join("repo");
        fs::create_dir_all(&project_root).expect("create project root");
        let state_path = temp.path().join("termal.sqlite");

        let (target, mailbox_id) = {
            let mut inner = StateInner::new();
            let target = inner
                .create_session(
                    Agent::Cursor,
                    Some("Target".to_owned()),
                    project_root.to_string_lossy().into_owned(),
                    None,
                    None,
                )
                .session
                .id;
            let sender = inner
                .create_session(
                    Agent::Cursor,
                    Some("Sender".to_owned()),
                    project_root.to_string_lossy().into_owned(),
                    None,
                    None,
                )
                .session
                .id;
            let store = MailboxStore::open(&resolve_coordination_persistence_path(&state_path))
                .expect("open mailbox store");
            let appended = store
                .append(&MailboxAppendInput {
                    sender_session_id: sender.clone(),
                    sender_name: "Sender".to_owned(),
                    target_session_id: target.clone(),
                    target_name: "Target".to_owned(),
                    body: "Dormant mailbox head".to_owned(),
                    idempotency_key: "dormant-mail-head".to_owned(),
                    topic: Some("Dormant".to_owned()),
                    state_stamp: None,
                })
                .expect("append mailbox");
            let index = inner.find_session_index(&target).unwrap();
            let record = inner.session_mut_by_index(index).unwrap();
            record.queued_prompts.push_back(QueuedPromptRecord {
                engram_ordinary_handoff: false,
                engram_waiting: false,
                promoted_message_index: None,
                promotion_disposition_known: true,
                engram_bind: None,
                engram_evaluate: None,
                engram_interrupted: false,
                source: QueuedPromptSource::Mailbox,
                attachments: Vec::new(),
                pending_prompt: PendingPrompt {
                    engram_interrupted: false,
                    is_engram_retained: false,
                    attachments: Vec::new(),
                    id: "dormant-mailbox-wake".to_owned(),
                    timestamp: stamp_now(),
                    text: format!(
                        "[TermAl mailbox notification]\nMailbox `{}` has 1 unread message(s).",
                        appended.mailbox_id
                    ),
                    expanded_text: None,
                    source: Some(MessageSource::mailbox(
                        sender,
                        "Sender".to_owned(),
                        MailboxMessageSource {
                            mailbox_id: appended.mailbox_id.clone(),
                            message_id: appended.message_id.clone(),
                            sequence: appended.sequence,
                            unread_count: 1,
                        },
                    )),
                },
            });
            sync_pending_prompts(record);
            persist_state(&state_path, &inner).expect("persist state");
            (target, appended.mailbox_id.clone())
        };

        let boot = boot_before_listen(temp.path());
        let (runtime, prompts) =
            test_acp_runtime_handle(AcpAgent::Cursor, "boot-human-behind-mail");
        boot.state
            .install_test_acp_runtime_override(AcpAgent::Cursor, runtime);
        boot.state
            .load_delegation_inventory_after_listen()
            .expect("inventory loads");

        let result = boot
            .state
            .dispatch_human_turn(&target, human_send_request("Human follow-up during boot"))
            .expect("human send accepted");
        assert!(matches!(result, DispatchTurnResult::Queued));
        assert!(
            prompts.try_recv().is_err(),
            "no dispatch before boot readiness"
        );

        boot.state
            .run_post_listen_boot()
            .expect("post-listen boot completes");

        let AcpRuntimeCommand::Prompt(turn_1) = phase_sync::receive(
            &prompts,
            "dormant mailbox head runs first after boot readiness",
        ) else {
            panic!("expected mailbox turn first");
        };
        assert!(turn_1.prompt.contains(&mailbox_id));

        finish_active_session_turn(&boot.state, &target);
        let AcpRuntimeCommand::Prompt(turn_2) = phase_sync::receive(
            &prompts,
            "boot-window Human send runs next without unrelated wake",
        ) else {
            panic!("expected Human send second");
        };
        assert!(turn_2.prompt.contains("Human follow-up during boot"));

        finish_active_session_turn(&boot.state, &target);
        assert!(prompts.try_recv().is_err());
    }

    // Subcase B: User send behind a persisted dormant User head before boot readiness.
    {
        let temp = TestTempRoot::create("boot-window-user-behind-user");
        let project_root = temp.path().join("repo");
        fs::create_dir_all(&project_root).expect("create project root");
        let state_path = temp.path().join("termal.sqlite");

        let target = {
            let mut inner = StateInner::new();
            let target = inner
                .create_session(
                    Agent::Cursor,
                    Some("Target".to_owned()),
                    project_root.to_string_lossy().into_owned(),
                    None,
                    None,
                )
                .session
                .id;
            let index = inner.find_session_index(&target).unwrap();
            queue_prompt_on_record(
                inner.session_mut_by_index(index).unwrap(),
                PendingPrompt {
                    engram_interrupted: false,
                    is_engram_retained: false,
                    attachments: Vec::new(),
                    id: "dormant-user-head".to_owned(),
                    timestamp: stamp_now(),
                    text: "Persisted user head".to_owned(),
                    expanded_text: None,
                    source: None,
                },
                Vec::new(),
            );
            persist_state(&state_path, &inner).expect("persist state");
            target
        };

        let boot = boot_before_listen(temp.path());
        let (runtime, prompts) = test_acp_runtime_handle(AcpAgent::Cursor, "boot-user-behind-user");
        boot.state
            .install_test_acp_runtime_override(AcpAgent::Cursor, runtime);
        boot.state
            .load_delegation_inventory_after_listen()
            .expect("inventory loads");

        let result = boot
            .state
            .dispatch_turn(
                &target,
                human_send_request("Second user prompt during boot"),
            )
            .expect("user send accepted");
        assert!(matches!(result, DispatchTurnResult::Queued));
        assert!(prompts.try_recv().is_err());

        boot.state
            .run_post_listen_boot()
            .expect("post-listen boot completes");

        let AcpRuntimeCommand::Prompt(turn_1) = phase_sync::receive(
            &prompts,
            "persisted user head runs first after boot readiness",
        ) else {
            panic!("expected first user turn");
        };
        assert!(turn_1.prompt.contains("Persisted user head"));

        finish_active_session_turn(&boot.state, &target);
        let AcpRuntimeCommand::Prompt(turn_2) = phase_sync::receive(
            &prompts,
            "boot-window user send runs second without unrelated wake",
        ) else {
            panic!("expected second user turn");
        };
        assert!(turn_2.prompt.contains("Second user prompt during boot"));

        finish_active_session_turn(&boot.state, &target);
        assert!(prompts.try_recv().is_err());
    }
}

#[test]
fn failed_inventory_boot_keeps_queue_dispatch_fail_closed_and_http_guard_active() {
    let (temp, _project_root, target, _mailbox_id, wait_id, _run_id) =
        seed_persisted_boot_wait("wait-failed-inventory-boot", true, false, false);
    let boot = boot_before_listen(temp.path());
    let (runtime, prompts) = test_acp_runtime_handle(AcpAgent::Cursor, "failed-inventory");
    boot.state
        .install_test_acp_runtime_override(AcpAgent::Cursor, runtime);

    // Drop delegations table so load_delegation_inventory_observed fails during post-listen boot.
    let connection = rusqlite::Connection::open(temp.path().join("termal.sqlite")).unwrap();
    connection.execute("DROP TABLE delegations", []).unwrap();
    drop(connection);

    // Early wait refresh queues the settled wait without dispatching.
    boot.state
        .refresh_test_runs_with(&|_, _| false, &|inner, event| {
            boot.state.publish_delta_locked(inner, event.clone())
        });
    let _ = boot.state.refresh_test_run_waits();

    boot.state
        .start_post_listen_boot()
        .expect("spawn boot worker")
        .join()
        .expect("boot worker completes cleanly");

    let (inventory_failed, boot_ready, deferred_refresh, waits_empty, status, queued_len) = {
        let inner = boot.state.inner.lock().unwrap();
        let record = &inner.sessions[inner.find_session_index(&target).unwrap()];
        (
            matches!(
                inner.delegation_inventory,
                DelegationInventoryState::Failed { .. }
            ),
            inner.boot_queue_predecessors_ready,
            inner.wait_rows.deferred_test_refresh,
            inner.test_run_waits.is_empty(),
            record.session.status,
            record.queued_prompts.len(),
        )
    };
    assert!(inventory_failed);
    assert!(
        !boot_ready,
        "failed inventory load must leave boot_queue_predecessors_ready fail-closed"
    );
    assert!(deferred_refresh);
    assert!(!waits_empty);
    assert_eq!(status, SessionStatus::Idle);
    assert_eq!(queued_len, 0);
    let _ = &wait_id;
    assert!(
        prompts.try_recv().is_err(),
        "blocked boot readiness must not dispatch queued wait resumes"
    );

    // Verify HTTP session routes remain guarded with 503 delegation_inventory_unavailable.
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(async {
        let response = app_router(boot.state.clone())
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/api/sessions/{target}/messages"))
                    .header("content-type", "application/json")
                    .body(Body::from(json!({ "text": "blocked send" }).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        let body: Value =
            serde_json::from_slice(&to_bytes(response.into_body(), 4096).await.unwrap()).unwrap();
        assert_eq!(body["code"], "delegation_inventory_unavailable");
    });
}

#[test]
fn reset_held_boot_release_interleaving_never_loses_attached_runtime_wait_wake() {
    for with_unread_mail in [false, true] {
        let label = if with_unread_mail {
            "wait-reset-held-gap-with-mail"
        } else {
            "wait-reset-held-gap"
        };
        let (temp, _project_root, target, mailbox_id, wait_id, run_id) =
            seed_persisted_boot_wait(label, with_unread_mail, false, false);
        let boot = boot_before_listen(temp.path());
        let (runtime, prompts) = test_acp_runtime_handle(AcpAgent::Cursor, label);
        boot.state
            .install_test_acp_runtime_override(AcpAgent::Cursor, runtime);
        boot.state
            .load_delegation_inventory_after_listen()
            .expect("inventory loads");

        let dispatch = match boot
            .state
            .dispatch_human_turn(&target, human_send_request("Boot gap Human prompt"))
            .expect("human turn starts")
        {
            DispatchTurnResult::Dispatched(d) | DispatchTurnResult::DispatchedAfterQueue(d) => d,
            DispatchTurnResult::Queued => panic!("empty queue should dispatch Human turn"),
        };
        assert!(matches!(
            deliver_turn_dispatch(&boot.state, dispatch),
            TurnDispatchDeliveryOutcome::Delivered
        ));
        let _ = phase_sync::receive(&prompts, "Human turn arrives");

        let wait_prompt_id =
            seed_pre_boot_queued_workflow_prompt(&boot.state, &target, &wait_id, &run_id, false);
        {
            let inner = boot.state.inner.lock().unwrap();
            assert!(!inner.boot_queue_predecessors_ready);
            let record = &inner.sessions[inner.find_session_index(&target).unwrap()];
            assert_eq!(record.queued_prompts.len(), 1);
            assert_eq!(record.queued_prompts[0].pending_prompt.id, wait_prompt_id);
        }

        // Interleave post-listen boot release right inside the exact gap after
        // `prepare_dedicated_runtime_reset_for_ordinary_queue_off_lock` returns
        // `Held` and before the drain reacquires `StateInner`. When unread mail
        // exists, boot inserts it ahead of the captured wait on the attached
        // runtime; the rebound retry must deliver mail first and then the wait.
        let boot_state = boot.state.clone();
        TEST_BOOT_RESET_HELD_BOUNDARY.with(|slot| {
            *slot.borrow_mut() = Some(Arc::new(move || {
                boot_state
                    .run_post_listen_boot()
                    .expect("post-listen boot completes inside reset-held gap");
            }));
        });
        finish_active_session_turn(&boot.state, &target);

        if let Some(mailbox_id) = mailbox_id {
            let AcpRuntimeCommand::Prompt(mail_turn) = phase_sync::receive(
                &prompts,
                "rebound reset-held retry delivers displaced unread mailbox wake first",
            ) else {
                panic!("expected unread mailbox turn first");
            };
            assert!(mail_turn.prompt.contains(&mailbox_id));
            finish_active_session_turn(&boot.state, &target);
        }

        let AcpRuntimeCommand::Prompt(wait_turn) = phase_sync::receive(
            &prompts,
            "retry after reset-held gap delivers settled wait resume once on attached runtime",
        ) else {
            panic!("expected settled wait resume turn");
        };
        assert!(wait_turn.prompt.contains(&wait_id));
        assert!(wait_turn.prompt.contains(&run_id));
        let started_message_id = {
            let inner = boot.state.inner.lock().unwrap();
            assert!(inner.boot_queue_predecessors_ready);
            let record = &inner.sessions[inner.find_session_index(&target).unwrap()];
            assert_eq!(record.session.status, SessionStatus::Active);
            assert!(record.queued_prompts.is_empty());
            record
                .session
                .messages
                .last()
                .map(|message| message.id().to_owned())
        };
        assert_eq!(started_message_id.as_deref(), Some(wait_prompt_id.as_str()));

        finish_active_session_turn(&boot.state, &target);
        boot.state.dispatch_orphaned_workflow_prompts();
        assert!(prompts.try_recv().is_err());
    }
}

#[test]
fn automatic_human_promotion_waits_for_boot_readiness_behind_older_unread_mail() {
    let (temp, _project_root, target, mailbox_id, _wait_id, _run_id) =
        seed_persisted_boot_wait("human-auto-boot-mail", true, false, false);
    let mailbox_id = mailbox_id.expect("unread mailbox created");
    let boot = boot_before_listen(temp.path());
    let (runtime, prompts) = test_acp_runtime_handle(AcpAgent::Cursor, "human-auto-mail");
    boot.state
        .install_test_acp_runtime_override(AcpAgent::Cursor, runtime);
    boot.state
        .load_delegation_inventory_after_listen()
        .expect("inventory loads");

    // Start Human turn #1 before boot readiness, then queue Human turn #2 while #1 is Active.
    let dispatch = match boot
        .state
        .dispatch_human_turn(&target, human_send_request("First Human turn"))
        .expect("first Human turn starts")
    {
        DispatchTurnResult::Dispatched(d) | DispatchTurnResult::DispatchedAfterQueue(d) => d,
        DispatchTurnResult::Queued => panic!("empty queue should start first Human turn"),
    };
    assert!(matches!(
        deliver_turn_dispatch(&boot.state, dispatch),
        TurnDispatchDeliveryOutcome::Delivered
    ));
    let _ = phase_sync::receive(&prompts, "first Human turn starts");

    let second = boot
        .state
        .dispatch_human_turn(&target, human_send_request("Second queued Human turn"))
        .expect("second Human turn queues behind active turn");
    assert!(matches!(second, DispatchTurnResult::Queued));

    // Finish Human turn #1 BEFORE boot_queue_predecessors_ready becomes true.
    // Automatic Human promotion must wait for boot to recover older unread mail first.
    finish_active_session_turn(&boot.state, &target);
    let (boot_ready, status, queued_len) = {
        let inner = boot.state.inner.lock().unwrap();
        let record = &inner.sessions[inner.find_session_index(&target).unwrap()];
        (
            inner.boot_queue_predecessors_ready,
            record.session.status,
            record.queued_prompts.len(),
        )
    };
    assert!(!boot_ready);
    assert_eq!(status, SessionStatus::Idle);
    assert_eq!(queued_len, 1);
    assert!(
        prompts.try_recv().is_err(),
        "automatic Human promotion must not overtake older unread mail before boot readiness"
    );

    boot.state
        .run_post_listen_boot()
        .expect("post-listen boot completes");

    let AcpRuntimeCommand::Prompt(mail_turn) = phase_sync::receive(
        &prompts,
        "older unread mailbox predecessor runs ahead of automatically queued Human turn",
    ) else {
        panic!("expected unread mailbox turn first");
    };
    assert!(mail_turn.prompt.contains(&mailbox_id));

    finish_active_session_turn(&boot.state, &target);
    let AcpRuntimeCommand::Prompt(human_turn_2) = phase_sync::receive(
        &prompts,
        "queued Human turn starts next once older unread mail finishes",
    ) else {
        panic!("expected second Human turn next");
    };
    assert!(human_turn_2.prompt.contains("Second queued Human turn"));

    finish_active_session_turn(&boot.state, &target);
    assert!(prompts.try_recv().is_err());
}

#[test]
fn cancelled_boot_window_human_send_does_not_wake_dormant_user_head_and_explicit_resume_refuses_retryably()
 {
    // Subcase A: Human Send behind a dormant User head is cancelled before boot release;
    // the dormant User head must remain dormant.
    {
        let (temp, _project_root, target, _mailbox_id, _wait_id, _run_id) =
            seed_persisted_boot_wait("cancel-boot-human-owner", false, false, true);
        let boot = boot_before_listen(temp.path());
        let (runtime, prompts) = test_acp_runtime_handle(AcpAgent::Cursor, "cancel-human-owner");
        boot.state
            .install_test_acp_runtime_override(AcpAgent::Cursor, runtime);
        boot.state
            .load_delegation_inventory_after_listen()
            .expect("inventory loads");

        let result = boot
            .state
            .dispatch_human_turn(&target, human_send_request("Cancelled boot Human send"))
            .expect("Human send queues behind dormant User head");
        assert!(matches!(result, DispatchTurnResult::Queued));
        let human_id = {
            let inner = boot.state.inner.lock().unwrap();
            let record = &inner.sessions[inner.find_session_index(&target).unwrap()];
            assert_eq!(record.queued_prompts.len(), 2);
            assert_eq!(record.queued_prompts[0].source, QueuedPromptSource::User);
            assert_eq!(record.queued_prompts[1].source, QueuedPromptSource::Human);
            record.queued_prompts[1].pending_prompt.id.clone()
        };

        boot.state
            .cancel_queued_prompt(&target, &human_id)
            .expect("cancel queued Human prompt before boot release");
        boot.state
            .run_post_listen_boot()
            .expect("post-listen boot completes");

        assert!(
            prompts.try_recv().is_err(),
            "cancelling the initiating Human prompt must not wake the dormant User head"
        );
        let (status, queued_len, head_source) = {
            let inner = boot.state.inner.lock().unwrap();
            let record = &inner.sessions[inner.find_session_index(&target).unwrap()];
            (
                record.session.status,
                record.queued_prompts.len(),
                record.queued_prompts.front().map(|q| q.source),
            )
        };
        assert_eq!(status, SessionStatus::Idle);
        assert_eq!(queued_len, 1);
        assert_eq!(head_source, Some(QueuedPromptSource::User));
    }

    // Subcase B: Explicit Resume during the boot window returns a retryable conflict
    // rather than succeeding without starting, and succeeds once boot completes.
    {
        let (temp, _project_root, target, _mailbox_id, wait_id, run_id) =
            seed_persisted_boot_wait("explicit-resume-boot-conflict", false, true, false);
        let boot = boot_before_listen(temp.path());
        let (runtime, prompts) = test_acp_runtime_handle(AcpAgent::Cursor, "explicit-resume-boot");
        boot.state
            .install_test_acp_runtime_override(AcpAgent::Cursor, runtime);
        boot.state
            .load_delegation_inventory_after_listen()
            .expect("inventory loads");
        boot.state
            .refresh_test_runs_with(&|_, _| false, &|inner, event| {
                boot.state.publish_delta_locked(inner, event.clone())
            });
        let _ = boot.state.refresh_test_run_waits();

        let refusal = boot
            .state
            .resume_session_queue(&target)
            .err()
            .expect("explicit Resume during boot window must refuse retryably");
        assert_eq!(refusal.status, StatusCode::CONFLICT);
        assert!(
            refusal.message.contains("startup queue recovery"),
            "{}",
            refusal.message
        );
        assert!(prompts.try_recv().is_err());

        struct FenceHookCleanup;
        impl Drop for FenceHookCleanup {
            fn drop(&mut self) {
                TEST_QUEUED_PROMPT_FENCE_CLOCK.with(|slot| *slot.borrow_mut() = None);
                TEST_QUEUED_PROMPT_SETTLEMENT.with(|slot| *slot.borrow_mut() = None);
            }
        }
        let _cleanup = FenceHookCleanup;
        TEST_QUEUED_PROMPT_FENCE_CLOCK.with(|slot| {
            *slot.borrow_mut() = Some(EngramBudgetClock::scripted());
        });
        let wait_released = super::run_wait_evidence::observe_release();
        boot.state
            .run_post_listen_boot()
            .expect("post-listen boot completes");
        phase_sync::receive(&wait_released, "paused wait durability fence settles");
        assert!(
            prompts.try_recv().is_err(),
            "refused explicit Resume must not auto-bypass pause at boot release"
        );

        boot.state
            .resume_session_queue(&target)
            .expect("explicit Resume after boot readiness succeeds");
        let AcpRuntimeCommand::Prompt(wait_turn) = phase_sync::receive(
            &prompts,
            "explicit Resume starts preserved wait resume once",
        ) else {
            panic!("expected wait resume turn");
        };
        assert!(wait_turn.prompt.contains(&wait_id));
        assert!(wait_turn.prompt.contains(&run_id));
        finish_active_session_turn(&boot.state, &target);
        assert!(prompts.try_recv().is_err());
    }

    // Subcase C: Paused boot-window HumanSend behind a dormant User head stays
    // owner-bound and replays once boot completes (without any new Stop/pause).
    {
        let (temp, _project_root, target, _mailbox_id, _wait_id, _run_id) =
            seed_persisted_boot_wait("paused-boot-human-behind-user", false, true, true);
        let boot = boot_before_listen(temp.path());
        let (runtime, prompts) = test_acp_runtime_handle(AcpAgent::Cursor, "paused-human-user");
        boot.state
            .install_test_acp_runtime_override(AcpAgent::Cursor, runtime);
        boot.state
            .load_delegation_inventory_after_listen()
            .expect("inventory loads");

        let result = boot
            .state
            .dispatch_human_turn(
                &target,
                human_send_request("Paused boot Human send behind User"),
            )
            .expect("paused boot Human send queues");
        assert!(matches!(result, DispatchTurnResult::Queued));
        assert!(prompts.try_recv().is_err());

        boot.state
            .run_post_listen_boot()
            .expect("post-listen boot completes");

        let AcpRuntimeCommand::Prompt(turn_1) = phase_sync::receive(
            &prompts,
            "owner-bound paused HumanSend replays dormant User head first after boot",
        ) else {
            panic!("expected User head turn first");
        };
        assert!(turn_1.prompt.contains("Protected user barrier"));

        finish_active_session_turn(&boot.state, &target);
        let AcpRuntimeCommand::Prompt(turn_2) = phase_sync::receive(
            &prompts,
            "initiating Human prompt runs next after User head completes",
        ) else {
            panic!("expected Human turn second");
        };
        assert!(turn_2.prompt.contains("Paused boot Human send behind User"));

        finish_active_session_turn(&boot.state, &target);
        assert!(prompts.try_recv().is_err());
    }
}

#[test]
fn boot_deferred_settled_wait_rejected_by_provider_is_requeued_and_delivered_once_on_retry() {
    for attached_runtime in [false, true] {
        let label = if attached_runtime {
            "boot-wait-reject-attached"
        } else {
            "boot-wait-reject-cold"
        };
        let (temp, _project_root, target, mailbox_id, wait_id, run_id) =
            seed_persisted_boot_wait(label, false, false, false);
        assert!(mailbox_id.is_none());
        let boot = boot_before_listen(temp.path());
        let (rejected_runtime, closed_prompts) = test_acp_runtime_handle(AcpAgent::Cursor, label);
        if attached_runtime {
            // Attach a live runtime via a Human turn, settle the wait while Active,
            // finish the turn before boot readiness, then disconnect the provider
            // channel before boot replays the deferred wait resume.
            boot.state
                .install_test_acp_runtime_override(AcpAgent::Cursor, rejected_runtime);
            boot.state
                .load_delegation_inventory_after_listen()
                .expect("inventory loads");
            let dispatch = match boot
                .state
                .dispatch_human_turn(&target, human_send_request("Pre-reject Human turn"))
                .expect("Human turn starts")
            {
                DispatchTurnResult::Dispatched(d) | DispatchTurnResult::DispatchedAfterQueue(d) => {
                    d
                }
                DispatchTurnResult::Queued => panic!("empty queue should start Human turn"),
            };
            assert!(matches!(
                deliver_turn_dispatch(&boot.state, dispatch),
                TurnDispatchDeliveryOutcome::Delivered
            ));
            let _ = phase_sync::receive(&closed_prompts, "Human turn runs");
            let _ = seed_pre_boot_queued_workflow_prompt(
                &boot.state,
                &target,
                &wait_id,
                &run_id,
                false,
            );
            finish_active_session_turn(&boot.state, &target);
            drop(closed_prompts);
        } else {
            drop(closed_prompts);
            boot.state
                .install_test_acp_runtime_override(AcpAgent::Cursor, rejected_runtime);
            let _ =
                seed_pre_boot_queued_workflow_prompt(&boot.state, &target, &wait_id, &run_id, true);
        }

        let original_prompt_id = {
            let inner = boot.state.inner.lock().unwrap();
            assert!(!inner.boot_queue_predecessors_ready);
            assert!(inner.test_run_waits.is_empty());
            let record = &inner.sessions[inner.find_session_index(&target).unwrap()];
            assert_eq!(record.queued_prompts.len(), 1);
            record.queued_prompts[0].pending_prompt.id.clone()
        };

        // Boot replay attempts delivery once, proves the provider rejected it,
        // and restores the consumed wait resume to the queue under a fresh id.
        boot.state
            .run_post_listen_boot()
            .expect("post-listen boot completes");

        let (status, runtime_none, queued_len, requeued_id, requeued_text) = {
            let inner = boot.state.inner.lock().unwrap();
            let record = &inner.sessions[inner.find_session_index(&target).unwrap()];
            (
                record.session.status,
                matches!(record.runtime, SessionRuntime::None),
                record.queued_prompts.len(),
                record
                    .queued_prompts
                    .front()
                    .map(|q| q.pending_prompt.id.clone())
                    .unwrap_or_default(),
                record
                    .queued_prompts
                    .front()
                    .map(|q| q.pending_prompt.text.clone())
                    .unwrap_or_default(),
            )
        };
        assert_eq!(status, SessionStatus::Error);
        assert!(runtime_none);
        assert_eq!(
            queued_len, 1,
            "proven-unsent boot rejection must preserve the consumed wait resume"
        );
        assert_ne!(requeued_id, original_prompt_id);
        assert!(requeued_text.contains(&wait_id));
        assert!(requeued_text.contains(&run_id));

        // Next recovery pass with a healthy runtime delivers the preserved wait resume once.
        let (healthy_runtime, healthy_prompts) =
            test_acp_runtime_handle(AcpAgent::Cursor, &format!("{label}-retry"));
        boot.state
            .install_test_acp_runtime_override(AcpAgent::Cursor, healthy_runtime);
        boot.state.dispatch_orphaned_workflow_prompts();

        let AcpRuntimeCommand::Prompt(wait_turn) = phase_sync::receive(
            &healthy_prompts,
            "preserved wait resume delivers once on next recovery pass",
        ) else {
            panic!("expected preserved wait resume turn");
        };
        assert!(wait_turn.prompt.contains(&wait_id));
        assert!(wait_turn.prompt.contains(&run_id));
        finish_active_session_turn(&boot.state, &target);
        boot.state.dispatch_orphaned_workflow_prompts();
        assert!(healthy_prompts.try_recv().is_err());
    }
}

#[test]
fn stale_automatic_owner_after_boot_exits_reset_retry_without_spinning() {
    let (temp, _project_root, target, _mailbox_id, _wait_id, _run_id) =
        seed_persisted_boot_wait("stale-auto-owner-reset-retry", false, false, false);
    let boot = boot_before_listen(temp.path());
    let (runtime, prompts) = test_acp_runtime_handle(AcpAgent::Cursor, "stale-auto-owner");
    boot.state
        .install_test_acp_runtime_override(AcpAgent::Cursor, runtime);

    // Queue an Orchestrator head followed by a dormant User prompt while boot
    // predecessors are still unready.
    let head_id = {
        let mut inner = boot.state.inner.lock().unwrap();
        let head_id = inner.next_message_id();
        let user_id = inner.next_message_id();
        let index = inner.find_session_index(&target).unwrap();
        let record = inner.session_mut_by_index(index).unwrap();
        queue_orchestrator_prompt_on_record(
            record,
            PendingPrompt {
                engram_interrupted: false,
                is_engram_retained: false,
                attachments: Vec::new(),
                id: head_id.clone(),
                timestamp: stamp_now(),
                text: "Captured automatic head".to_owned(),
                expanded_text: None,
                source: None,
            },
            Vec::new(),
        );
        queue_prompt_on_record_with_source(
            record,
            PendingPrompt {
                engram_interrupted: false,
                is_engram_retained: false,
                attachments: Vec::new(),
                id: user_id,
                timestamp: stamp_now(),
                text: "Dormant user prompt behind cancelled head".to_owned(),
                expanded_text: None,
                source: None,
            },
            Vec::new(),
            QueuedPromptSource::User,
        );
        boot.state.commit_locked(&mut inner).unwrap();
        head_id
    };

    // At the exact reset-held boundary, flip boot readiness to true AND cancel
    // the captured head so `automatic_owner` becomes stale behind a dormant User
    // prompt. The drain must exit cleanly without spinning or waking the User.
    let hook_state = boot.state.clone();
    let hook_target = target.clone();
    let hook_head_id = head_id.clone();
    let boundary_hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let boundary_hits_hook = Arc::clone(&boundary_hits);
    crate::turn::TEST_BOOT_RESET_HELD_BOUNDARY.with(|slot| {
        *slot.borrow_mut() = Some(Arc::new(move || {
            boundary_hits_hook.fetch_add(1, Ordering::SeqCst);
            {
                let mut inner = hook_state.inner.lock().unwrap();
                inner.boot_queue_predecessors_ready = true;
            }
            hook_state
                .cancel_queued_prompt(&hook_target, &hook_head_id)
                .expect("cancel captured head at reset boundary");
        }));
    });

    let started = boot
        .state
        .dispatch_next_queued_turn_with_prompt(&target, false)
        .expect("stale automatic owner exits cleanly");
    assert!(
        started.is_none(),
        "stale automatic owner must not dispatch the dormant User prompt"
    );
    assert_eq!(boundary_hits.load(Ordering::SeqCst), 1);
    assert!(prompts.try_recv().is_err());

    let inner = boot.state.inner.lock().unwrap();
    let record = &inner.sessions[inner.find_session_index(&target).unwrap()];
    assert_eq!(record.queued_prompts.len(), 1);
    assert_eq!(record.queued_prompts[0].source, QueuedPromptSource::User);
    assert!(
        record.queued_prompts[0]
            .pending_prompt
            .text
            .contains("Dormant user prompt behind cancelled head")
    );
    drop(inner);

    // Subcases B & C: Cancelling the captured head while boot is STILL unready
    // (either at the reset-held boundary before deferral recording, or after
    // deferral recording before boot release) must leave the dormant User
    // successor untouched when post-listen boot runs.
    for cancel_during_boundary in [true, false] {
        let label = if cancel_during_boundary {
            "stale-auto-owner-cancel-unready-boundary"
        } else {
            "stale-auto-owner-cancel-after-deferral"
        };
        let (temp, _project_root, target, _mailbox_id, _wait_id, _run_id) =
            seed_persisted_boot_wait(label, false, false, false);
        let boot = boot_before_listen(temp.path());
        let (runtime, prompts) = test_acp_runtime_handle(AcpAgent::Cursor, label);
        boot.state
            .install_test_acp_runtime_override(AcpAgent::Cursor, runtime);

        let head_id = {
            let mut inner = boot.state.inner.lock().unwrap();
            let head_id = inner.next_message_id();
            let user_id = inner.next_message_id();
            let index = inner.find_session_index(&target).unwrap();
            let record = inner.session_mut_by_index(index).unwrap();
            queue_orchestrator_prompt_on_record(
                record,
                PendingPrompt {
                    engram_interrupted: false,
                    is_engram_retained: false,
                    attachments: Vec::new(),
                    id: head_id.clone(),
                    timestamp: stamp_now(),
                    text: "Captured automatic head before unready cancel".to_owned(),
                    expanded_text: None,
                    source: None,
                },
                Vec::new(),
            );
            queue_prompt_on_record_with_source(
                record,
                PendingPrompt {
                    engram_interrupted: false,
                    is_engram_retained: false,
                    attachments: Vec::new(),
                    id: user_id,
                    timestamp: stamp_now(),
                    text: "Dormant user successor must stay dormant".to_owned(),
                    expanded_text: None,
                    source: None,
                },
                Vec::new(),
                QueuedPromptSource::User,
            );
            boot.state.commit_locked(&mut inner).unwrap();
            head_id
        };

        if cancel_during_boundary {
            let hook_state = boot.state.clone();
            let hook_target = target.clone();
            let hook_head_id = head_id.clone();
            crate::turn::TEST_BOOT_RESET_HELD_BOUNDARY.with(|slot| {
                *slot.borrow_mut() = Some(Arc::new(move || {
                    // Boot remains unready while the captured head is cancelled.
                    hook_state
                        .cancel_queued_prompt(&hook_target, &hook_head_id)
                        .expect("cancel captured head while boot is unready");
                }));
            });
        }

        let deferred = boot
            .state
            .dispatch_next_queued_turn_with_prompt(&target, false)
            .expect("drain defers cleanly while boot is unready");
        assert!(deferred.is_none());

        if !cancel_during_boundary {
            boot.state
                .cancel_queued_prompt(&target, &head_id)
                .expect("cancel deferred head before boot release");
        }

        boot.state
            .run_post_listen_boot()
            .expect("post-listen boot completes");

        assert!(
            prompts.try_recv().is_err(),
            "cancelling captured automatic head before boot release must not wake dormant User successor"
        );
        let inner = boot.state.inner.lock().unwrap();
        let record = &inner.sessions[inner.find_session_index(&target).unwrap()];
        assert_eq!(record.queued_prompts.len(), 1);
        assert_eq!(record.queued_prompts[0].source, QueuedPromptSource::User);
        assert!(
            record.queued_prompts[0]
                .pending_prompt
                .text
                .contains("Dormant user successor must stay dormant")
        );
    }
}

#[test]
fn boot_deferred_settled_wait_behind_mailbox_requeues_when_promoted_turn_is_rejected() {
    let (temp, _project_root, target, mailbox_id, wait_id, run_id) =
        seed_persisted_boot_wait("boot-wait-behind-mail-reject", true, false, false);
    let mailbox_id = mailbox_id.expect("unread mailbox seeded");
    let boot = boot_before_listen(temp.path());
    let (initial_runtime, initial_prompts) =
        test_acp_runtime_handle(AcpAgent::Cursor, "boot-wait-behind-mail-initial");
    boot.state
        .install_test_acp_runtime_override(AcpAgent::Cursor, initial_runtime);

    struct FenceHookCleanup;
    impl Drop for FenceHookCleanup {
        fn drop(&mut self) {
            TEST_QUEUED_PROMPT_FENCE_CLOCK.with(|slot| *slot.borrow_mut() = None);
            TEST_QUEUED_PROMPT_SETTLEMENT.with(|slot| *slot.borrow_mut() = None);
        }
    }
    let _cleanup = FenceHookCleanup;
    TEST_QUEUED_PROMPT_FENCE_CLOCK.with(|slot| {
        *slot.borrow_mut() = Some(EngramBudgetClock::scripted());
    });
    let wait_released = super::run_wait_evidence::observe_release();

    // Post-listen boot materializes the older unread mailbox wake; scanning
    // test runs then settles the real persisted test-run wait behind it, whose
    // durability ACK starts Turn 1 (mailbox) via `BehindPredecessor`.
    boot.state
        .run_post_listen_boot()
        .expect("post-listen boot completes");
    boot.state
        .refresh_test_runs_with(&|_, _| false, &|inner, event| {
            boot.state.publish_delta_locked(inner, event.clone())
        });
    let _ = boot.state.refresh_test_run_waits();

    let AcpRuntimeCommand::Prompt(mail_turn) =
        phase_sync::receive(&initial_prompts, "older unread mailbox wake starts Turn 1")
    else {
        panic!("expected mailbox turn first");
    };
    assert!(mail_turn.prompt.contains(&mailbox_id));

    let original_wait_prompt_id = {
        let inner = boot.state.inner.lock().unwrap();
        let record = &inner.sessions[inner.find_session_index(&target).unwrap()];
        assert_eq!(record.queued_prompts.len(), 1);
        assert!(
            record
                .prompt_deliveries
                .get(&record.queued_prompts[0].pending_prompt.id)
                .is_some_and(|delivery| delivery.wait_resume.is_some()),
            "real persisted test-run wait must carry native wait_resume metadata"
        );
        record.queued_prompts[0].pending_prompt.id.clone()
    };

    // Drain the initial native wait row's durability release signal before
    // closing the provider channel.
    phase_sync::receive(
        &wait_released,
        "initial native wait durability settles before Turn 1 finishes",
    );

    // Watch SSE events until the closed-channel refusal restores a durable
    // replacement row at the front of the queue (event-driven, no polling).
    let mut events = boot.state.subscribe_events();
    let (replacement_tx, replacement_rx) = mpsc::channel();
    let state_for_events = boot.state.clone();
    let target_for_events = target.clone();
    let original_id_for_events = original_wait_prompt_id.clone();
    let event_watcher = std::thread::spawn(move || {
        while events.blocking_recv().is_ok() {
            let ready = {
                let inner = state_for_events.inner.lock().unwrap();
                inner
                    .find_session_index(&target_for_events)
                    .is_some_and(|idx| {
                        let record = &inner.sessions[idx];
                        record.session.status == SessionStatus::Error
                            && matches!(record.runtime, SessionRuntime::None)
                            && record.queued_prompts.front().is_some_and(|q| {
                                q.pending_prompt.id != original_id_for_events
                                    && !queued_prompt_held_for_durability(record, q)
                            })
                    })
            };
            if ready {
                let _ = replacement_tx.send(());
                break;
            }
        }
    });

    // Close the provider channel before Turn 1 completes so Turn 2's native
    // write-ahead handoff hits the closed channel and creates a replacement row.
    let token = {
        let inner = boot.state.inner.lock().unwrap();
        inner.sessions[inner.find_session_index(&target).unwrap()]
            .runtime
            .runtime_token()
            .expect("active mailbox turn runtime token")
    };
    drop(initial_prompts);
    boot.state
        .finish_turn_ok_if_runtime_matches(&target, &token)
        .expect("Turn 1 completion initiates Turn 2 native write-ahead handoff");

    phase_sync::receive(
        &replacement_rx,
        "native wait replacement row durability settles after closed-channel refusal",
    );
    let _ = event_watcher.join();

    let (status, runtime_none, queued_len, requeued_id, requeued_text) = {
        let inner = boot.state.inner.lock().unwrap();
        let record = &inner.sessions[inner.find_session_index(&target).unwrap()];
        (
            record.session.status,
            matches!(record.runtime, SessionRuntime::None),
            record.queued_prompts.len(),
            record
                .queued_prompts
                .front()
                .map(|q| q.pending_prompt.id.clone())
                .unwrap_or_default(),
            record
                .queued_prompts
                .front()
                .map(|q| q.pending_prompt.text.clone())
                .unwrap_or_default(),
        )
    };
    assert_eq!(status, SessionStatus::Error);
    assert!(runtime_none);
    assert_eq!(
        queued_len, 1,
        "native settled wait rejected after an older mailbox turn must be preserved as a replacement row"
    );
    assert_ne!(requeued_id, original_wait_prompt_id);
    assert!(requeued_text.contains(&wait_id));
    assert!(requeued_text.contains(&run_id));

    // Next explicit Resume with a healthy runtime delivers the preserved wait once.
    let (healthy_runtime, healthy_prompts) =
        test_acp_runtime_handle(AcpAgent::Cursor, "boot-wait-behind-mail-retry");
    boot.state
        .install_test_acp_runtime_override(AcpAgent::Cursor, healthy_runtime);
    boot.state
        .resume_session_queue(&target)
        .expect("explicit Resume dispatches preserved native wait replacement");

    let AcpRuntimeCommand::Prompt(wait_turn) = phase_sync::receive(
        &healthy_prompts,
        "preserved settled wait delivers once on explicit Resume",
    ) else {
        panic!("expected preserved wait turn");
    };
    assert!(wait_turn.prompt.contains(&wait_id));
    assert!(wait_turn.prompt.contains(&run_id));
    finish_active_session_turn(&boot.state, &target);
    boot.state.dispatch_orphaned_workflow_prompts();
    assert!(healthy_prompts.try_recv().is_err());
}

#[test]
fn explicit_resume_of_paused_human_head_conflicts_during_boot_then_succeeds_after_boot() {
    let (temp, _project_root, target, _mailbox_id, _wait_id, _run_id) =
        seed_persisted_boot_wait("paused-human-head-boot-conflict", false, true, false);
    let boot = boot_before_listen(temp.path());
    let (runtime, prompts) = test_acp_runtime_handle(AcpAgent::Cursor, "paused-human-head");
    boot.state
        .install_test_acp_runtime_override(AcpAgent::Cursor, runtime);
    boot.state
        .load_delegation_inventory_after_listen()
        .expect("inventory loads");

    // Place a paused Human prompt at head while boot predecessors are still unready.
    let selection = {
        let mut inner = boot.state.inner.lock().unwrap();
        let prompt_id = inner.next_message_id();
        let index = inner.find_session_index(&target).unwrap();
        let record = inner.session_mut_by_index(index).unwrap();
        queue_prompt_on_record_with_source(
            record,
            PendingPrompt {
                engram_interrupted: false,
                is_engram_retained: false,
                attachments: Vec::new(),
                id: prompt_id,
                timestamp: stamp_now(),
                text: "Paused Human head during boot".to_owned(),
                expanded_text: None,
                source: None,
            },
            Vec::new(),
            QueuedPromptSource::Human,
        );
        boot.state.commit_locked(&mut inner).unwrap();
        let record = &inner.sessions[index];
        HumanPromptSelection {
            prompt: projected_pending_prompts(record)
                .into_iter()
                .next()
                .expect("projected Human head"),
            session_mutation_stamp: record.mutation_stamp,
        }
    };

    // Both selected-Human Resume and plain session queue Resume refuse retryably
    // during `!boot_queue_predecessors_ready` without dispatching or unpausing.
    let selected_refusal = boot
        .state
        .resume_selected_human_prompt(&target, selection.clone())
        .err()
        .expect("selected Human Resume during boot must return retryable conflict");
    assert_eq!(selected_refusal.status, StatusCode::CONFLICT);
    assert!(
        selected_refusal.message.contains("startup queue recovery"),
        "{}",
        selected_refusal.message
    );

    let queue_refusal = boot
        .state
        .resume_session_queue(&target)
        .err()
        .expect("queue Resume on paused Human head during boot must return retryable conflict");
    assert_eq!(queue_refusal.status, StatusCode::CONFLICT);
    assert!(
        queue_refusal.message.contains("startup queue recovery"),
        "{}",
        queue_refusal.message
    );
    assert!(prompts.try_recv().is_err());

    // Post-listen boot keeps the paused Human head paused (no bypass recorded).
    boot.state
        .run_post_listen_boot()
        .expect("post-listen boot completes");
    assert!(prompts.try_recv().is_err());

    // Once boot is ready, exact selected-Human Resume succeeds and starts the Human prompt once.
    boot.state
        .resume_selected_human_prompt(&target, selection)
        .expect("selected Human Resume succeeds after boot readiness");
    let AcpRuntimeCommand::Prompt(human_turn) =
        phase_sync::receive(&prompts, "paused Human head starts once after boot Resume")
    else {
        panic!("expected Human head turn");
    };
    assert!(human_turn.prompt.contains("Paused Human head during boot"));
    finish_active_session_turn(&boot.state, &target);
    assert!(prompts.try_recv().is_err());
}

#[test]
fn boot_deferred_mailbox_relay_cancellation_leaves_dormant_user_successor_untouched() {
    for cancel_relay_before_boot in [true, false] {
        let label = if cancel_relay_before_boot {
            "boot-relay-cancel-keeps-user-dormant"
        } else {
            "boot-relay-intact-replays"
        };
        let (temp, _project_root, target, _mailbox_id, _wait_id, _run_id) =
            seed_persisted_boot_wait(label, false, false, false);
        let boot = boot_before_listen(temp.path());
        let (runtime, prompts) = test_acp_runtime_handle(AcpAgent::Cursor, label);
        boot.state
            .install_test_acp_runtime_override(AcpAgent::Cursor, runtime);

        // Seed `[Mailbox(relay carrier), User(dormant successor)]` while boot
        // predecessors are still unready, and capture an exact MailboxRelayDrainOwner.
        let (relay_prompt_id, relay_owner) = {
            let mut inner = boot.state.inner.lock().unwrap();
            let relay_prompt_id = inner.next_message_id();
            let user_prompt_id = inner.next_message_id();
            let index = inner.find_session_index(&target).unwrap();
            let record = inner.session_mut_by_index(index).unwrap();
            queue_prompt_on_record_with_source(
                record,
                PendingPrompt {
                    engram_interrupted: false,
                    is_engram_retained: false,
                    attachments: Vec::new(),
                    id: relay_prompt_id.clone(),
                    timestamp: stamp_now(),
                    text: "Native mailbox relay carrier".to_owned(),
                    expanded_text: None,
                    source: Some(MessageSource::mailbox(
                        "remote-peer".to_owned(),
                        "RemotePeer".to_owned(),
                        MailboxMessageSource {
                            mailbox_id: "mailbox-relay-test".to_owned(),
                            message_id: "msg-relay-1".to_owned(),
                            sequence: 1,
                            unread_count: 1,
                        },
                    )),
                },
                Vec::new(),
                QueuedPromptSource::Mailbox,
            );
            queue_prompt_on_record_with_source(
                record,
                PendingPrompt {
                    engram_interrupted: false,
                    is_engram_retained: false,
                    attachments: Vec::new(),
                    id: user_prompt_id,
                    timestamp: stamp_now(),
                    text: "Dormant user successor behind relay".to_owned(),
                    expanded_text: None,
                    source: None,
                },
                Vec::new(),
                QueuedPromptSource::User,
            );
            boot.state.commit_locked(&mut inner).unwrap();
            let record = &inner.sessions[index];
            let owner = MailboxRelayDrainOwner {
                queue: QueuedTurnOwner::capture(record).expect("capture relay queue owner"),
                mailbox: "mailbox-relay-test".to_owned(),
                message: "msg-relay-1".to_owned(),
                sequence: 1,
                stop_generation: record.runtime_stop_generation,
                pause_epoch: record.auto_dispatch_pause_epoch,
                signal: Arc::new(FederationExecutorWakeSignal::default()),
            };
            (relay_prompt_id, owner)
        };

        // Native relay drain during the boot window defers under exact MailboxRelay ownership.
        let deferred = boot
            .state
            .dispatch_next_queued_turn_for_mailbox_relay(&target, relay_owner)
            .expect("relay drain defers cleanly during boot");
        assert!(deferred.is_none());
        assert!(prompts.try_recv().is_err());

        if cancel_relay_before_boot {
            boot.state
                .cancel_queued_prompt(&target, &relay_prompt_id)
                .expect("cancel relay carrier before boot release");
        }

        boot.state
            .run_post_listen_boot()
            .expect("post-listen boot completes");

        if cancel_relay_before_boot {
            assert!(
                prompts.try_recv().is_err(),
                "cancelling a boot-deferred relay carrier must not wake a dormant User successor"
            );
            let inner = boot.state.inner.lock().unwrap();
            let record = &inner.sessions[inner.find_session_index(&target).unwrap()];
            assert_eq!(record.queued_prompts.len(), 1);
            assert_eq!(record.queued_prompts[0].source, QueuedPromptSource::User);
        } else {
            let AcpRuntimeCommand::Prompt(turn_1) = phase_sync::receive(
                &prompts,
                "intact boot-deferred relay carrier replays at boot release",
            ) else {
                panic!("expected relay carrier turn first");
            };
            assert!(turn_1.prompt.contains("Native mailbox relay carrier"));
            finish_active_session_turn(&boot.state, &target);

            let AcpRuntimeCommand::Prompt(turn_2) = phase_sync::receive(
                &prompts,
                "queued User successor runs after relay carrier finishes",
            ) else {
                panic!("expected User successor turn second");
            };
            assert!(
                turn_2
                    .prompt
                    .contains("Dormant user successor behind relay")
            );
            finish_active_session_turn(&boot.state, &target);
            assert!(prompts.try_recv().is_err());
        }
    }
}

#[test]
fn boot_deferred_batched_peer_messages_behind_dormant_user_head_replay_and_cancel_cleanly() {
    for cancel_batch_before_boot in [false, true] {
        let label = if cancel_batch_before_boot {
            "boot-peer-batch-cancel"
        } else {
            "boot-peer-batch-replay"
        };
        let (temp, project_root, target, _mailbox_id, _wait_id, _run_id) =
            seed_persisted_boot_wait(label, false, false, true);
        let boot = boot_before_listen(temp.path());
        let (runtime, prompts) = test_acp_runtime_handle(AcpAgent::Cursor, label);
        boot.state
            .install_test_acp_runtime_override(AcpAgent::Cursor, runtime);

        // Create a real local peer sender so `dispatch_turn` resolves
        // `source_session_id` into `MessageSource::peer`.
        let peer_session = {
            let mut inner = boot.state.inner.lock().unwrap();
            let peer = inner
                .create_session(
                    Agent::Cursor,
                    Some("Peer".to_owned()),
                    project_root.to_string_lossy().into_owned(),
                    None,
                    None,
                )
                .session
                .id;
            boot.state.commit_locked(&mut inner).unwrap();
            peer
        };

        // Send two attachment-free peer messages behind the dormant User head
        // during `!boot_queue_predecessors_ready`. The second peer send batches
        // into the first carrier and must keep the deferred Owned intent current.
        let first = boot
            .state
            .dispatch_turn(
                &target,
                SendMessageRequest {
                    text: "First peer message".to_owned(),
                    expanded_text: None,
                    attachments: Vec::new(),
                    source_session_id: Some(peer_session.clone()),
                    source_mailbox: None,
                },
            )
            .expect("first peer send queues behind dormant User head");
        assert!(matches!(first, DispatchTurnResult::Queued));

        let second = boot
            .state
            .dispatch_turn(
                &target,
                SendMessageRequest {
                    text: "Second peer message".to_owned(),
                    expanded_text: None,
                    attachments: Vec::new(),
                    source_session_id: Some(peer_session),
                    source_mailbox: None,
                },
            )
            .expect("second peer send batches into first peer carrier");
        assert!(matches!(second, DispatchTurnResult::Queued));
        assert!(prompts.try_recv().is_err());

        let batch_carrier_id = {
            let inner = boot.state.inner.lock().unwrap();
            let record = &inner.sessions[inner.find_session_index(&target).unwrap()];
            assert_eq!(record.queued_prompts.len(), 2);
            assert!(
                record.queued_prompts[1]
                    .pending_prompt
                    .text
                    .contains("First peer message")
            );
            assert!(
                record.queued_prompts[1]
                    .pending_prompt
                    .text
                    .contains("Second peer message")
            );
            record.queued_prompts[1].pending_prompt.id.clone()
        };

        if cancel_batch_before_boot {
            boot.state
                .cancel_queued_prompt(&target, &batch_carrier_id)
                .expect("cancel batched peer carrier before boot release");
        }

        boot.state
            .run_post_listen_boot()
            .expect("post-listen boot completes");

        if cancel_batch_before_boot {
            assert!(
                prompts.try_recv().is_err(),
                "cancelling the batched peer carrier must leave the dormant User head dormant"
            );
            let inner = boot.state.inner.lock().unwrap();
            let record = &inner.sessions[inner.find_session_index(&target).unwrap()];
            assert_eq!(record.queued_prompts.len(), 1);
            assert!(
                record.queued_prompts[0]
                    .pending_prompt
                    .text
                    .contains("Protected user barrier")
            );
        } else {
            let AcpRuntimeCommand::Prompt(turn_1) = phase_sync::receive(
                &prompts,
                "batched peer carrier replays dormant User head first at boot release",
            ) else {
                panic!("expected User head turn first");
            };
            assert!(turn_1.prompt.contains("Protected user barrier"));
            finish_active_session_turn(&boot.state, &target);

            let AcpRuntimeCommand::Prompt(turn_2) = phase_sync::receive(
                &prompts,
                "batched peer carrier containing both peer messages runs second",
            ) else {
                panic!("expected batched peer turn second");
            };
            assert!(turn_2.prompt.contains("First peer message"));
            assert!(turn_2.prompt.contains("Second peer message"));
            finish_active_session_turn(&boot.state, &target);
            assert!(prompts.try_recv().is_err());
        }
    }
}

#[test]
fn boot_deferred_settled_wait_scheduled_codex_fast_rejection_requeues_and_delivers_once() {
    let (temp, _project_root, target, _mailbox_id, wait_id, run_id) =
        seed_persisted_boot_wait("boot-wait-codex-fast-reject", false, false, false);
    let boot = boot_before_listen(temp.path());

    // Attach a live shared Codex runtime on `target` in unresolved Fast mode so
    // boot-deferred workflow delivery (`deliver_boot_workflow_turn_dispatch`)
    // registers `in_flight_boot_workflow_retries`, returns `Scheduled`, and
    // settles the worker refusal through `settle_in_flight_boot_workflow_retry`.
    let (runtime, input_rx, process) = test_shared_codex_runtime("boot-wait-codex-fast");
    let (settled_tx, settled_rx) = mpsc::channel();
    {
        let mut inner = boot.state.inner.lock().unwrap();
        inner.test_boot_workflow_retry_settled_tx = Some(settled_tx);
        inner.test_codex_model_discovery_wait_without_timeout = true;
        let index = inner.find_session_index(&target).unwrap();
        let record = &mut inner.sessions[index];
        record.session.agent = Agent::Codex;
        record.session.model = "catalog-model".to_owned();
        record.session.codex_fast_mode = true;
        record.session.model_options.clear();
        record.runtime = SessionRuntime::Codex(CodexRuntimeHandle {
            runtime_id: runtime.runtime_id.clone(),
            input_tx: runtime.input_tx.clone(),
            process,
            shared_session: Some(SharedCodexSessionHandle {
                runtime: runtime.clone(),
                session_id: target.clone(),
            }),
        });
        boot.state.commit_locked(&mut inner).unwrap();
    }

    // Seed the pre-boot workflow prompt during the boot window before post-listen boot runs.
    let original_wait_prompt_id =
        seed_pre_boot_queued_workflow_prompt(&boot.state, &target, &wait_id, &run_id, true);
    {
        let inner = boot.state.inner.lock().unwrap();
        assert!(!inner.boot_queue_predecessors_ready);
        assert!(inner.test_run_waits.is_empty());
        let record = &inner.sessions[inner.find_session_index(&target).unwrap()];
        assert_eq!(record.queued_prompts.len(), 1);
        assert_eq!(
            record.queued_prompts[0].pending_prompt.id,
            original_wait_prompt_id
        );
    }

    // Post-listen boot replays the boot-deferred workflow prompt through
    // `deliver_boot_workflow_turn_dispatch`, which schedules Fast discovery.
    boot.state
        .run_post_listen_boot()
        .expect("post-listen boot completes");

    let CodexRuntimeCommand::RefreshModelList { response_tx } =
        phase_sync::receive(&input_rx, "scheduled Fast worker queries model/list")
    else {
        panic!("expected Fast RefreshModelList command");
    };
    response_tx
        .send(Err("model/list unavailable".to_owned()))
        .expect("deliver Fast discovery refusal");

    let (settled_session, _settled_generation) = phase_sync::receive(
        &settled_rx,
        "scheduled Codex Fast worker settles rejection and requeues wait",
    );
    assert_eq!(settled_session, target);
    let (requeued_id, requeued_text) = {
        let inner = boot.state.inner.lock().unwrap();
        let record = &inner.sessions[inner.find_session_index(&target).unwrap()];
        assert_eq!(record.session.status, SessionStatus::Error);
        assert!(record.in_flight_boot_workflow_retries.is_empty());
        assert_eq!(record.queued_prompts.len(), 1);
        (
            record.queued_prompts[0].pending_prompt.id.clone(),
            record.queued_prompts[0].pending_prompt.text.clone(),
        )
    };
    assert_ne!(requeued_id, original_wait_prompt_id);
    assert!(requeued_text.contains(&wait_id));
    assert!(requeued_text.contains(&run_id));
    assert!(matches!(
        input_rx.try_recv(),
        Err(mpsc::TryRecvError::Empty)
    ));

    // Switch back to Standard mode and resume: the preserved settled wait
    // delivers once with zero duplicates.
    {
        let mut inner = boot.state.inner.lock().unwrap();
        let index = inner.find_session_index(&target).unwrap();
        let record = &mut inner.sessions[index];
        record.session.codex_fast_mode = false;
        record.runtime = SessionRuntime::None;
    }
    let (healthy_runtime, healthy_prompts) =
        test_acp_runtime_handle(AcpAgent::Cursor, "boot-wait-codex-fast-retry");
    {
        let mut inner = boot.state.inner.lock().unwrap();
        let index = inner.find_session_index(&target).unwrap();
        inner.sessions[index].session.agent = Agent::Cursor;
    }
    boot.state
        .install_test_acp_runtime_override(AcpAgent::Cursor, healthy_runtime);
    boot.state.dispatch_orphaned_workflow_prompts();

    let AcpRuntimeCommand::Prompt(wait_turn) = phase_sync::receive(
        &healthy_prompts,
        "requeued settled wait delivers once after Fast rejection",
    ) else {
        panic!("expected requeued wait turn");
    };
    assert!(wait_turn.prompt.contains(&wait_id));
    assert!(wait_turn.prompt.contains(&run_id));
    finish_active_session_turn(&boot.state, &target);
    boot.state.dispatch_orphaned_workflow_prompts();
    assert!(healthy_prompts.try_recv().is_err());
}

#[test]
fn third_human_send_before_boot_readiness_defers_older_queued_human_behind_unread_mail() {
    let (temp, _project_root, target, mailbox_id, _wait_id, _run_id) =
        seed_persisted_boot_wait("third-human-send-boot-order", true, false, false);
    let mailbox_id = mailbox_id.expect("unread mailbox seeded");
    let boot = boot_before_listen(temp.path());
    let (runtime, prompts) = test_acp_runtime_handle(AcpAgent::Cursor, "third-human-boot-order");
    boot.state
        .install_test_acp_runtime_override(AcpAgent::Cursor, runtime);
    boot.state
        .load_delegation_inventory_after_listen()
        .expect("inventory loads");

    // 1. First direct Human send into an empty queue starts immediately even
    //    while boot predecessors are still unready.
    let dispatch_h1 = match boot
        .state
        .dispatch_human_turn(&target, human_send_request("First empty-queue Human turn"))
        .expect("H1 dispatches")
    {
        DispatchTurnResult::Dispatched(d) | DispatchTurnResult::DispatchedAfterQueue(d) => d,
        DispatchTurnResult::Queued => panic!("empty-queue H1 should start immediately"),
    };
    assert!(matches!(
        deliver_turn_dispatch(&boot.state, dispatch_h1),
        TurnDispatchDeliveryOutcome::Delivered
    ));
    let AcpRuntimeCommand::Prompt(h1_turn) = phase_sync::receive(&prompts, "H1 starts") else {
        panic!("expected H1 prompt");
    };
    assert!(h1_turn.prompt.contains("First empty-queue Human turn"));

    // 2. Second Human send queues while H1 is Active, then H1 finishes before
    //    boot readiness — H2 must defer until boot materializes unread mail.
    let h2_result = boot
        .state
        .dispatch_human_turn(&target, human_send_request("Second queued Human prompt"))
        .expect("H2 queues behind Active H1");
    assert!(matches!(h2_result, DispatchTurnResult::Queued));
    finish_active_session_turn(&boot.state, &target);
    assert!(
        prompts.try_recv().is_err(),
        "H2 must defer behind unmaterialized unread mailbox"
    );

    // 3. A third Human send while boot is still unready must NOT promote the
    //    older queued H2 ahead of unread mailbox work.
    let h3_result = boot
        .state
        .dispatch_human_turn(&target, human_send_request("Third Human send during boot"))
        .expect("H3 queues behind deferred H2");
    assert!(
        matches!(h3_result, DispatchTurnResult::Queued),
        "third Human send must defer older H2 until boot readiness"
    );
    assert!(
        prompts.try_recv().is_err(),
        "neither H2 nor H3 may overtake unread mail before post-listen boot"
    );

    // 4. Once post-listen boot runs, unread mail runs Turn 1, then H2, then H3.
    boot.state
        .run_post_listen_boot()
        .expect("post-listen boot completes");

    let AcpRuntimeCommand::Prompt(turn_1) =
        phase_sync::receive(&prompts, "unread mailbox runs first after boot")
    else {
        panic!("expected mailbox turn first");
    };
    assert!(turn_1.prompt.contains(&mailbox_id));
    finish_active_session_turn(&boot.state, &target);

    let AcpRuntimeCommand::Prompt(turn_2) =
        phase_sync::receive(&prompts, "deferred H2 runs second after mailbox")
    else {
        panic!("expected H2 turn second");
    };
    assert!(turn_2.prompt.contains("Second queued Human prompt"));
    finish_active_session_turn(&boot.state, &target);

    let AcpRuntimeCommand::Prompt(turn_3) =
        phase_sync::receive(&prompts, "H3 runs third in FIFO order")
    else {
        panic!("expected H3 turn third");
    };
    assert!(turn_3.prompt.contains("Third Human send during boot"));
    finish_active_session_turn(&boot.state, &target);
    assert!(prompts.try_recv().is_err());
}

#[test]
fn due_provider_capacity_retry_waits_for_boot_readiness_without_cancelling() {
    let (temp, _project_root, target, _mailbox_id, _wait_id, _run_id) =
        seed_persisted_boot_wait("capacity-retry-waits-for-boot", false, true, true);
    let boot = boot_before_listen(temp.path());
    let (runtime, _input_rx, process) = test_shared_codex_runtime("capacity-retry-boot");
    let now = chrono::Utc::now();
    {
        let mut inner = boot.state.inner.lock().unwrap();
        let index = inner.find_session_index(&target).unwrap();
        let record = &mut inner.sessions[index];
        record.session.agent = Agent::Codex;
        record.session.status = SessionStatus::Error;
        record.runtime = SessionRuntime::Codex(CodexRuntimeHandle {
            runtime_id: runtime.runtime_id.clone(),
            input_tx: runtime.input_tx.clone(),
            process,
            shared_session: Some(SharedCodexSessionHandle {
                runtime: runtime.clone(),
                session_id: target.clone(),
            }),
        });
        let settings = provider_capacity_settings(record);
        record.provider_capacity_retry = Some(ProviderCapacityRetry {
            server_instance: boot.state.server_instance_id.clone(),
            generation: record.active_turn_generation,
            stop_generation: record.runtime_stop_generation,
            pause_epoch: record.auto_dispatch_pause_epoch,
            runtime_id: runtime.runtime_id.clone(),
            settings,
            attempts: 0,
            due_at: Some((now - chrono::Duration::seconds(5)).to_rfc3339()),
            recovering: false,
            dispatched: false,
            saved: true,
            nonce: "capacity-boot-nonce".to_owned(),
            original_preview: "Capacity paused".to_owned(),
            fence: None,
        });
        boot.state.commit_locked(&mut inner).unwrap();
    }

    // While `!boot_queue_predecessors_ready`, a due capacity retry tick skips
    // completely without charging an attempt, running ownership cleanup on
    // settings drift, or cancelling the persisted retry.
    boot.state.provider_capacity_retry_tick(now);
    {
        let mut inner = boot.state.inner.lock().unwrap();
        let index = inner.find_session_index(&target).unwrap();
        let record = &inner.sessions[index];
        let retry = record
            .provider_capacity_retry
            .as_ref()
            .expect("capacity retry must not be cancelled during boot window");
        assert_eq!(retry.attempts, 0);
        assert!(!retry.recovering);
        assert!(!retry.dispatched);
        // Simulate a pre-boot model change that would invalidate retry.settings
        // if ownership cleanup ran before boot readiness.
        let original_model = inner.sessions[index].session.model.clone();
        inner.sessions[index].session.model = "pre-boot-temp-model".to_owned();
        drop(inner);

        boot.state.provider_capacity_retry_tick(now);
        let mut inner = boot.state.inner.lock().unwrap();
        assert!(
            inner.sessions[index].provider_capacity_retry.is_some(),
            "pre-boot tick must not clear retry before boot_queue_predecessors_ready"
        );
        inner.sessions[index].session.model = original_model;
    }

    // Once boot readiness flips true, the very next tick charges attempt 1.
    {
        let mut inner = boot.state.inner.lock().unwrap();
        inner.boot_queue_predecessors_ready = true;
    }
    boot.state.provider_capacity_retry_tick(now);
    {
        let inner = boot.state.inner.lock().unwrap();
        let record = &inner.sessions[inner.find_session_index(&target).unwrap()];
        let retry = record
            .provider_capacity_retry
            .as_ref()
            .expect("capacity retry stays active while charging attempt 1");
        assert_eq!(retry.attempts, 1);
        assert!(retry.recovering);
    }
}

#[test]
fn boot_deferred_federation_wake_cancellation_leaves_dormant_successor_and_unrelated_mail_untouched()
 {
    for cancel_carrier_before_boot in [true, false] {
        let label = if cancel_carrier_before_boot {
            "boot-fed-wake-cancel"
        } else {
            "boot-fed-wake-intact"
        };
        let (temp, _project_root, target, _mailbox_id, _wait_id, _run_id) =
            seed_persisted_boot_wait(label, cancel_carrier_before_boot, false, false);
        let boot = boot_before_listen(temp.path());
        let (runtime, prompts) = test_acp_runtime_handle(AcpAgent::Cursor, label);
        boot.state
            .install_test_acp_runtime_override(AcpAgent::Cursor, runtime);

        // Seed `[User(federation op carrier), User(dormant successor)]`
        // with a matching enrolled satellite authority + federation receipt and
        // capture an exact `FederationExecutorLiveOwner`.
        let central_identity = FederationHostIdentity {
            host_id: "11111111-1111-4111-8111-111111111111".to_owned(),
            host_generation: 1,
        };
        let mut peer_record = federation_registry::peer(8787);
        peer_record.identity = central_identity.clone();
        peer_record.enrollment_generation = 1;
        peer_record.membership = FederationMembershipState::Active;
        let (carrier_prompt_id, operation, live_owner) = {
            let mut inner = boot.state.inner.lock().unwrap();
            let local_identity = inner
                .federation
                .local
                .clone()
                .expect("boot state has local federation identity");
            inner.preferences.federation.enabled = true;
            inner.preferences.federation.role = FederationRole::Satellite;
            inner.preferences.federation.central = Some(central_identity.clone());
            inner.federation_durable = true;
            inner.federation_continuity_lost = false;
            inner.federation.admission_quarantine = None;
            inner
                .federation
                .peers
                .insert(central_identity.host_id.clone(), peer_record);
            let index = inner.find_session_index(&target).unwrap();
            let user_prompt_id = inner.next_message_id();
            let operation = FederationExecutorOperation {
                central_host_id: central_identity.host_id.clone(),
                central_epoch: central_identity.host_generation,
                operation_key: format!("op-{label}"),
                target_host_id: local_identity.host_id,
                enrollment_generation: 1,
                session_id: target.clone(),
                creation_id: "creation-boot-test".to_owned(),
                placement_generation: 1,
                command_kind: "wake".to_owned(),
                payload: "Remote federation wake carrier".to_owned(),
            };
            let carrier_prompt_id = operation.queue_identity();
            let record = inner.session_mut_by_index(index).unwrap();
            record.federation_mailbox_binding = Some(operation.mailbox_binding());
            let queued = QueuedPromptRecord {
                engram_ordinary_handoff: false,
                engram_waiting: false,
                promoted_message_index: None,
                promotion_disposition_known: true,
                engram_bind: None,
                engram_evaluate: None,
                engram_interrupted: false,
                source: QueuedPromptSource::User,
                attachments: Vec::new(),
                pending_prompt: PendingPrompt {
                    engram_interrupted: false,
                    is_engram_retained: false,
                    attachments: Vec::new(),
                    id: carrier_prompt_id.clone(),
                    timestamp: stamp_now(),
                    text: "Remote federation wake carrier".to_owned(),
                    expanded_text: None,
                    source: None,
                },
            };
            record.queued_prompts.push_back(queued);
            record.prompt_deliveries.insert_mut(
                carrier_prompt_id.clone(),
                PromptDelivery {
                    remote_prompt: None,
                    federation_operation: Some(operation.clone()),
                    federation_handoff_started: false,
                    disposition: PromptDeliveryDisposition::Pending,
                    attempt: 0,
                    write_ahead: "wa-fed-boot".to_owned(),
                    sequence: 1,
                    message_id: None,
                    turn_generation: None,
                    attempt_key: None,
                    reason: None,
                    entry: None,
                    write_ahead_acknowledged: true,
                    resume: None,
                    runtime_write: PromptRuntimeWrite::default(),
                    wait_resume: None,
                },
            );
            queue_prompt_on_record_with_source(
                record,
                PendingPrompt {
                    engram_interrupted: false,
                    is_engram_retained: false,
                    attachments: Vec::new(),
                    id: user_prompt_id,
                    timestamp: stamp_now(),
                    text: "Dormant user behind federation wake".to_owned(),
                    expanded_text: None,
                    source: None,
                },
                Vec::new(),
                QueuedPromptSource::User,
            );
            sync_pending_prompts(record);
            boot.state.commit_locked(&mut inner).unwrap();
            let record = &inner.sessions[index];
            let owner = FederationExecutorLiveOwner {
                queue: QueuedTurnOwner::capture(record).expect("capture federation queue owner"),
                operation: operation.clone(),
                stop_generation: record.runtime_stop_generation,
                pause_epoch: record.auto_dispatch_pause_epoch,
                signal: Arc::new(FederationExecutorWakeSignal::default()),
            };
            (carrier_prompt_id, operation, owner)
        };
        boot.state
            .mailbox_store
            .admit_federation_executor_operation(&operation, || Ok(()))
            .expect("admit remote federation operation into mailbox store");

        let deferred = boot
            .state
            .dispatch_next_queued_turn_for_federation_wake(&target, live_owner)
            .expect("federation wake defers cleanly during boot");
        assert!(deferred.is_none());
        assert!(prompts.try_recv().is_err());

        if cancel_carrier_before_boot {
            boot.state
                .cancel_queued_prompt(&target, &carrier_prompt_id)
                .expect("cancel remote federation carrier before boot release");
        }

        boot.state
            .run_post_listen_boot()
            .expect("post-listen boot completes");

        if cancel_carrier_before_boot {
            assert!(
                prompts.try_recv().is_err(),
                "cancelling a boot-deferred federation wake must not wake dormant User or distinct recovered local mail"
            );
        } else {
            let AcpRuntimeCommand::Prompt(turn_1) = phase_sync::receive(
                &prompts,
                "intact boot-deferred federation wake replays at boot release",
            ) else {
                panic!("expected federation wake turn first");
            };
            assert!(turn_1.prompt.contains("Remote federation wake carrier"));
            finish_active_session_turn(&boot.state, &target);

            let AcpRuntimeCommand::Prompt(turn_2) = phase_sync::receive(
                &prompts,
                "queued User successor runs after federation wake finishes",
            ) else {
                panic!("expected User successor turn second");
            };
            assert!(
                turn_2
                    .prompt
                    .contains("Dormant user behind federation wake")
            );
            finish_active_session_turn(&boot.state, &target);
            assert!(prompts.try_recv().is_err());
        }
    }
}

#[test]
fn discarding_deferred_stop_turn_handoff_clears_in_flight_boot_workflow_retry() {
    let (temp, _project_root, target, _mailbox_id, _wait_id, _run_id) =
        seed_persisted_boot_wait("stop-discard-clears-boot-retry", false, false, false);
    let boot = boot_before_listen(temp.path());
    let (runtime, _prompts) = test_acp_runtime_handle(AcpAgent::Cursor, "stop-discard-retry");
    let dispatch = TurnDispatch::PersistentAcp {
        human_prompt_id: None,
        federation_handoff: None,
        active_turn_generation: 7,
        opening_prompt: None,
        command: AcpPromptCommand {
            cwd: String::new(),
            cursor_mode: None,
            model: String::new(),
            opencode_effort: None,
            opencode_mode: None,
            prompt: "Queued wait".to_owned(),
            resume_session_id: None,
        },
        mailbox_notification: None,
        runtime_token: RuntimeToken::Acp(runtime.runtime_id.clone()),
        sender: runtime.input_tx.clone(),
        session_id: target.clone(),
        turn_lifecycle: runtime.turn_lifecycle.clone(),
    };
    let mut inner = boot.state.inner.lock().unwrap();
    let index = inner.find_session_index(&target).unwrap();
    let record = &mut inner.sessions[index];
    record.in_flight_boot_workflow_retries.insert(
        7,
        crate::turn::InFlightBootWorkflowRetry::Workflow(QueuedPromptRecord {
            engram_ordinary_handoff: false,
            engram_waiting: false,
            promoted_message_index: None,
            promotion_disposition_known: true,
            engram_bind: None,
            engram_evaluate: None,
            engram_interrupted: false,
            source: QueuedPromptSource::Orchestrator,
            attachments: Vec::new(),
            pending_prompt: PendingPrompt {
                engram_interrupted: false,
                is_engram_retained: false,
                attachments: Vec::new(),
                id: "msg-stop-discard".to_owned(),
                timestamp: stamp_now(),
                text: "Queued wait".to_owned(),
                expanded_text: None,
                source: None,
            },
        }),
    );
    record
        .deferred_stop_callbacks
        .push(DeferredStopCallback::TurnHandoff {
            active_turn_generation: 7,
            dispatch: DeferredTurnHandoff(Arc::new(Mutex::new(Some(dispatch)))),
        });
    discard_deferred_stop_callbacks(record);
    assert!(
        record.in_flight_boot_workflow_retries.is_empty(),
        "discarding a parked TurnHandoff must retire its in-flight boot retry marker without restoring it"
    );
    assert!(record.queued_prompts.is_empty());
}

#[test]
fn boot_owned_replay_survives_mailbox_ack_rewrite_without_stranding_attached_wait() {
    for ack_after_capture in [false, true] {
        let label = if ack_after_capture {
            "owned-replay-concurrent-ack-attached-wait"
        } else {
            "owned-replay-prerevalidate-ack-attached-wait"
        };
        let (temp, _project_root, target, mailbox_id, wait_id, run_id) =
            seed_persisted_boot_wait(label, true, false, false);
        let mailbox_id = mailbox_id.expect("unread mailbox");
        let boot = boot_before_listen(temp.path());
        boot.state
            .load_delegation_inventory_observed(|_| {})
            .expect("load inventory");

        // Attach a live idle runtime so `dispatch_orphaned_workflow_prompts`
        // skips this session and only `BootDeferredOrdinaryWake::Owned` can
        // drive the queue at boot release.
        let (runtime, prompts) = test_acp_runtime_handle(AcpAgent::Cursor, label);
        {
            let mut inner = boot.state.inner.lock().unwrap();
            let index = inner.find_session_index(&target).unwrap();
            inner.sessions[index].runtime = SessionRuntime::Acp(runtime);
            inner.sessions[index].session.status = SessionStatus::Idle;
        }

        // Seed the persisted pre-boot workflow prompt and record
        // `BootDeferredOrdinaryWake::Owned`.
        let _ = seed_pre_boot_queued_workflow_prompt(&boot.state, &target, &wait_id, &run_id, true);
        assert!(prompts.try_recv().is_err());

        // Materialize the older unread mailbox wake ahead of the wait, matching
        // post-listen boot order, and release boot readiness.
        boot.state.reconcile_unread_mailbox_wakeups_after_boot();
        let deferred = boot
            .state
            .release_boot_queue_predecessors_and_wake_continuations();

        let page = boot
            .state
            .mailbox_store
            .read_range(&target, &mailbox_id, None, 1)
            .expect("issue mailbox read receipt before ACK");
        assert_eq!(page.messages.len(), 1);
        let msg_seq = page.messages[0].sequence;

        if ack_after_capture {
            // Interleave an ordinary ACK right after Owned replay captures the
            // leading mailbox head, rewriting that wake into a continuation
            // while the exact settled wait stays queued behind it.
            let state_for_hook = boot.state.clone();
            let target_for_hook = target.clone();
            let mailbox_for_hook = mailbox_id.clone();
            TEST_CARRIER_BOUND_WAKE_AFTER_CAPTURE.with(|slot| {
                slot.replace(Some(Arc::new(move || {
                    state_for_hook
                        .acknowledge_mailbox_and_refresh_covered_wakeups(
                            &target_for_hook,
                            &mailbox_for_hook,
                            page.processed_through,
                            msg_seq,
                        )
                        .expect("acknowledge leading mailbox wake after capture");
                })));
            });
        } else {
            // Acknowledge directly in the store before replay runs so the
            // queued wake still carries its pre-ACK intent until pre-capture
            // revalidation rewrites it into a continuation.
            boot.state
                .mailbox_store
                .acknowledge(&target, &mailbox_id, page.processed_through, msg_seq)
                .expect("acknowledge leading mailbox wake in store before replay");
        }

        boot.state
            .dispatch_boot_deferred_ordinary_wakes(deferred, &HashSet::new());

        // Turn 1: the rewritten mailbox continuation must start instead of
        // stranding both the continuation and the settled wait.
        let AcpRuntimeCommand::Prompt(turn_1) = phase_sync::receive(
            &prompts,
            "rewritten mailbox continuation starts on attached runtime",
        ) else {
            panic!("expected mailbox continuation turn first");
        };
        assert!(
            turn_1.prompt.contains("already acknowledged")
                || turn_1.prompt.contains("Nothing is unread"),
            "expected rewritten continuation text, got: {}",
            turn_1.prompt
        );
        finish_active_session_turn(&boot.state, &target);

        // Turn 2: the exact settled test-run wait prompt runs once after the
        // mailbox continuation finishes.
        let AcpRuntimeCommand::Prompt(turn_2) = phase_sync::receive(
            &prompts,
            "settled wait runs after rewritten mailbox continuation finishes",
        ) else {
            panic!("expected settled test-run wait turn second");
        };
        assert!(turn_2.prompt.contains(&wait_id));
        assert!(turn_2.prompt.contains(&run_id));
        finish_active_session_turn(&boot.state, &target);
        assert!(prompts.try_recv().is_err());
    }
}

#[test]
fn post_boot_settled_test_run_wait_cancelled_before_dispatch_never_wakes_dormant_mailbox() {
    for cancel_wait_before_dispatch in [true, false] {
        let label = if cancel_wait_before_dispatch {
            "post-boot-wait-cancelled-dormant-mail"
        } else {
            "post-boot-wait-intact-dormant-mail"
        };
        let (temp, _project_root, target, _mailbox_id, wait_id, run_id) =
            seed_persisted_boot_wait(label, true, false, false);
        let boot = boot_before_listen(temp.path());
        boot.state
            .load_delegation_inventory_observed(|_| {})
            .expect("load inventory");

        // Attach a live idle runtime and complete boot readiness with a dormant
        // recovered mailbox wake already queued ahead of any wait prompt.
        let (runtime, prompts) = test_acp_runtime_handle(AcpAgent::Cursor, label);
        {
            let mut inner = boot.state.inner.lock().unwrap();
            let index = inner.find_session_index(&target).unwrap();
            inner.sessions[index].runtime = SessionRuntime::Acp(runtime);
            inner.sessions[index].session.status = SessionStatus::Idle;
        }
        boot.state.reconcile_unread_mailbox_wakeups_after_boot();
        let _ = boot
            .state
            .release_boot_queue_predecessors_and_wake_continuations();
        assert!(
            prompts.try_recv().is_err(),
            "dormant recovered mailbox wake stays idle before any activation"
        );

        let initial_generation = {
            let inner = boot.state.inner.lock().unwrap();
            let index = inner.find_session_index(&target).unwrap();
            assert_eq!(inner.sessions[index].queued_prompts.len(), 1);
            assert!(inner.sessions[index].queued_prompts[0].source.is_mailbox());
            inner.sessions[index].active_turn_generation
        };

        if cancel_wait_before_dispatch {
            let state_for_hook = boot.state.clone();
            let target_for_hook = target.clone();
            let wait_for_hook = wait_id.clone();
            TEST_BEFORE_TEST_RUN_WAIT_DISPATCH.with(|slot| {
                slot.replace(Some(Arc::new(move || {
                    let wait_prompt_id = {
                        let inner = state_for_hook.inner.lock().unwrap();
                        let index = inner.find_session_index(&target_for_hook).unwrap();
                        inner.sessions[index]
                            .queued_prompts
                            .iter()
                            .find(|queued| {
                                queued.source == QueuedPromptSource::Orchestrator
                                    && queued.pending_prompt.text.contains(&wait_for_hook)
                            })
                            .expect("enqueued wait prompt present before dispatch")
                            .pending_prompt
                            .id
                            .clone()
                    };
                    state_for_hook
                        .cancel_queued_prompt(&target_for_hook, &wait_prompt_id)
                        .expect("cancel settled wait prompt before dispatch");
                })));
            });
        }

        boot.state
            .refresh_test_runs_with(&|_, _| false, &|inner, event| {
                boot.state.publish_delta_locked(inner, event.clone())
            });
        let refresh = boot.state.refresh_test_run_waits();
        assert!(refresh.revision.is_some());

        if cancel_wait_before_dispatch {
            assert!(
                prompts.try_recv().is_err(),
                "cancelling a settled test-run wait before dispatch must not wake the dormant leading mailbox head"
            );
            let inner = boot.state.inner.lock().unwrap();
            let index = inner.find_session_index(&target).unwrap();
            let record = &inner.sessions[index];
            assert_eq!(record.active_turn_generation, initial_generation);
            assert_eq!(record.session.status, SessionStatus::Idle);
            assert_eq!(record.queued_prompts.len(), 1);
            assert!(record.queued_prompts[0].source.is_mailbox());
        } else {
            let AcpRuntimeCommand::Prompt(turn_1) = phase_sync::receive(
                &prompts,
                "intact post-boot wait starts leading mailbox head first in FIFO order",
            ) else {
                panic!("expected leading mailbox turn first");
            };
            assert!(turn_1.prompt.contains("TermAl mailbox notification"));
            finish_active_session_turn(&boot.state, &target);

            let AcpRuntimeCommand::Prompt(turn_2) = phase_sync::receive(
                &prompts,
                "intact post-boot wait runs once after leading mailbox turn finishes",
            ) else {
                panic!("expected settled test-run wait turn second");
            };
            assert!(turn_2.prompt.contains(&wait_id));
            assert!(turn_2.prompt.contains(&run_id));
            finish_active_session_turn(&boot.state, &target);
            assert!(prompts.try_recv().is_err());
        }
    }
}
