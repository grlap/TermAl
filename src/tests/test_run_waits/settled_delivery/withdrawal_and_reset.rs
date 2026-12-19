//! Boot row-ACK one-shot retry, stale retry guards, public Stop promotion
//! retirement, Cancel and pre-boot withdrawal barriers, separate-refresh live
//! attempt recognition, and completed-reset cleanup fence tests.
//!
//! Owns these tests only; shared fixtures live in `super` (`settled_delivery.rs`).

use super::*;

#[test]
fn boot_row_ack_leading_mailbox_shares_one_shot_retry_with_orphan_and_skips_ordinary_or_replacement()
 {
    // Part A: Boot recovery restores leading M ahead of settled wait W on an
    // attached idle Codex runtime in Fast mode. W's row ACK promotes M into
    // Scheduled Fast discovery; orphan pass runs while M is Active; then Fast
    // refuses M -> single bounded retry delivers M and then W once.
    {
        let (temp, _project_root, target, mailbox_id, wait_id, run_id) =
            seed_persisted_boot_wait("boot-row-ack-fast-retry", true, false, false);
        let mailbox_id = mailbox_id.expect("unread mailbox seeded");
        let boot = boot_before_listen(temp.path());

        let (runtime, input_rx, process) = test_shared_codex_runtime("boot-row-ack-fast");
        install_single_wire_codex_fixture(&boot.state, Some(runtime.clone()));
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

        // Trigger pre-boot test-run scan + wait refresh so `request_recovered_wait_rows()`
        // runs `refresh_test_run_waits_for_boot_recovery()` on the attached idle runtime
        // during post-listen boot and W's row ACK promotes M via
        // `dispatch_wait_behind_predecessor_target`.
        boot.state
            .refresh_test_runs_with(&|_, _| false, &|inner, event| {
                boot.state.publish_delta_locked(inner, event.clone())
            });
        boot.state.refresh_test_run_waits();
        boot.state
            .run_post_listen_boot()
            .expect("post-listen boot completes");

        let CodexRuntimeCommand::RefreshModelList { response_tx } = phase_sync::receive(
            &input_rx,
            "boot row-ACK of W promotes leading M into Scheduled Fast discovery",
        ) else {
            panic!("expected RefreshModelList for leading mailbox M");
        };
        {
            let mut inner = boot.state.inner.lock().unwrap();
            let index = inner.find_session_index(&target).unwrap();
            inner.sessions[index].session.codex_fast_mode = false;
        }
        response_tx
            .send(Err("model/list unavailable".to_owned()))
            .expect("deliver scheduled Fast refusal for M");

        let (settled_session, _gen) = phase_sync::receive(
            &settled_rx,
            "boot row-ACK LeadingMailbox settlement runs one-shot retry",
        );
        assert_eq!(settled_session, target);

        let CodexRuntimeCommand::Prompt { command, .. } = phase_sync::receive(
            &input_rx,
            "one-shot retry delivers leading mailbox M after boot row-ACK refusal",
        ) else {
            panic!("expected retried mailbox prompt");
        };
        assert!(command.prompt.contains(&mailbox_id));

        finish_active_session_turn(&boot.state, &target);
        let CodexRuntimeCommand::Prompt { command, .. } = phase_sync::receive(
            &input_rx,
            "settled wait W runs immediately after retried mailbox M completes",
        ) else {
            panic!("expected settled wait prompt");
        };
        assert!(command.prompt.contains(&wait_id));
        assert!(command.prompt.contains(&run_id));
        finish_active_session_turn(&boot.state, &target);
        assert!(matches!(
            input_rx.try_recv(),
            Err(mpsc::TryRecvError::Empty)
        ));
        boot.state.shutdown_persist_blocking();
    }

    // Part B: No budget renewal & exact arbitration — while attempt 1 holds
    // `Reserved`, an orphan scan cannot race; if the single retry ALSO fails
    // into Error, attempt 2 settles via `phase_sync` without a 3rd attempt,
    // subsequent orphan scans stay blocked, and explicit Resume still delivers
    // M then W cleanly.
    {
        let (temp, _project_root, target, mailbox_id, wait_id, run_id) =
            seed_persisted_boot_wait("boot-row-ack-no-renewal", true, false, false);
        let mailbox_id = mailbox_id.expect("unread mailbox seeded");
        let boot = boot_before_listen(temp.path());

        let (runtime, input_rx, process) = test_shared_codex_runtime("boot-row-ack-no-renewal");
        install_single_wire_codex_fixture(&boot.state, Some(runtime.clone()));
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

        boot.state
            .refresh_test_runs_with(&|_, _| false, &|inner, event| {
                boot.state.publish_delta_locked(inner, event.clone())
            });
        boot.state.refresh_test_run_waits();
        boot.state
            .run_post_listen_boot()
            .expect("post-listen boot completes");

        // Refuse attempt 1 (initial boot row-ACK promotion) -> triggers 1 retry.
        let CodexRuntimeCommand::RefreshModelList { response_tx: tx1 } =
            phase_sync::receive(&input_rx, "attempt 1 RefreshModelList")
        else {
            panic!("expected attempt 1 RefreshModelList");
        };
        {
            let inner = boot.state.inner.lock().unwrap();
            let record = &inner.sessions[inner.find_session_index(&target).unwrap()];
            assert!(
                matches!(
                    record.boot_leading_mailbox_retry,
                    crate::turn::BootLeadingMailboxRetryState::Reserved { .. }
                ),
                "in-flight boot leading mailbox must hold Reserved arbitration state"
            );
            assert!(!record.orphan_error_recovery_eligible);
        }
        assert!(
            boot.state
                .dispatch_orphaned_workflow_prompts_returning_attempted()
                .is_empty()
        );
        tx1.send(Err("attempt 1 unavailable".to_owned())).unwrap();
        let (settled_s1, gen1) =
            phase_sync::receive(&settled_rx, "attempt 1 settles and starts single retry");
        assert_eq!(settled_s1, target);

        // Refuse attempt 2 (the single retry) -> MUST NOT trigger a 3rd attempt.
        let CodexRuntimeCommand::RefreshModelList { response_tx: tx2 } =
            phase_sync::receive(&input_rx, "attempt 2 RefreshModelList (single retry)")
        else {
            panic!("expected attempt 2 RefreshModelList");
        };
        tx2.send(Err("attempt 2 unavailable".to_owned())).unwrap();
        let (settled_s2, gen_after_retry) = phase_sync::receive(
            &settled_rx,
            "attempt 2 refusal settles via settle_in_flight_boot_workflow_retry without a 3rd attempt",
        );
        assert_eq!(settled_s2, target);
        assert!(gen_after_retry > gen1);
        assert!(matches!(
            input_rx.try_recv(),
            Err(mpsc::TryRecvError::Empty)
        ));

        // Even if orphan pass runs again in the same boot, budget is Spent.
        let attempted = boot
            .state
            .dispatch_orphaned_workflow_prompts_returning_attempted();
        assert!(attempted.is_empty());
        assert!(matches!(
            input_rx.try_recv(),
            Err(mpsc::TryRecvError::Empty)
        ));
        {
            let mut inner = boot.state.inner.lock().unwrap();
            let index = inner.find_session_index(&target).unwrap();
            let record = &mut inner.sessions[index];
            assert_eq!(record.session.status, SessionStatus::Error);
            assert_eq!(record.active_turn_generation, gen_after_retry);
            assert_eq!(
                record.boot_leading_mailbox_retry,
                crate::turn::BootLeadingMailboxRetryState::Spent
            );
            assert!(!record.orphan_error_recovery_eligible);
            // Disable Fast mode and verify explicit Resume still delivers M -> W.
            record.session.codex_fast_mode = false;
        }
        let resumed = boot
            .state
            .dispatch_next_queued_turn_with_prompt(&target, true)
            .expect("explicit Resume succeeds after Spent budget")
            .expect("explicit Resume promotes M");
        let _ = deliver_turn_dispatch(&boot.state, resumed.dispatch);
        let CodexRuntimeCommand::Prompt { command, .. } =
            phase_sync::receive(&input_rx, "explicit Resume delivers M after 2nd refusal")
        else {
            panic!("expected resumed mailbox prompt");
        };
        assert!(command.prompt.contains(&mailbox_id));
        finish_active_session_turn(&boot.state, &target);
        let CodexRuntimeCommand::Prompt { command, .. } = phase_sync::receive(
            &input_rx,
            "wait W runs after explicitly resumed M completes",
        ) else {
            panic!("expected wait W prompt");
        };
        assert!(command.prompt.contains(&wait_id));
        assert!(command.prompt.contains(&run_id));
        finish_active_session_turn(&boot.state, &target);
        assert!(matches!(
            input_rx.try_recv(),
            Err(mpsc::TryRecvError::Empty)
        ));
        boot.state.shutdown_persist_blocking();
    }

    // Part B2: Orphan scan between `Error` and `settle_in_flight_boot_workflow_retry`
    // while `BootLeadingMailboxRetryState::Reserved` is held must NOT dispatch or
    // steal the retry; when settlement runs, the exact reservation owner transitions
    // `Reserved -> Spent` once and delivers M then W.
    {
        let (temp, _project_root, target, mailbox_id, wait_id, run_id) =
            seed_persisted_boot_wait("boot-row-ack-orphan-gap-reserved", true, false, false);
        let mailbox_id = mailbox_id.expect("unread mailbox seeded");
        let boot = boot_before_listen(temp.path());
        let (initial_runtime, _initial_prompts) =
            test_acp_runtime_handle(AcpAgent::Cursor, "orphan-gap-reserved-initial");
        boot.state
            .install_test_acp_runtime_override(AcpAgent::Cursor, initial_runtime);
        let _ = seed_pre_boot_queued_workflow_prompt(&boot.state, &target, &wait_id, &run_id, true);
        // Load inventory and materialize boot mailbox ahead of W without dispatching yet.
        boot.state
            .load_delegation_inventory_observed(|_| {})
            .expect("load delegation inventory");
        boot.state.reconcile_unread_mailbox_wakeups_after_boot();
        {
            let mut inner = boot.state.inner.lock().unwrap();
            inner.boot_queue_predecessors_ready = true;
            let index = inner.find_session_index(&target).unwrap();
            inner.sessions[index].session.status = SessionStatus::Idle;
            boot.state.commit_locked(&mut inner).unwrap();
        }
        let started = boot
            .state
            .start_orphaned_workflow_turn(&target)
            .expect("promote leading mailbox M")
            .expect("leading mailbox M started");
        assert!(
            started.queued.source.is_mailbox(),
            "expected leading mailbox M to be promoted first, got {:?}",
            started.queued.source
        );
        let turn_gen = started.dispatch.active_turn_generation();
        let (live_runtime, live_prompts) =
            test_acp_runtime_handle(AcpAgent::Cursor, "orphan-gap-reserved-live");
        boot.state
            .install_test_acp_runtime_override(AcpAgent::Cursor, live_runtime);
        {
            let mut inner = boot.state.inner.lock().unwrap();
            crate::turn::register_in_flight_boot_workflow_retry_locked(
                &mut inner,
                &target,
                &started.queued,
                started.is_named_root_continuation,
                turn_gen,
                true,
            );
            // Simulate proven-unsent rejection entering `SessionStatus::Error`
            // and restoring M at queue head BEFORE `settle_in_flight_boot_workflow_retry`.
            let index = inner.find_session_index(&target).unwrap();
            let record = inner.session_mut_by_index(index).unwrap();
            assert!(
                matches!(
                    record.boot_leading_mailbox_retry,
                    crate::turn::BootLeadingMailboxRetryState::Reserved { .. }
                ),
                "LeadingMailbox must be Reserved before settlement"
            );
            record.clear_runtime();
            record.session.status = SessionStatus::Error;
            record.queued_prompts.push_front(started.queued.clone());
            crate::session::sync_pending_prompts(record);
            boot.state.commit_locked(&mut inner).unwrap();
        }
        // Orphan scan in the exact Error-before-settlement gap must NOT run!
        let attempted = boot
            .state
            .dispatch_orphaned_workflow_prompts_returning_attempted();
        assert!(
            attempted.is_empty(),
            "orphan scan between Error and settlement must not steal a Reserved LeadingMailbox retry"
        );
        assert!(live_prompts.try_recv().is_err());

        // Now settlement runs for the exact reservation owner -> transitions
        // `Reserved -> Spent` once; even an orphan scan right before retry
        // promotion cannot steal the retry, and then M and W deliver once.
        struct HookGuard;
        impl Drop for HookGuard {
            fn drop(&mut self) {
                crate::turn::TEST_BEFORE_BOOT_MAILBOX_RETRY_PROMOTION
                    .with(|slot| *slot.borrow_mut() = None);
            }
        }
        let (gap_ran_tx, gap_ran_rx) = mpsc::channel();
        let state_gap = boot.state.clone();
        let _gap_guard = HookGuard;
        crate::turn::TEST_BEFORE_BOOT_MAILBOX_RETRY_PROMOTION.with(|slot| {
            *slot.borrow_mut() = Some(Arc::new(move || {
                let attempted = state_gap.dispatch_orphaned_workflow_prompts_returning_attempted();
                let _ = gap_ran_tx.send(attempted.is_empty());
            }));
        });
        boot.state
            .settle_in_flight_boot_workflow_retry(&target, turn_gen, true);
        let gap_empty = phase_sync::receive(
            &gap_ran_rx,
            "orphan scan in settlement->retry gap must run deterministically",
        );
        assert!(
            gap_empty,
            "orphan scan in settlement->retry gap must not steal the guarded LeadingMailbox retry"
        );
        let AcpRuntimeCommand::Prompt(mail_turn) =
            phase_sync::receive(&live_prompts, "exact reservation owner retries M once")
        else {
            panic!("expected mailbox prompt");
        };
        assert!(mail_turn.prompt.contains(&mailbox_id));
        {
            let inner = boot.state.inner.lock().unwrap();
            let record = &inner.sessions[inner.find_session_index(&target).unwrap()];
            assert_eq!(
                record.boot_leading_mailbox_retry,
                crate::turn::BootLeadingMailboxRetryState::Spent
            );
        }
        finish_active_session_turn(&boot.state, &target);
        let AcpRuntimeCommand::Prompt(wait_turn) =
            phase_sync::receive(&live_prompts, "wait W delivers after retried M")
        else {
            panic!("expected wait prompt");
        };
        assert!(wait_turn.prompt.contains(&wait_id));
        finish_active_session_turn(&boot.state, &target);
        assert!(live_prompts.try_recv().is_err());
        boot.state.shutdown_persist_blocking();
    }

    // Part C: Ordinary non-boot row-ACK dispatch receives ZERO boot retry,
    // synchronized deterministically on exact settlement callback completion.
    {
        let temp = TestTempRoot::create("ordinary-row-ack-no-boot-retry");
        let boot = boot_before_listen(temp.path());
        boot.state
            .run_post_listen_boot()
            .expect("post-listen boot completes");
        let target = create_cursor_session(&boot.state, "ordinary-codex-target");
        let sender = create_cursor_session(&boot.state, "ordinary-codex-sender");
        let (runtime, input_rx, process) = test_shared_codex_runtime("ordinary-row-ack");
        install_single_wire_codex_fixture(&boot.state, Some(runtime.clone()));
        let (settled_tx, settled_rx) = mpsc::channel();
        let appended = boot
            .state
            .mailbox_store
            .append(&MailboxAppendInput {
                sender_session_id: sender.clone(),
                sender_name: "Sender".to_owned(),
                target_session_id: target.clone(),
                target_name: "Target".to_owned(),
                body: "Ordinary mail".to_owned(),
                idempotency_key: "ordinary-row-ack-mail-1".to_owned(),
                topic: None,
                state_stamp: None,
            })
            .expect("append mailbox message");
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
        assert!(
            boot.state
                .queue_mailbox_wakeups_for_session(
                    &target,
                    vec![MailboxUnreadWakeup {
                        mailbox_id: appended.mailbox_id.clone(),
                        message_id: appended.message_id.clone(),
                        sequence: appended.sequence,
                        unread_count: 1,
                        sender_session_id: sender,
                        sender_name: "Sender".to_owned(),
                        topic: None,
                        typed_test_request: false,
                    }],
                    MailboxWakeupRecovery::NeverWoken,
                )
                .unwrap()
        );
        let (wait_id, nonce) =
            refresh_single_delegation_wait_for_session(&boot.state, &target, "ordinary-wait");
        boot.state
            .settle_queued_prompt_durability(&target, &wait_id, &nonce, Ok(()));
        let CodexRuntimeCommand::RefreshModelList { response_tx } =
            phase_sync::receive(&input_rx, "ordinary row-ACK schedules Fast discovery")
        else {
            panic!("expected RefreshModelList");
        };
        {
            let mut inner = boot.state.inner.lock().unwrap();
            let index = inner.find_session_index(&target).unwrap();
            inner.sessions[index].session.codex_fast_mode = false;
        }
        response_tx
            .send(Err("ordinary refusal".to_owned()))
            .unwrap();
        let (settled_session, _gen) = phase_sync::receive(
            &settled_rx,
            "ordinary Fast refusal completes settle_in_flight_boot_workflow_retry",
        );
        assert_eq!(settled_session, target);
        {
            let inner = boot.state.inner.lock().unwrap();
            let record = &inner.sessions[inner.find_session_index(&target).unwrap()];
            assert_eq!(record.session.status, SessionStatus::Error);
            assert!(!record.orphan_error_recovery_eligible);
        }
        assert!(
            matches!(input_rx.try_recv(), Err(mpsc::TryRecvError::Empty)),
            "ordinary non-boot row-ACK must not receive boot LeadingMailbox retry"
        );
        boot.state.shutdown_persist_blocking();
    }

    // Part D: Real store-backed replacement mailbox M2 (different identity from
    // boot-recovered M1) promoted by boot W's ACK receives ZERO boot retry, is
    // restored at queue head in Error, is ignored by orphan scans, and is still
    // cleanly delivered by explicit Resume (M2 -> W).
    {
        let fixture =
            seed_idle_acp_session_with_dormant_mailbox("boot-row-ack-replacement-no-retry");
        let sender_2 = create_cursor_session(&fixture.state, "replacement-sender-2");
        let (dead_runtime, dead_rx) = test_acp_runtime_handle(AcpAgent::Cursor, "dead-replacement");
        drop(dead_rx);
        let (live_runtime, live_prompts) =
            test_acp_runtime_handle(AcpAgent::Cursor, "live-replacement-check");
        fixture
            .state
            .install_test_acp_runtime_override(AcpAgent::Cursor, live_runtime);

        let (m1_id, wait_id, wait_nonce) = {
            let mut inner = fixture.state.inner.lock().unwrap();
            let index = inner.find_session_index(&fixture.target).unwrap();
            let m1_id = inner.sessions[index].queued_prompts[0]
                .pending_prompt
                .id
                .clone();
            inner.sessions[index].runtime = SessionRuntime::Acp(dead_runtime);
            let mut batch = crate::delegations::WaitRefreshBatchState::new();
            let mut rows = Vec::new();
            let wait_record = crate::tests::session_stop_idle_wait::seeded_delegation_wait(
                "wait-boot-replacement",
                &fixture.target,
            );
            let queued = crate::delegations::queue_native_wait_resume_in_batch_locked(
                &mut inner,
                &fixture.target,
                "Boot wait behind M1".to_owned(),
                crate::prompt_queue::wait_delivery::Source::Delegation(&wait_record),
                &mut rows,
                &mut batch,
                true,
            );
            batch.finish(&mut inner);
            let wait_id = queued.eligible_prompt_id.expect("wait queued");
            let wait_nonce = inner.sessions[index]
                .queued_prompt_durability_holds
                .get(&wait_id)
                .unwrap()
                .nonce
                .clone();
            fixture.state.commit_locked(&mut inner).unwrap();
            (m1_id, wait_id, wait_nonce)
        };
        // Remove M1 and append a REAL store-backed replacement mailbox M2 ahead of W.
        let m2_appended = fixture
            .state
            .mailbox_store
            .append(&MailboxAppendInput {
                sender_session_id: sender_2.clone(),
                sender_name: "Sender2".to_owned(),
                target_session_id: fixture.target.clone(),
                target_name: "Target".to_owned(),
                body: "Real store-backed replacement M2".to_owned(),
                idempotency_key: "boot-row-ack-replacement-m2".to_owned(),
                topic: Some("Replacement Topic".to_owned()),
                state_stamp: None,
            })
            .expect("append real replacement mailbox M2");
        {
            let mut inner = fixture.state.inner.lock().unwrap();
            let index = inner.find_session_index(&fixture.target).unwrap();
            let record = inner.session_mut_by_index(index).unwrap();
            record
                .queued_prompts
                .retain(|q| q.pending_prompt.id != m1_id);
            record.sync_queue_layout();
            fixture.state.commit_locked(&mut inner).unwrap();
        }
        assert!(
            fixture
                .state
                .queue_mailbox_wakeups_for_session(
                    &fixture.target,
                    vec![MailboxUnreadWakeup {
                        mailbox_id: m2_appended.mailbox_id.clone(),
                        message_id: m2_appended.message_id.clone(),
                        sequence: m2_appended.sequence,
                        unread_count: 1,
                        sender_session_id: sender_2,
                        sender_name: "Sender2".to_owned(),
                        topic: Some("Replacement Topic".to_owned()),
                        typed_test_request: false,
                    }],
                    MailboxWakeupRecovery::NeverWoken,
                )
                .expect("queue real replacement M2")
        );
        // Move M2 ahead of W so W's ACK promotes M2 (replacing M1).
        {
            let mut inner = fixture.state.inner.lock().unwrap();
            let index = inner.find_session_index(&fixture.target).unwrap();
            let record = inner.session_mut_by_index(index).unwrap();
            record.queued_prompts.rotate_right(1);
            record.sync_queue_layout();
            fixture.state.commit_locked(&mut inner).unwrap();
        }

        fixture.state.settle_queued_prompt_durability(
            &fixture.target,
            &wait_id,
            &wait_nonce,
            Ok(()),
        );
        assert!(
            live_prompts.try_recv().is_err(),
            "replacement mailbox M2 must not trigger boot LeadingMailbox retry"
        );
        // Verify M2 was actually restored at head in Error and orphan scan ignores it.
        {
            let inner = fixture.state.inner.lock().unwrap();
            let record = &inner.sessions[inner.find_session_index(&fixture.target).unwrap()];
            assert_eq!(record.session.status, SessionStatus::Error);
            assert!(record.in_flight_boot_workflow_retries.is_empty());
            assert!(!record.orphan_error_recovery_eligible);
            assert_eq!(
                record.queued_prompts.front().and_then(|q| q
                    .pending_prompt
                    .source
                    .as_ref()
                    .and_then(|s| s.mailbox.as_ref())
                    .map(|m| m.mailbox_id.as_str())),
                Some(m2_appended.mailbox_id.as_str()),
                "refused store-backed replacement M2 must be restored at queue head"
            );
        }
        let attempted = fixture
            .state
            .dispatch_orphaned_workflow_prompts_returning_attempted();
        assert!(
            attempted.is_empty(),
            "orphan scan must not redispatch a refused replacement mailbox without boot provenance"
        );
        assert!(live_prompts.try_recv().is_err());

        // Explicit Resume still cleanly delivers restored M2 -> W.
        let resumed = fixture
            .state
            .dispatch_next_queued_turn_with_prompt(&fixture.target, true)
            .expect("explicit Resume succeeds on restored M2")
            .expect("explicit Resume starts M2");
        let _ = deliver_turn_dispatch(&fixture.state, resumed.dispatch);
        let AcpRuntimeCommand::Prompt(m2_turn) =
            phase_sync::receive(&live_prompts, "explicit Resume delivers restored M2")
        else {
            panic!("expected M2 prompt");
        };
        assert!(m2_turn.prompt.contains(&m2_appended.mailbox_id));
        finish_active_session_turn(&fixture.state, &fixture.target);
        let AcpRuntimeCommand::Prompt(wait_turn) =
            phase_sync::receive(&live_prompts, "wait W delivers after resumed M2")
        else {
            panic!("expected wait W prompt");
        };
        assert!(wait_turn.prompt.contains("Boot wait behind M1"));
        finish_active_session_turn(&fixture.state, &fixture.target);
        assert!(live_prompts.try_recv().is_err());
        fixture.state.shutdown_persist_blocking();
    }

    // Part E: Non-rejected outcomes (`Delivered`, `Held`, `Superseded`) settle
    // `LeadingMailbox` with `rejected = false`, release the reservation back to
    // `Unused` without consuming the retry, and never trigger a retry.
    {
        let (temp, _project_root, target, mailbox_id, wait_id, run_id) =
            seed_persisted_boot_wait("boot-row-ack-non-rejected-no-retry", true, false, false);
        let mailbox_id = mailbox_id.expect("unread mailbox seeded");
        let boot = boot_before_listen(temp.path());
        let (live_runtime, live_prompts) =
            test_acp_runtime_handle(AcpAgent::Cursor, "non-rejected-live");
        boot.state
            .install_test_acp_runtime_override(AcpAgent::Cursor, live_runtime);
        let _ = seed_pre_boot_queued_workflow_prompt(&boot.state, &target, &wait_id, &run_id, true);
        boot.state
            .run_post_listen_boot()
            .expect("post-listen boot completes");

        // Initial leading mailbox M is Delivered -> LeadingMailbox settled with
        // `rejected = false` and reservation released back to Unused.
        let AcpRuntimeCommand::Prompt(mail_turn) =
            phase_sync::receive(&live_prompts, "initial leading mailbox M delivered")
        else {
            panic!("expected mailbox prompt");
        };
        assert!(mail_turn.prompt.contains(&mailbox_id));
        {
            let inner = boot.state.inner.lock().unwrap();
            let record = &inner.sessions[inner.find_session_index(&target).unwrap()];
            assert!(record.in_flight_boot_workflow_retries.is_empty());
            assert_eq!(
                record.boot_leading_mailbox_retry,
                crate::turn::BootLeadingMailboxRetryState::Unused
            );
            assert!(!record.orphan_error_recovery_eligible);
        }
        finish_active_session_turn(&boot.state, &target);
        let AcpRuntimeCommand::Prompt(_) =
            phase_sync::receive(&live_prompts, "wait W runs once after Delivered M")
        else {
            panic!("expected wait W prompt");
        };
        finish_active_session_turn(&boot.state, &target);
        assert!(live_prompts.try_recv().is_err());
        boot.state.shutdown_persist_blocking();
    }

    // Part F: Pre-boot settled wait behind leading mail whose row
    // ACK lands while `!boot_queue_predecessors_ready` records a workflow-mode
    // deferred wake (`requeue_rejected_workflow = true`), preserving the single
    // bounded `LeadingMailbox` retry on proven-unsent refusal of M; an ordinary
    // standalone `valid_owner` pre-boot ACK records `requeue_rejected_workflow = false`.
    {
        let (temp, _project_root, target, mailbox_id, wait_id, run_id) =
            seed_persisted_boot_wait("pre-boot-behind-target-workflow-mode", true, false, false);
        let mailbox_id = mailbox_id.expect("unread mailbox seeded");
        let boot = boot_before_listen(temp.path());
        boot.state
            .load_delegation_inventory_observed(|_| {})
            .expect("load inventory");
        boot.state.reconcile_unread_mailbox_wakeups_after_boot();
        let (dead_runtime, dead_rx) = test_acp_runtime_handle(AcpAgent::Cursor, "pre-boot-dead");
        drop(dead_rx);
        let (live_runtime, live_prompts) =
            test_acp_runtime_handle(AcpAgent::Cursor, "pre-boot-live");
        boot.state
            .install_test_acp_runtime_override(AcpAgent::Cursor, live_runtime);
        let (pre_wait_id, pre_nonce) = {
            let mut inner = boot.state.inner.lock().unwrap();
            assert!(!inner.boot_queue_predecessors_ready);
            let index = inner.find_session_index(&target).unwrap();
            inner.sessions[index].runtime = SessionRuntime::Acp(dead_runtime);
            let mut batch = crate::delegations::WaitRefreshBatchState::new();
            let mut rows = Vec::new();
            let wait_record =
                crate::tests::session_stop_idle_wait::seeded_delegation_wait(&wait_id, &target);
            let queued = crate::delegations::queue_native_wait_resume_in_batch_locked(
                &mut inner,
                &target,
                format!("Pre-boot wait behind M ({run_id})"),
                crate::prompt_queue::wait_delivery::Source::Delegation(&wait_record),
                &mut rows,
                &mut batch,
                false,
            );
            batch.finish(&mut inner);
            let pre_wait_id = queued.eligible_prompt_id.expect("wait queued");
            let pre_nonce = inner.sessions[index]
                .queued_prompt_durability_holds
                .get(&pre_wait_id)
                .unwrap()
                .nonce
                .clone();
            boot.state.commit_locked(&mut inner).unwrap();
            (pre_wait_id, pre_nonce)
        };
        boot.state
            .settle_queued_prompt_durability(&target, &pre_wait_id, &pre_nonce, Ok(()));
        {
            let inner = boot.state.inner.lock().unwrap();
            let deferred = inner
                .boot_deferred_ordinary_wakes
                .get(&target)
                .expect("pre-boot behind target recorded");
            assert!(
                deferred.iter().any(|wake| matches!(
                    wake,
                    crate::turn::BootDeferredOrdinaryWake::Owned {
                        required_prompt_id,
                        requeue_rejected_workflow: true,
                        ..
                    } if required_prompt_id == &pre_wait_id
                )),
                "validated pre-boot behind-predecessor target must preserve requeue_rejected_workflow=true"
            );
        }
        // Release boot: leading M hits dead_runtime -> single bounded retry
        // delivers M on live_runtime, then pre-boot wait W runs once.
        let deferred = boot
            .state
            .release_boot_queue_predecessors_and_wake_continuations();
        boot.state
            .dispatch_boot_deferred_ordinary_wakes(deferred, &HashSet::new());
        let AcpRuntimeCommand::Prompt(mail_turn) = phase_sync::receive(
            &live_prompts,
            "pre-boot deferred behind-predecessor wait retries refused leading M once",
        ) else {
            panic!("expected retried mailbox prompt");
        };
        assert!(mail_turn.prompt.contains(&mailbox_id));
        finish_active_session_turn(&boot.state, &target);
        let AcpRuntimeCommand::Prompt(wait_turn) =
            phase_sync::receive(&live_prompts, "pre-boot wait runs once after retried M")
        else {
            panic!("expected wait prompt");
        };
        assert!(wait_turn.prompt.contains(&run_id));
        finish_active_session_turn(&boot.state, &target);
        assert!(live_prompts.try_recv().is_err());
        boot.state.shutdown_persist_blocking();

        // Ordinary standalone `valid_owner` wait (settled at FIFO head with no
        // leading mailbox) whose durability ACK lands pre-boot must record
        // `requeue_rejected_workflow = false`.
        let temp_ord = TestTempRoot::create("pre-boot-ordinary-valid-owner-no-workflow-requeue");
        let boot_ord = boot_before_listen(temp_ord.path());
        boot_ord
            .state
            .load_delegation_inventory_observed(|_| {})
            .expect("load inventory");
        let ord_session = create_cursor_session(&boot_ord.state, "pre-boot-ordinary-target");
        let (ord_id, ord_nonce) = {
            let mut inner = boot_ord.state.inner.lock().unwrap();
            assert!(!inner.boot_queue_predecessors_ready);
            let index = inner.find_session_index(&ord_session).unwrap();
            let wait_record = crate::tests::session_stop_idle_wait::seeded_delegation_wait(
                "pre-boot-standalone-wait",
                &ord_session,
            );
            let ord_id = crate::prompt_queue::wait_delivery::queue(
                &mut inner,
                index,
                crate::prompt_queue::wait_delivery::Source::Delegation(&wait_record),
                "Standalone pre-boot wait resume".to_owned(),
            )
            .expect("standalone wait queued");
            crate::prompt_queue::wait_delivery::grant_producer_wake(
                &mut inner.sessions[index],
                &ord_id,
            );
            let ord_nonce = inner.sessions[index]
                .queued_prompt_durability_holds
                .get(&ord_id)
                .unwrap()
                .nonce
                .clone();
            assert!(
                !inner.wait_behind_predecessor_wakes.contains_key(&ord_id),
                "standalone wait with producer wake must use valid_owner, not behind-predecessor target"
            );
            boot_ord.state.commit_locked(&mut inner).unwrap();
            (ord_id, ord_nonce)
        };
        boot_ord
            .state
            .settle_queued_prompt_durability(&ord_session, &ord_id, &ord_nonce, Ok(()));
        {
            let inner = boot_ord.state.inner.lock().unwrap();
            let deferred = inner
                .boot_deferred_ordinary_wakes
                .get(&ord_session)
                .expect("ordinary pre-boot valid_owner recorded");
            assert!(
                deferred.iter().any(|wake| matches!(
                    wake,
                    crate::turn::BootDeferredOrdinaryWake::ReceiptedWait { owner, .. }
                        if owner.prompt_id == ord_id
                )),
                "ordinary standalone pre-boot valid_owner must preserve its exact ReceiptedWait grant"
            );
            assert!(
                !deferred.iter().any(|wake| matches!(
                    wake,
                    crate::turn::BootDeferredOrdinaryWake::Owned {
                        requeue_rejected_workflow: true,
                        ..
                    }
                )),
                "ordinary standalone pre-boot valid_owner must never record workflow retry semantics"
            );
        }
        boot_ord.state.shutdown_persist_blocking();
    }
}

#[test]
fn stale_boot_mailbox_retry_from_turn_n_cannot_start_turn_n_plus_2_after_resume_refusal() {
    struct HookGuard;
    impl Drop for HookGuard {
        fn drop(&mut self) {
            crate::turn::TEST_BEFORE_BOOT_MAILBOX_RETRY_PROMOTION
                .with(|slot| *slot.borrow_mut() = None);
        }
    }

    let (temp, _project_root, target, _mailbox_id, wait_id, run_id) =
        seed_persisted_boot_wait("stale-retry-n-plus-2", true, false, false);
    let boot = boot_before_listen(temp.path());

    // Attach a dead ACP runtime so turn N's boot handoff fails synchronously
    // (proven-unsent refusal) on the current thread, restoring M in Error.
    let (dead_runtime_n, dead_rx_n) = test_acp_runtime_handle(AcpAgent::Cursor, "stale-retry-n");
    drop(dead_rx_n);
    {
        let mut inner = boot.state.inner.lock().unwrap();
        let index = inner.find_session_index(&target).unwrap();
        inner.sessions[index].runtime = SessionRuntime::Acp(dead_runtime_n);
        boot.state.commit_locked(&mut inner).unwrap();
    }
    let _ = seed_pre_boot_queued_workflow_prompt(&boot.state, &target, &wait_id, &run_id, true);

    // Prepare a second dead runtime for explicit Resume N+1 inside the gap,
    // followed by a live runtime that would receive N+2 if stale retry N fired.
    let (dead_runtime_n1, dead_rx_n1) =
        test_acp_runtime_handle(AcpAgent::Cursor, "stale-retry-n-plus-1");
    drop(dead_rx_n1);
    let (live_runtime, live_prompts) =
        test_acp_runtime_handle(AcpAgent::Cursor, "stale-retry-live-check");

    let (gap_ran_tx, gap_ran_rx) = mpsc::channel();
    let state_for_gap = boot.state.clone();
    let target_for_gap = target.clone();
    let dead_runtime_n1 = Mutex::new(Some(dead_runtime_n1));
    let live_runtime = Mutex::new(Some(live_runtime));
    let _guard = HookGuard;
    crate::turn::TEST_BEFORE_BOOT_MAILBOX_RETRY_PROMOTION.with(|slot| {
        *slot.borrow_mut() = Some(Arc::new(move || {
            let gen_n = {
                let mut inner = state_for_gap.inner.lock().unwrap();
                let index = inner.find_session_index(&target_for_gap).unwrap();
                let record = inner.session_mut_by_index(index).unwrap();
                assert_eq!(record.session.status, SessionStatus::Error);
                record.runtime = SessionRuntime::Acp(
                    dead_runtime_n1
                        .lock()
                        .unwrap()
                        .take()
                        .expect("dead runtime for N+1"),
                );
                record.active_turn_generation
            };

            // Explicit Resume starts turn N+1 on M and immediately receives
            // its own proven-unsent refusal, restoring M at head in Error.
            let started_n1 = state_for_gap
                .dispatch_next_queued_turn_with_prompt(&target_for_gap, true)
                .expect("explicit Resume prepares N+1")
                .expect("explicit Resume promotes M for N+1");
            assert_eq!(
                started_n1.dispatch.active_turn_generation(),
                gen_n.wrapping_add(1).max(1)
            );
            let outcome_n1 = deliver_turn_dispatch(&state_for_gap, started_n1.dispatch);
            assert!(matches!(
                outcome_n1,
                TurnDispatchDeliveryOutcome::Rejected(_)
            ));

            // Leave `record.runtime == SessionRuntime::None` (the real post-refusal
            // state) and install a live runtime override so a stale retry N would
            // spawn it and visibly start N+2.
            state_for_gap.install_test_acp_runtime_override(
                AcpAgent::Cursor,
                live_runtime
                    .lock()
                    .unwrap()
                    .take()
                    .expect("live runtime check"),
            );
            let gen_n1 = {
                let inner = state_for_gap.inner.lock().unwrap();
                let index = inner.find_session_index(&target_for_gap).unwrap();
                let record = &inner.sessions[index];
                assert_eq!(record.session.status, SessionStatus::Error);
                assert!(matches!(record.runtime, SessionRuntime::None));
                record.active_turn_generation
            };
            assert!(gen_n1 > gen_n);
            let _ = gap_ran_tx.send(gen_n1);
        }));
    });

    boot.state
        .run_post_listen_boot()
        .expect("post-listen boot completes");

    let gen_n1 = phase_sync::receive(
        &gap_ran_rx,
        "hook must run in the exact gap between turn N settlement and retry promotion",
    );
    assert!(
        live_prompts.try_recv().is_err(),
        "stale retry from turn N must not start turn N+2 after Resume N+1 failed into Error"
    );
    let final_gen = {
        let inner = boot.state.inner.lock().unwrap();
        let record = &inner.sessions[inner.find_session_index(&target).unwrap()];
        assert_eq!(record.session.status, SessionStatus::Error);
        record.active_turn_generation
    };
    assert_eq!(
        final_gen, gen_n1,
        "active_turn_generation must remain at N+1 (no N+2 started)"
    );
    boot.state.shutdown_persist_blocking();
}

#[test]
fn public_stop_retires_promoted_human_delivery_and_cleans_wait_targets() {
    // Part A: Public Stop during a promoted Human prompt in HandingOff
    // must rebind `operator_stop_generation` on its own `delivery_owner` so
    // Stop retires that exact promoted Human row while protecting a queued
    // non-Orchestrator successor.
    {
        let temp = TestTempRoot::create("public-stop-promoted-human");
        let boot = boot_before_listen(temp.path());
        boot.state
            .run_post_listen_boot()
            .expect("post-listen boot completes");
        let session_id = create_cursor_session(&boot.state, "stop-promoted-human-target");
        let (runtime, _prompts) = test_acp_runtime_handle(AcpAgent::Cursor, "stop-promoted-human");
        let (promoted_id, successor_id) = {
            let mut inner = boot.state.inner.lock().unwrap();
            let index = inner.find_session_index(&session_id).unwrap();
            let promoted_id = inner.next_message_id();
            let successor_id = inner.next_message_id();
            let record = inner.session_mut_by_index(index).unwrap();
            record.runtime = SessionRuntime::Acp(runtime);
            record.session.status = SessionStatus::Active;
            record.active_turn_generation = 7;
            record.active_turn_start_message_count = Some(0);
            queue_prompt_on_record_with_source(
                record,
                PendingPrompt {
                    engram_interrupted: false,
                    is_engram_retained: false,
                    attachments: Vec::new(),
                    id: promoted_id.clone(),
                    timestamp: stamp_now(),
                    text: "Promoted Human prompt racing Stop".to_owned(),
                    expanded_text: None,
                    source: None,
                },
                Vec::new(),
                QueuedPromptSource::Human,
            );
            record.queued_prompts[0].promoted_message_index = Some(0);
            record.human_prompt_turn = Some(crate::prompt_queue::HumanPromptTurn {
                generation: 7,
                prompt_id: promoted_id.clone(),
            });
            queue_prompt_on_record_with_source(
                record,
                PendingPrompt {
                    engram_interrupted: false,
                    is_engram_retained: false,
                    attachments: Vec::new(),
                    id: successor_id.clone(),
                    timestamp: stamp_now(),
                    text: "Later queued Human successor".to_owned(),
                    expanded_text: None,
                    source: None,
                },
                Vec::new(),
                QueuedPromptSource::Human,
            );
            boot.state.commit_locked(&mut inner).unwrap();
            (promoted_id, successor_id)
        };

        let options = StopSessionOptions::default();
        let (_, claim) = boot
            .state
            .begin_requested_stop_session(&session_id, &options)
            .expect("begin public Stop");
        let claim = claim.expect("Stop claim acquired");
        boot.state
            .stop_local_session_with_options(&session_id, options, Some(claim))
            .expect("complete public Stop");

        let inner = boot.state.inner.lock().unwrap();
        let record = &inner.sessions[inner.find_session_index(&session_id).unwrap()];
        assert!(
            !record
                .queued_prompts
                .iter()
                .any(|q| q.pending_prompt.id == promoted_id),
            "public Stop must retire the exact promoted Human prompt row"
        );
        assert!(
            record
                .queued_prompts
                .iter()
                .any(|q| q.pending_prompt.id == successor_id),
            "public Stop must keep the unpromoted Human successor queued"
        );
        drop(inner);
        boot.state.shutdown_persist_blocking();
    }

    // Part B: Public Stop withdrawal and `remove_session_at` must
    // prune their own `wait_behind_predecessor_wakes` entries without touching
    // other sessions.
    {
        let fixture = seed_idle_acp_session_with_dormant_mailbox("stop-prunes-wait-target");
        let other = create_cursor_session(&fixture.state, "other-session-untouched");
        let (wait_a_id, _nonce_a) = refresh_single_delegation_wait_for_session(
            &fixture.state,
            &fixture.target,
            "wait-pruned-by-stop",
        );
        let other_wait_id = "other-session-wait-target".to_owned();
        {
            let mut inner = fixture.state.inner.lock().unwrap();
            assert!(inner.wait_behind_predecessor_wakes.contains_key(&wait_a_id));
            inner.wait_behind_predecessor_wakes.insert(
                other_wait_id.clone(),
                crate::delegations::WaitResumeDispatchTarget {
                    session_id: other.clone(),
                    prompt_id: other_wait_id.clone(),
                    required_intent: "other-intent".to_owned(),
                    active_turn_generation: 0,
                    stop_generation: 0,
                    operator_stop_generation: 0,
                    pause_epoch: 0,
                    same_batch_predecessors: crate::delegations::WaitPredecessorList::default(),
                    boot_recovery_leading_mailboxes: Arc::from([]),
                    expected_runtime_config: None,
                    awaiting_predecessor_reset_retirement: false,
                },
            );
            let index = inner.find_session_index(&fixture.target).unwrap();
            let record = inner.session_mut_by_index(index).unwrap();
            record.session.status = SessionStatus::Active;
            record.active_turn_generation = 1;
            fixture.state.commit_locked(&mut inner).unwrap();
        }

        let options = StopSessionOptions::default();
        let (_, claim) = fixture
            .state
            .begin_requested_stop_session(&fixture.target, &options)
            .expect("begin Stop on active wait parent");
        fixture
            .state
            .stop_local_session_with_options(&fixture.target, options, claim)
            .expect("Stop withdraws native wait");

        {
            let mut inner = fixture.state.inner.lock().unwrap();
            assert!(
                !inner.wait_behind_predecessor_wakes.contains_key(&wait_a_id),
                "successful Stop withdrawal must prune its own wait_behind_predecessor_wakes entry"
            );
            assert!(
                inner
                    .wait_behind_predecessor_wakes
                    .contains_key(&other_wait_id),
                "Stop must not prune another session's wait target"
            );
            let other_idx = inner.find_session_index(&other).unwrap();
            assert!(inner.remove_session_at(other_idx).is_some());
            assert!(
                !inner
                    .wait_behind_predecessor_wakes
                    .contains_key(&other_wait_id),
                "remove_session_at must prune the deleted session's wait_behind_predecessor_wakes entries"
            );
        }
        fixture.state.shutdown_persist_blocking();
    }
}

#[test]
fn cancel_queued_prompt_withdrawal_barrier_gates_sibling_ack_until_confirmed_and_blocks_late_ack_on_error()
 {
    struct HookGuard;
    impl Drop for HookGuard {
        fn drop(&mut self) {
            crate::prompt_queue::wait_delivery::TEST_CONFIRM_WAIT_WITHDRAWAL_HOOK
                .with(|slot| *slot.borrow_mut() = None);
        }
    }

    let seed_m_a_b = |label: &str| {
        let fixture = seed_idle_acp_session_with_dormant_mailbox(label);
        let (wait_a_id, wait_b_id, nonce_b) = {
            let mut inner = fixture.state.inner.lock().unwrap();
            inner.delegation_waits.push(
                crate::tests::session_stop_idle_wait::seeded_delegation_wait(
                    &format!("{label}-a"),
                    &fixture.target,
                ),
            );
            inner.delegation_waits.push(
                crate::tests::session_stop_idle_wait::seeded_delegation_wait(
                    &format!("{label}-b"),
                    &fixture.target,
                ),
            );
            let refresh = crate::delegations::refresh_delegation_waits_locked(&mut inner);
            assert_eq!(refresh.dispatch_parents.len(), 2);
            fixture.state.commit_locked(&mut inner).unwrap();
            let wait_a_id = refresh.dispatch_parents[0].1.clone();
            let wait_b_id = refresh.dispatch_parents[1].1.clone();
            let index = inner.find_session_index(&fixture.target).unwrap();
            let nonce_b = inner.sessions[index]
                .queued_prompt_durability_holds
                .get(&wait_b_id)
                .unwrap()
                .nonce
                .clone();
            (wait_a_id, wait_b_id, nonce_b)
        };
        (fixture, wait_a_id, wait_b_id, nonce_b)
    };

    // Case 1 (confirmation succeeds): B's ACK arrives while A's `confirm_wait_withdrawal`
    // is still in flight -> M MUST NOT start during confirmation; once
    // confirmation succeeds, `cancel_queued_prompt` lifts its barrier and
    // delivers M then B once.
    {
        let (fixture, wait_a_id, wait_b_id, nonce_b) = seed_m_a_b("m2-barrier-confirm-ok");
        let _guard = HookGuard;
        let state_hook = fixture.state.clone();
        let target_hook = fixture.target.clone();
        let wait_b_hook = wait_b_id.clone();
        let nonce_b_hook = nonce_b.clone();
        let (hook_ran_tx, hook_ran_rx) = mpsc::channel();
        crate::prompt_queue::wait_delivery::TEST_CONFIRM_WAIT_WITHDRAWAL_HOOK.with(|slot| {
            *slot.borrow_mut() = Some(Arc::new(move || {
                state_hook.settle_queued_prompt_durability(
                    &target_hook,
                    &wait_b_hook,
                    &nonce_b_hook,
                    Ok(()),
                );
                let inner = state_hook.inner.lock().unwrap();
                let parked = inner
                    .wait_behind_predecessor_wakes
                    .contains_key(&wait_b_hook);
                let status = inner.sessions[inner.find_session_index(&target_hook).unwrap()]
                    .session
                    .status;
                let _ = hook_ran_tx.send((parked, status));
                None
            }));
        });

        fixture
            .state
            .cancel_queued_prompt(&fixture.target, &wait_a_id)
            .expect("cancel A with confirmed withdrawal succeeds");
        let (parked_during_confirm, status_during_confirm) =
            phase_sync::receive(&hook_ran_rx, "withdrawal confirmation hook ran");
        assert!(
            parked_during_confirm,
            "B must stay parked while A's withdrawal confirmation is pending"
        );
        assert_eq!(
            status_during_confirm,
            SessionStatus::Idle,
            "M must not start before A's withdrawal confirmation succeeds"
        );

        let AcpRuntimeCommand::Prompt(mail_turn) = phase_sync::receive(
            &fixture.prompts,
            "after A's withdrawal confirms, B starts leading mailbox M once",
        ) else {
            panic!("expected mailbox prompt first");
        };
        assert!(mail_turn.prompt.contains(&fixture.mailbox_id));
        finish_active_session_turn(&fixture.state, &fixture.target);
        let AcpRuntimeCommand::Prompt(wait_b_turn) =
            phase_sync::receive(&fixture.prompts, "B runs once after M completes")
        else {
            panic!("expected wait B prompt second");
        };
        assert!(wait_b_turn.prompt.contains("m2-barrier-confirm-ok-b"));
        finish_active_session_turn(&fixture.state, &fixture.target);
        assert!(fixture.prompts.try_recv().is_err());
        fixture.state.shutdown_persist_blocking();
    }

    // Case 2 (confirmation error + late ACK): when `confirm_wait_withdrawal`
    // fails, original error is returned, neither an in-flight ACK nor a late
    // ACK after the error starts M, B stays queued for existing recovery, and
    // explicit Resume still delivers M -> B cleanly.
    for ack_when in ["during-confirm", "late-after-error"] {
        let (fixture, wait_a_id, wait_b_id, nonce_b) =
            seed_m_a_b(&format!("m2-barrier-confirm-err-{ack_when}"));
        let _guard = HookGuard;
        let state_hook = fixture.state.clone();
        let target_hook = fixture.target.clone();
        let wait_b_hook = wait_b_id.clone();
        let nonce_b_hook = nonce_b.clone();
        let ack_during = ack_when == "during-confirm";
        crate::prompt_queue::wait_delivery::TEST_CONFIRM_WAIT_WITHDRAWAL_HOOK.with(|slot| {
            *slot.borrow_mut() = Some(Arc::new(move || {
                if ack_during {
                    state_hook.settle_queued_prompt_durability(
                        &target_hook,
                        &wait_b_hook,
                        &nonce_b_hook,
                        Ok(()),
                    );
                }
                Some(ApiError::internal("simulated withdrawal failure"))
            }));
        });

        let Err(err) = fixture
            .state
            .cancel_queued_prompt(&fixture.target, &wait_a_id)
        else {
            panic!("failed confirmation must return original error");
        };
        assert!(
            err.message.contains("simulated withdrawal failure"),
            "unexpected error: {}",
            err.message
        );
        assert!(
            fixture.prompts.try_recv().is_err(),
            "failed withdrawal confirmation ({ack_when}) must never authorize start"
        );
        if ack_when == "late-after-error" {
            fixture.state.settle_queued_prompt_durability(
                &fixture.target,
                &wait_b_id,
                &nonce_b,
                Ok(()),
            );
            assert!(
                fixture.prompts.try_recv().is_err(),
                "late ACK of B after failed withdrawal confirmation must not derive dispatch authority from A's absence"
            );
        }
        {
            let inner = fixture.state.inner.lock().unwrap();
            assert!(
                !inner.has_pending_wait_withdrawal_barrier(&fixture.target, &wait_a_id),
                "barrier token must be cleaned up on error without blocking the session forever"
            );
            let record = &inner.sessions[inner.find_session_index(&fixture.target).unwrap()];
            assert!(
                record
                    .queued_prompts
                    .iter()
                    .any(|q| q.pending_prompt.id == wait_b_id),
                "B must stay queued for existing recovery"
            );
        }
        // Existing recovery (explicit Resume) still delivers M -> B cleanly.
        let resumed = fixture
            .state
            .dispatch_next_queued_turn_with_prompt(&fixture.target, true)
            .expect("explicit Resume succeeds after failed withdrawal")
            .expect("explicit Resume promotes M");
        let _ = deliver_turn_dispatch(&fixture.state, resumed.dispatch);
        let AcpRuntimeCommand::Prompt(mail_turn) =
            phase_sync::receive(&fixture.prompts, "explicit Resume delivers M")
        else {
            panic!("expected mailbox prompt");
        };
        assert!(mail_turn.prompt.contains(&fixture.mailbox_id));
        finish_active_session_turn(&fixture.state, &fixture.target);
        let AcpRuntimeCommand::Prompt(wait_b_turn) = phase_sync::receive(
            &fixture.prompts,
            "B delivers once after explicitly resumed M",
        ) else {
            panic!("expected wait B prompt");
        };
        assert!(
            wait_b_turn
                .prompt
                .contains(&format!("m2-barrier-confirm-err-{ack_when}-b"))
        );
        finish_active_session_turn(&fixture.state, &fixture.target);
        assert!(fixture.prompts.try_recv().is_err());
        fixture.state.shutdown_persist_blocking();
    }
}

#[test]
fn pre_boot_withdrawal_barrier_crosses_ack_boot_release_orphan_and_errors() {
    struct HookGuard;
    impl Drop for HookGuard {
        fn drop(&mut self) {
            crate::prompt_queue::wait_delivery::TEST_CONFIRM_WAIT_WITHDRAWAL_HOOK
                .with(|slot| *slot.borrow_mut() = None);
        }
    }

    let seed_pre_boot_m_a_b = |label: &str| {
        let (temp, _project_root, target, mailbox_id, _wait_id, _run_id) =
            seed_persisted_boot_wait(label, true, false, false);
        let mailbox_id = mailbox_id.expect("unread mailbox seeded");
        let boot = boot_before_listen(temp.path());
        boot.state
            .load_delegation_inventory_observed(|_| {})
            .expect("load inventory");
        boot.state.reconcile_unread_mailbox_wakeups_after_boot();
        let (live_runtime, live_prompts) =
            test_acp_runtime_handle(AcpAgent::Cursor, &format!("{label}-live"));
        boot.state
            .install_test_acp_runtime_override(AcpAgent::Cursor, live_runtime);
        let (wait_a_id, wait_b_id, nonce_b) = {
            let mut inner = boot.state.inner.lock().unwrap();
            assert!(!inner.boot_queue_predecessors_ready);
            let wait_a = crate::tests::session_stop_idle_wait::seeded_delegation_wait(
                &format!("{label}-a"),
                &target,
            );
            let wait_b = crate::tests::session_stop_idle_wait::seeded_delegation_wait(
                &format!("{label}-b"),
                &target,
            );
            let mut same_batch = crate::delegations::WaitRefreshBatchState::new();
            let mut rows = Vec::new();
            let queued_a = crate::delegations::queue_native_wait_resume_in_batch_locked(
                &mut inner,
                &target,
                format!("{label}-a"),
                crate::prompt_queue::wait_delivery::Source::Delegation(&wait_a),
                &mut rows,
                &mut same_batch,
                false,
            );
            let wait_a_id = queued_a.eligible_prompt_id.expect("wait A queued");
            let queued_b = crate::delegations::queue_native_wait_resume_in_batch_locked(
                &mut inner,
                &target,
                format!("{label}-b"),
                crate::prompt_queue::wait_delivery::Source::Delegation(&wait_b),
                &mut rows,
                &mut same_batch,
                false,
            );
            same_batch.finish(&mut inner);
            let wait_b_id = queued_b.eligible_prompt_id.expect("wait B queued");
            let index = inner.find_session_index(&target).unwrap();
            let nonce_b = inner.sessions[index]
                .queued_prompt_durability_holds
                .get(&wait_b_id)
                .unwrap()
                .nonce
                .clone();
            boot.state.commit_locked(&mut inner).unwrap();
            (wait_a_id, wait_b_id, nonce_b)
        };
        (
            temp,
            boot,
            target,
            mailbox_id,
            wait_a_id,
            wait_b_id,
            nonce_b,
            live_prompts,
        )
    };

    // Case 1: Pre-boot A cancellation in flight -> B ACKs pre-boot AND boot
    // releases + orphan scan runs WHILE A's confirmation is still paused ->
    // ZERO premature starts; once A's confirmation succeeds, M delivers first,
    // then B delivers exactly once.
    {
        let (_temp, boot, target, mailbox_id, wait_a_id, wait_b_id, nonce_b, live_prompts) =
            seed_pre_boot_m_a_b("pre-boot-m1-in-flight-then-ok");
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let release_rx = Arc::new(Mutex::new(release_rx));
        let state_cancel = boot.state.clone();
        let target_cancel = target.clone();
        let wait_a_cancel = wait_a_id.clone();
        let handle = std::thread::spawn(move || {
            let _guard = HookGuard;
            crate::prompt_queue::wait_delivery::TEST_CONFIRM_WAIT_WITHDRAWAL_HOOK.with(|slot| {
                *slot.borrow_mut() = Some(Arc::new(move || {
                    let _ = entered_tx.send(());
                    let _ = phase_sync::receive(
                        &release_rx.lock().unwrap(),
                        "release A withdrawal confirmation",
                    );
                    None
                }));
            });
            state_cancel.cancel_queued_prompt(&target_cancel, &wait_a_cancel)
        });

        phase_sync::receive(&entered_rx, "A entered off-lock withdrawal confirmation");
        // B ACKs pre-boot while A's confirmation is pending.
        boot.state
            .settle_queued_prompt_durability(&target, &wait_b_id, &nonce_b, Ok(()));
        // Boot readiness flips and replays deferred wakes + orphan scan while
        // A's withdrawal is still unconfirmed.
        let deferred = boot
            .state
            .release_boot_queue_predecessors_and_wake_continuations();
        boot.state
            .dispatch_boot_deferred_ordinary_wakes(deferred, &HashSet::new());
        let orphan_attempted = boot
            .state
            .dispatch_orphaned_workflow_prompts_returning_attempted();
        assert!(
            orphan_attempted.is_empty(),
            "cold orphan scan must not start dependent B while A's withdrawal is unconfirmed"
        );
        assert!(
            live_prompts.try_recv().is_err(),
            "neither pre-boot ACK nor boot release nor orphan scan may start M or B before A's withdrawal confirms"
        );

        // Now confirm A's withdrawal -> single atomic claim dispatches M -> B once.
        release_tx.send(()).expect("release confirmation");
        assert!(handle.join().expect("cancel thread joins").is_ok());

        let AcpRuntimeCommand::Prompt(mail_turn) =
            phase_sync::receive(&live_prompts, "confirmed A withdrawal dispatches M first")
        else {
            panic!("expected leading mailbox M");
        };
        assert!(mail_turn.prompt.contains(&mailbox_id));
        finish_active_session_turn(&boot.state, &target);
        let AcpRuntimeCommand::Prompt(wait_b_turn) =
            phase_sync::receive(&live_prompts, "B delivers exactly once after M")
        else {
            panic!("expected wait B");
        };
        assert!(
            wait_b_turn
                .prompt
                .contains("pre-boot-m1-in-flight-then-ok-b")
        );
        finish_active_session_turn(&boot.state, &target);
        assert!(live_prompts.try_recv().is_err());
        boot.state.shutdown_persist_blocking();
    }

    // Case 2: B ACKs pre-boot BEFORE A cancels; then A cancels and confirmation
    // succeeds BEFORE boot readiness flips -> B becomes Owned once and boot
    // release delivers M -> B once.
    {
        let (_temp, boot, target, mailbox_id, wait_a_id, wait_b_id, nonce_b, live_prompts) =
            seed_pre_boot_m_a_b("pre-boot-m1-ack-before-cancel");
        boot.state
            .settle_queued_prompt_durability(&target, &wait_b_id, &nonce_b, Ok(()));
        boot.state
            .cancel_queued_prompt(&target, &wait_a_id)
            .expect("cancel A succeeds pre-boot");
        assert!(
            live_prompts.try_recv().is_err(),
            "pre-boot confirmed cancel must defer into boot Owned wake, not dispatch before boot readiness"
        );
        let deferred = boot
            .state
            .release_boot_queue_predecessors_and_wake_continuations();
        boot.state
            .dispatch_boot_deferred_ordinary_wakes(deferred, &HashSet::new());
        let AcpRuntimeCommand::Prompt(mail_turn) =
            phase_sync::receive(&live_prompts, "boot release delivers M first")
        else {
            panic!("expected M");
        };
        assert!(mail_turn.prompt.contains(&mailbox_id));
        finish_active_session_turn(&boot.state, &target);
        let AcpRuntimeCommand::Prompt(wait_b_turn) =
            phase_sync::receive(&live_prompts, "B delivers once after M")
        else {
            panic!("expected B");
        };
        assert!(
            wait_b_turn
                .prompt
                .contains("pre-boot-m1-ack-before-cancel-b")
        );
        finish_active_session_turn(&boot.state, &target);
        assert!(live_prompts.try_recv().is_err());
        boot.state.shutdown_persist_blocking();
    }

    // Case 3: A's withdrawal confirmation FAILS (both ACK-during-confirm and
    // late-ACK-after-error orders): neither boot replay (including already
    // extracted Owned copy), nor late ACK, nor cold orphan scan may infer
    // success from A's absence; B stays queued and explicit Resume delivers M -> B.
    for order in ["ack-during-confirm", "late-ack-after-error"] {
        let (_temp, boot, target, mailbox_id, wait_a_id, wait_b_id, nonce_b, live_prompts) =
            seed_pre_boot_m_a_b(&format!("pre-boot-m1-err-{order}"));
        let _guard = HookGuard;
        let state_hook = boot.state.clone();
        let target_hook = target.clone();
        let wait_b_hook = wait_b_id.clone();
        let nonce_b_hook = nonce_b.clone();
        let ack_during = order == "ack-during-confirm";
        crate::prompt_queue::wait_delivery::TEST_CONFIRM_WAIT_WITHDRAWAL_HOOK.with(|slot| {
            *slot.borrow_mut() = Some(Arc::new(move || {
                if ack_during {
                    state_hook.settle_queued_prompt_durability(
                        &target_hook,
                        &wait_b_hook,
                        &nonce_b_hook,
                        Ok(()),
                    );
                }
                Some(ApiError::internal("simulated pre-boot withdrawal failure"))
            }));
        });
        let Err(err) = boot.state.cancel_queued_prompt(&target, &wait_a_id) else {
            panic!("failed pre-boot withdrawal must return original error");
        };
        assert!(
            err.message
                .contains("simulated pre-boot withdrawal failure")
        );

        if order == "late-ack-after-error" {
            boot.state
                .settle_queued_prompt_durability(&target, &wait_b_id, &nonce_b, Ok(()));
        }
        let deferred = boot
            .state
            .release_boot_queue_predecessors_and_wake_continuations();
        boot.state
            .dispatch_boot_deferred_ordinary_wakes(deferred, &HashSet::new());
        let orphan_attempted = boot
            .state
            .dispatch_orphaned_workflow_prompts_returning_attempted();
        assert!(
            orphan_attempted.is_empty(),
            "cold orphan scan ({order}) must not infer autostart authority from A's failed withdrawal"
        );
        assert!(
            live_prompts.try_recv().is_err(),
            "failed withdrawal ({order}) must block all automatic starts"
        );
        // Explicit Resume still cleanly delivers M -> B.
        let resumed = boot
            .state
            .dispatch_next_queued_turn_with_prompt(&target, true)
            .expect("explicit Resume succeeds")
            .expect("explicit Resume starts M");
        let _ = deliver_turn_dispatch(&boot.state, resumed.dispatch);
        let AcpRuntimeCommand::Prompt(mail_turn) =
            phase_sync::receive(&live_prompts, "explicit Resume delivers M")
        else {
            panic!("expected M");
        };
        assert!(mail_turn.prompt.contains(&mailbox_id));
        finish_active_session_turn(&boot.state, &target);
        let AcpRuntimeCommand::Prompt(wait_b_turn) =
            phase_sync::receive(&live_prompts, "B delivers once after explicitly resumed M")
        else {
            panic!("expected B");
        };
        assert!(
            wait_b_turn
                .prompt
                .contains(&format!("pre-boot-m1-err-{order}-b"))
        );
        finish_active_session_turn(&boot.state, &target);
        assert!(live_prompts.try_recv().is_err());
        boot.state.shutdown_persist_blocking();
    }

    // Case 4: Even an already-extracted local `BootDeferredOrdinaryWake::Owned`
    // copy for B (captured BEFORE A's withdrawal fails) cannot infer autostart
    // authority from A's absence once A's withdrawal confirmation fails.
    {
        let (_temp, boot, target, mailbox_id, wait_a_id, wait_b_id, nonce_b, live_prompts) =
            seed_pre_boot_m_a_b("pre-boot-m1-local-copy-after-err");
        boot.state
            .settle_queued_prompt_durability(&target, &wait_b_id, &nonce_b, Ok(()));
        // Build an already-extracted local Owned replay batch carrying B's
        // dependency on A (modeling a pre-extracted replay copy racing A's failure).
        let local_copy = {
            let inner = boot.state.inner.lock().unwrap();
            let record = &inner.sessions[inner.find_session_index(&target).unwrap()];
            let b_entry = record
                .queued_prompts
                .iter()
                .find(|q| q.pending_prompt.id == wait_b_id)
                .unwrap();
            let mut map = std::collections::BTreeMap::new();
            map.insert(
                target.clone(),
                vec![crate::turn::BootDeferredOrdinaryWake::Owned {
                    required_prompt_id: wait_b_id.clone(),
                    required_intent: crate::prompt_queue::receipted_prompt_intent(b_entry),
                    active_turn_generation: record.active_turn_generation,
                    stop_generation: record.runtime_stop_generation,
                    operator_stop_generation: record.operator_stop_generation,
                    pause_epoch: record.auto_dispatch_pause_epoch,
                    allow_pause_override: false,
                    allow_human_head: false,
                    resume_intent: None,
                    requeue_rejected_workflow: true,
                    required_confirmed_withdrawals: vec![wait_a_id.clone()],
                    in_flight_guard: None,
                }],
            );
            map
        };
        let _guard = HookGuard;
        crate::prompt_queue::wait_delivery::TEST_CONFIRM_WAIT_WITHDRAWAL_HOOK.with(|slot| {
            *slot.borrow_mut() = Some(Arc::new(move || {
                Some(ApiError::internal(
                    "simulated local-copy withdrawal failure",
                ))
            }));
        });
        let Err(err) = boot.state.cancel_queued_prompt(&target, &wait_a_id) else {
            panic!("expected failed withdrawal");
        };
        assert!(
            err.message
                .contains("simulated local-copy withdrawal failure")
        );

        let _ = boot
            .state
            .release_boot_queue_predecessors_and_wake_continuations();
        boot.state
            .dispatch_boot_deferred_ordinary_wakes(local_copy, &HashSet::new());
        assert!(
            live_prompts.try_recv().is_err(),
            "already-extracted local Owned copy must not start M or B after A's withdrawal failed"
        );
        // Explicit Resume still works cleanly.
        let resumed = boot
            .state
            .dispatch_next_queued_turn_with_prompt(&target, true)
            .expect("explicit Resume succeeds")
            .expect("explicit Resume starts M");
        let _ = deliver_turn_dispatch(&boot.state, resumed.dispatch);
        let AcpRuntimeCommand::Prompt(mail_turn) =
            phase_sync::receive(&live_prompts, "explicit Resume delivers M")
        else {
            panic!("expected M");
        };
        assert!(mail_turn.prompt.contains(&mailbox_id));
        finish_active_session_turn(&boot.state, &target);
        let AcpRuntimeCommand::Prompt(wait_b_turn) =
            phase_sync::receive(&live_prompts, "B delivers once after explicitly resumed M")
        else {
            panic!("expected B");
        };
        assert!(
            wait_b_turn
                .prompt
                .contains("pre-boot-m1-local-copy-after-err-b")
        );
        finish_active_session_turn(&boot.state, &target);
        assert!(live_prompts.try_recv().is_err());
        boot.state.shutdown_persist_blocking();
    }
}

#[test]
fn separate_refresh_recognizes_live_unsent_attempt_activation_and_peer_refusal_keeps_boot_target() {
    // Part A (separate refresh during live unsent write-ahead): A settles in an
    // empty idle queue, A's row ACK consumes `row_activation` and enters
    // `HandingOff` write-ahead with `attempt_activation` set while `in_flight`
    // has already dropped. B settles in a separate refresh -> B recognizes A as
    // a predecessor; cancelling A before write-ahead completes delivers B once.
    {
        let temp = TestTempRoot::create("separate-refresh-live-attempt-activation");
        let mut boot = boot_before_listen(temp.path());
        boot.state
            .run_post_listen_boot()
            .expect("post-listen boot completes");
        let writer = crate::tests::prompt_delivery::DeliveryWriter::attach(&mut boot.state);
        let target = create_cursor_session(&boot.state, "attempt-activation-parent");
        let (runtime, prompts) = test_acp_runtime_handle(AcpAgent::Cursor, "attempt-act-live");
        let (wait_a_id, nonce_a) = {
            let mut inner = boot.state.inner.lock().unwrap();
            let index = inner.find_session_index(&target).unwrap();
            inner.sessions[index].runtime = SessionRuntime::Acp(runtime);
            inner.delegation_waits.push(
                crate::tests::session_stop_idle_wait::seeded_delegation_wait(
                    "attempt-act-a",
                    &target,
                ),
            );
            let refresh = crate::delegations::refresh_delegation_waits_locked(&mut inner);
            assert_eq!(refresh.dispatch_parents.len(), 1);
            let wait_a_id = refresh.dispatch_parents[0].1.clone();
            let nonce_a = inner.sessions[index]
                .queued_prompt_durability_holds
                .get(&wait_a_id)
                .unwrap()
                .nonce
                .clone();
            boot.state.commit_locked(&mut inner).unwrap();
            (wait_a_id, nonce_a)
        };
        // A's row ACK consumes `row_activation` and starts write-ahead, which
        // `writer` holds in `HandingOff` with a live unsent `attempt_activation`
        // after `in_flight` drops.
        boot.state
            .settle_queued_prompt_durability(&target, &wait_a_id, &nonce_a, Ok(()));
        let held_a_write_ahead = writer.take(crate::tests::prompt_delivery::HeldFence::WriteAhead);
        {
            let inner = boot.state.inner.lock().unwrap();
            let record = &inner.sessions[inner.find_session_index(&target).unwrap()];
            let delivery = record.prompt_deliveries.get(&wait_a_id).unwrap();
            assert_eq!(delivery.disposition, PromptDeliveryDisposition::HandingOff);
            assert!(
                !inner
                    .in_flight_wait_behind_predecessor_wakes
                    .contains_key(&wait_a_id)
            );
            assert!(!crate::prompt_queue::wait_delivery::has_row_activation(
                record, &wait_a_id
            ));
        }
        // Separate refresh settles B while A is in live unsent write-ahead.
        let (wait_b_id, nonce_b) = {
            let mut inner = boot.state.inner.lock().unwrap();
            inner.delegation_waits.push(
                crate::tests::session_stop_idle_wait::seeded_delegation_wait(
                    "attempt-act-b",
                    &target,
                ),
            );
            let refresh = crate::delegations::refresh_delegation_waits_locked(&mut inner);
            assert_eq!(refresh.dispatch_parents.len(), 1);
            let wait_b_id = refresh.dispatch_parents[0].1.clone();
            let target_b = inner
                .wait_behind_predecessor_wakes
                .get(&wait_b_id)
                .expect("separate refresh must track B behind A's live unsent attempt_activation");
            assert!(
                target_b.same_batch_predecessors.contains(&wait_a_id),
                "B's predecessors must include A's live unsent attempt"
            );
            let index = inner.find_session_index(&target).unwrap();
            let nonce_b = inner.sessions[index]
                .queued_prompt_durability_holds
                .get(&wait_b_id)
                .unwrap()
                .nonce
                .clone();
            (wait_b_id, nonce_b)
        };
        // Cancel A before its write-ahead settles, then ACK B and complete B's
        // write-ahead -> B delivers once; stale A write-ahead settles cleanly.
        boot.state
            .cancel_queued_prompt(&target, &wait_a_id)
            .expect("cancel A before write-ahead promotes");
        held_a_write_ahead.finish(Ok(()));
        boot.state
            .settle_queued_prompt_durability(&target, &wait_b_id, &nonce_b, Ok(()));
        let held_b_write_ahead = writer.take(crate::tests::prompt_delivery::HeldFence::WriteAhead);
        held_b_write_ahead.finish(Ok(()));
        let AcpRuntimeCommand::Prompt(wait_b_turn) = phase_sync::receive(
            &prompts,
            "B delivers once after A cancelled during write-ahead",
        ) else {
            panic!("expected wait B prompt");
        };
        assert!(wait_b_turn.prompt.contains("attempt-act-b"));
        finish_active_session_turn(&boot.state, &target);
        assert!(prompts.try_recv().is_err());
        drop(writer);
        boot.state.shutdown_persist_blocking();
    }

    // Part B (boot recovery on unpaused in-process Error without
    // `orphan_error_recovery_eligible`): when a direct peer send failed
    // provider enqueue before boot materialized older mail (`runtime == None`,
    // `status == Error`, `orphan_error_recovery_eligible == false`), a settled
    // wait during boot recovery must NOT drop its exact target.
    {
        let (temp, _project_root, target, mailbox_id, _wait_id, _run_id) =
            seed_persisted_boot_wait("boot-peer-refusal-error-keeps-target", true, false, false);
        let mailbox_id = mailbox_id.expect("unread mailbox seeded");
        let boot = boot_before_listen(temp.path());
        boot.state
            .load_delegation_inventory_observed(|_| {})
            .expect("load inventory");
        boot.state.reconcile_unread_mailbox_wakeups_after_boot();
        let (live_runtime, live_prompts) =
            test_acp_runtime_handle(AcpAgent::Cursor, "peer-refusal-live");
        boot.state
            .install_test_acp_runtime_override(AcpAgent::Cursor, live_runtime);
        let (wait_w_id, nonce_w) = {
            let mut inner = boot.state.inner.lock().unwrap();
            let index = inner.find_session_index(&target).unwrap();
            let record = inner.session_mut_by_index(index).unwrap();
            record.session.status = SessionStatus::Error;
            record.runtime = SessionRuntime::None;
            record.orphan_error_recovery_eligible = false;
            record.orchestrator_auto_dispatch_blocked = false;
            let mut batch = crate::delegations::WaitRefreshBatchState::new();
            let mut rows = Vec::new();
            let wait_record = crate::tests::session_stop_idle_wait::seeded_delegation_wait(
                "peer-refusal-boot-w",
                &target,
            );
            let queued = crate::delegations::queue_native_wait_resume_in_batch_locked(
                &mut inner,
                &target,
                "Wait after peer refusal in Error".to_owned(),
                crate::prompt_queue::wait_delivery::Source::Delegation(&wait_record),
                &mut rows,
                &mut batch,
                true,
            );
            batch.finish(&mut inner);
            let wait_w_id = queued.eligible_prompt_id.expect("wait queued");
            assert!(
                inner.wait_behind_predecessor_wakes.contains_key(&wait_w_id),
                "boot recovery must preserve exact target when Error session is not orphan-eligible"
            );
            let nonce_w = inner.sessions[index]
                .queued_prompt_durability_holds
                .get(&wait_w_id)
                .unwrap()
                .nonce
                .clone();
            boot.state.commit_locked(&mut inner).unwrap();
            (wait_w_id, nonce_w)
        };
        let deferred = boot
            .state
            .release_boot_queue_predecessors_and_wake_continuations();
        boot.state
            .dispatch_boot_deferred_ordinary_wakes(deferred, &HashSet::new());
        boot.state
            .settle_queued_prompt_durability(&target, &wait_w_id, &nonce_w, Ok(()));
        let AcpRuntimeCommand::Prompt(mail_turn) =
            phase_sync::receive(&live_prompts, "preserved target delivers leading M")
        else {
            panic!("expected M");
        };
        assert!(mail_turn.prompt.contains(&mailbox_id));
        finish_active_session_turn(&boot.state, &target);
        let AcpRuntimeCommand::Prompt(wait_turn) =
            phase_sync::receive(&live_prompts, "wait W delivers once after M")
        else {
            panic!("expected W");
        };
        assert!(
            wait_turn
                .prompt
                .contains("Wait after peer refusal in Error")
        );
        finish_active_session_turn(&boot.state, &target);
        assert!(live_prompts.try_recv().is_err());
        boot.state.shutdown_persist_blocking();
    }

    // Part C (idle Stop shortcut prunes own `wait_behind_predecessor_wakes`
    // entry without touching another session's entry).
    {
        let fixture = seed_idle_acp_session_with_dormant_mailbox("idle-stop-prunes-target");
        let other = create_cursor_session(&fixture.state, "idle-stop-other-session");
        let (wait_a_id, _nonce_a) = refresh_single_delegation_wait_for_session(
            &fixture.state,
            &fixture.target,
            "wait-pruned-by-idle-stop",
        );
        let other_wait_id = "idle-stop-other-target".to_owned();
        {
            let mut inner = fixture.state.inner.lock().unwrap();
            assert!(inner.wait_behind_predecessor_wakes.contains_key(&wait_a_id));
            inner.wait_behind_predecessor_wakes.insert(
                other_wait_id.clone(),
                crate::delegations::WaitResumeDispatchTarget {
                    session_id: other.clone(),
                    prompt_id: other_wait_id.clone(),
                    required_intent: "other-intent".to_owned(),
                    active_turn_generation: 0,
                    stop_generation: 0,
                    operator_stop_generation: 0,
                    pause_epoch: 0,
                    same_batch_predecessors: crate::delegations::WaitPredecessorList::default(),
                    boot_recovery_leading_mailboxes: Arc::from([]),
                    expected_runtime_config: None,
                    awaiting_predecessor_reset_retirement: false,
                },
            );
        }
        assert!(
            fixture
                .state
                .stop_idle_waiting_session(&fixture.target)
                .expect("idle Stop succeeds")
                .is_some()
        );
        {
            let inner = fixture.state.inner.lock().unwrap();
            assert!(
                !inner.wait_behind_predecessor_wakes.contains_key(&wait_a_id),
                "idle Stop shortcut must prune its own wait_behind_predecessor_wakes entry"
            );
            assert!(
                inner
                    .wait_behind_predecessor_wakes
                    .contains_key(&other_wait_id),
                "idle Stop must not prune another session's wait target"
            );
        }
        fixture.state.shutdown_persist_blocking();
    }
}

#[test]
fn pre_boot_receipted_wait_preserves_human_send_and_separate_refresh_sees_deferred_predecessor() {
    // Part A: Pre-boot row ACK on a held native wait with
    // `requires_explicit_wake = true` that already bound a confirmed Human Send
    // must preserve the exact confirmed Human Send grant across boot replay so
    // the wait actually starts once without any new prompt or mail.
    {
        let temp = TestTempRoot::create("pre-boot-receipted-wait-explicit-human-send");
        let boot = boot_before_listen(temp.path());
        boot.state
            .load_delegation_inventory_observed(|_| {})
            .expect("load inventory");
        let target = create_cursor_session(&boot.state, "pre-boot-receipted-explicit");
        let (runtime, prompts) =
            test_acp_runtime_handle(AcpAgent::Cursor, "pre-boot-receipted-explicit-live");
        let (wait_id, wait_nonce, _send_id) = {
            let mut inner = boot.state.inner.lock().unwrap();
            assert!(!inner.boot_queue_predecessors_ready);
            let index = inner.find_session_index(&target).unwrap();
            inner.sessions[index].runtime = SessionRuntime::Acp(runtime);
            let wait_record = crate::tests::session_stop_idle_wait::seeded_delegation_wait(
                "explicit-human-grant-wait",
                &target,
            );
            let wait_id = crate::prompt_queue::wait_delivery::queue(
                &mut inner,
                index,
                crate::prompt_queue::wait_delivery::Source::Delegation(&wait_record),
                "Explicit wake wait bound to Human Send".to_owned(),
            )
            .expect("wait queued");
            let initial_carrier_id = inner.next_message_id();
            let record = inner.session_mut_by_index(index).unwrap();
            queue_prompt_on_record_with_source(
                record,
                PendingPrompt {
                    engram_interrupted: false,
                    is_engram_retained: false,
                    attachments: Vec::new(),
                    id: initial_carrier_id.clone(),
                    timestamp: stamp_now(),
                    text: "Initial Human carrier revoked to require explicit wake".to_owned(),
                    expanded_text: None,
                    source: None,
                },
                Vec::new(),
                QueuedPromptSource::Human,
            );
            let mut initial_owner = crate::prompt_queue::QueuedTurnOwner::capture(record).unwrap();
            initial_owner.required_carriers.insert(
                initial_carrier_id.clone(),
                crate::prompt_queue::receipted_prompt_intent(record.queued_prompts.back().unwrap()),
            );
            assert!(crate::prompt_queue::wait_delivery::activate_held_head(
                record,
                &initial_owner
            ));
            boot.state.commit_locked(&mut inner).unwrap();
            drop(inner);
            boot.state
                .cancel_queued_prompt(&target, &initial_carrier_id)
                .expect("cancel initial carrier to set requires_explicit_wake");
            let mut inner = boot.state.inner.lock().unwrap();
            let index = inner.find_session_index(&target).unwrap();
            let send_id = inner.next_message_id();
            let record = inner.session_mut_by_index(index).unwrap();
            queue_prompt_on_record_with_source(
                record,
                PendingPrompt {
                    engram_interrupted: false,
                    is_engram_retained: false,
                    attachments: Vec::new(),
                    id: send_id.clone(),
                    timestamp: stamp_now(),
                    text: "Confirmed Human Send binding held wait".to_owned(),
                    expanded_text: None,
                    source: None,
                },
                Vec::new(),
                QueuedPromptSource::Human,
            );
            let mut owner = crate::prompt_queue::QueuedTurnOwner::capture(record).unwrap();
            let send_intent =
                crate::prompt_queue::receipted_prompt_intent(record.queued_prompts.back().unwrap());
            owner.required_carriers.insert(send_id.clone(), send_intent);
            assert!(crate::prompt_queue::wait_delivery::activate_held_head(
                record, &owner
            ));
            let wait_nonce = record
                .queued_prompt_durability_holds
                .get(&wait_id)
                .unwrap()
                .nonce
                .clone();
            boot.state.commit_locked(&mut inner).unwrap();
            (wait_id, wait_nonce, send_id)
        };

        boot.state
            .settle_queued_prompt_durability(&target, &wait_id, &wait_nonce, Ok(()));
        let deferred = boot
            .state
            .release_boot_queue_predecessors_and_wake_continuations();
        boot.state
            .dispatch_boot_deferred_ordinary_wakes(deferred, &HashSet::new());

        let AcpRuntimeCommand::Prompt(wait_turn) = phase_sync::receive(
            &prompts,
            "pre-boot ReceiptedWait preserves confirmed Human Send grant and starts wait once",
        ) else {
            panic!("expected wait prompt");
        };
        assert!(
            wait_turn
                .prompt
                .contains("Explicit wake wait bound to Human Send")
        );
        finish_active_session_turn(&boot.state, &target);
        let AcpRuntimeCommand::Prompt(human_turn) =
            phase_sync::receive(&prompts, "confirmed Human Send follows wait")
        else {
            panic!("expected Human Send prompt");
        };
        assert!(
            human_turn
                .prompt
                .contains("Confirmed Human Send binding held wait")
        );
        finish_active_session_turn(&boot.state, &target);
        assert!(prompts.try_recv().is_err());
        boot.state.shutdown_persist_blocking();
    }

    // Part B: Pre-boot row ACK on a wait WITHOUT `requires_explicit_wake` bound
    // solely to a confirmed Human Send must keep carrier-revocation semantics:
    // cancelling that sole Human Send during write-ahead revokes dispatch.
    {
        let temp = TestTempRoot::create("pre-boot-receipted-wait-cancel-sole-human-send");
        let mut boot = boot_before_listen(temp.path());
        boot.state
            .load_delegation_inventory_observed(|_| {})
            .expect("load inventory");
        let writer = crate::tests::prompt_delivery::DeliveryWriter::attach(&mut boot.state);
        let target = create_cursor_session(&boot.state, "pre-boot-receipted-revoke");
        let (runtime, prompts) =
            test_acp_runtime_handle(AcpAgent::Cursor, "pre-boot-receipted-revoke-live");
        let (wait_id, wait_nonce, send_id) = {
            let mut inner = boot.state.inner.lock().unwrap();
            assert!(!inner.boot_queue_predecessors_ready);
            let index = inner.find_session_index(&target).unwrap();
            inner.sessions[index].runtime = SessionRuntime::Acp(runtime);
            let wait_record = crate::tests::session_stop_idle_wait::seeded_delegation_wait(
                "revoke-sole-send-wait",
                &target,
            );
            let wait_id = crate::prompt_queue::wait_delivery::queue(
                &mut inner,
                index,
                crate::prompt_queue::wait_delivery::Source::Delegation(&wait_record),
                "Wait bound solely to Human Send".to_owned(),
            )
            .expect("wait queued");
            let send_id = inner.next_message_id();
            let record = inner.session_mut_by_index(index).unwrap();
            queue_prompt_on_record_with_source(
                record,
                PendingPrompt {
                    engram_interrupted: false,
                    is_engram_retained: false,
                    attachments: Vec::new(),
                    id: send_id.clone(),
                    timestamp: stamp_now(),
                    text: "Sole Human Send carrier".to_owned(),
                    expanded_text: None,
                    source: None,
                },
                Vec::new(),
                QueuedPromptSource::Human,
            );
            let mut owner = crate::prompt_queue::QueuedTurnOwner::capture(record).unwrap();
            let send_intent =
                crate::prompt_queue::receipted_prompt_intent(record.queued_prompts.back().unwrap());
            owner.required_carriers.insert(send_id.clone(), send_intent);
            assert!(crate::prompt_queue::wait_delivery::activate_held_head(
                record, &owner
            ));
            let wait_nonce = record
                .queued_prompt_durability_holds
                .get(&wait_id)
                .unwrap()
                .nonce
                .clone();
            boot.state.commit_locked(&mut inner).unwrap();
            (wait_id, wait_nonce, send_id)
        };

        boot.state
            .settle_queued_prompt_durability(&target, &wait_id, &wait_nonce, Ok(()));
        let deferred = boot
            .state
            .release_boot_queue_predecessors_and_wake_continuations();
        boot.state
            .dispatch_boot_deferred_ordinary_wakes(deferred, &HashSet::new());
        let held_write_ahead = writer.take(crate::tests::prompt_delivery::HeldFence::WriteAhead);
        // Cancel the sole Human Send while the wait's write-ahead is in flight.
        boot.state
            .cancel_queued_prompt(&target, &send_id)
            .expect("cancel sole Human Send");
        held_write_ahead.finish(Ok(()));
        boot.state.persist_settlement_lifetime.stop_and_join();
        {
            let inner = boot.state.inner.lock().unwrap();
            let record = &inner.sessions[inner.find_session_index(&target).unwrap()];
            let delivery = record
                .prompt_deliveries
                .get(&wait_id)
                .expect("wait delivery retained after revoked write-ahead");
            assert_eq!(
                delivery.disposition,
                crate::prompt_queue::PromptDeliveryDisposition::Pending,
                "revoked write-ahead must settle and return cleanly to Pending"
            );
            assert!(delivery.turn_generation.is_none());
        }
        assert!(
            prompts.try_recv().is_err(),
            "cancelling the sole confirmed Human Send during write-ahead must revoke dependent wait dispatch"
        );
        drop(writer);
        boot.state.shutdown_persist_blocking();
    }

    // Part C: Separate refresh sees boot-deferred wait predecessor A BOTH while
    // A sits in `boot_deferred_ordinary_wakes` AND while A is extracted for
    // replay with an in-flight token on an attached idle session.
    for timing in ["while-deferred", "while-replaying"] {
        let (temp, _project_root, target, mailbox_id, _wait_id, _run_id) = seed_persisted_boot_wait(
            &format!("separate-refresh-boot-pred-{timing}"),
            true,
            false,
            false,
        );
        let mailbox_id = mailbox_id.expect("unread mailbox seeded");
        let boot = boot_before_listen(temp.path());
        boot.state
            .load_delegation_inventory_observed(|_| {})
            .expect("load inventory");
        boot.state.reconcile_unread_mailbox_wakeups_after_boot();
        let (runtime, prompts) =
            test_acp_runtime_handle(AcpAgent::Cursor, &format!("boot-pred-{timing}-live"));
        let (wait_a_id, nonce_a) = {
            let mut inner = boot.state.inner.lock().unwrap();
            assert!(!inner.boot_queue_predecessors_ready);
            let index = inner.find_session_index(&target).unwrap();
            inner.sessions[index].runtime = SessionRuntime::Acp(runtime);
            let wait_a = crate::tests::session_stop_idle_wait::seeded_delegation_wait(
                &format!("boot-pred-{timing}-a"),
                &target,
            );
            let mut batch = crate::delegations::WaitRefreshBatchState::new();
            let mut rows = Vec::new();
            let queued_a = crate::delegations::queue_native_wait_resume_in_batch_locked(
                &mut inner,
                &target,
                format!("boot-pred-{timing}-a"),
                crate::prompt_queue::wait_delivery::Source::Delegation(&wait_a),
                &mut rows,
                &mut batch,
                false,
            );
            batch.finish(&mut inner);
            let wait_a_id = queued_a.eligible_prompt_id.expect("wait A queued");
            let nonce_a = inner.sessions[index]
                .queued_prompt_durability_holds
                .get(&wait_a_id)
                .unwrap()
                .nonce
                .clone();
            boot.state.commit_locked(&mut inner).unwrap();
            (wait_a_id, nonce_a)
        };
        // ACK A pre-boot -> A moves out of `wait_behind_predecessor_wakes` into
        // `boot_deferred_ordinary_wakes`.
        boot.state
            .settle_queued_prompt_durability(&target, &wait_a_id, &nonce_a, Ok(()));
        let extracted_deferred = if timing == "while-replaying" {
            Some(
                boot.state
                    .release_boot_queue_predecessors_and_wake_continuations(),
            )
        } else {
            None
        };
        // Separate refresh settles B -> must still see live predecessor A!
        let (wait_b_id, nonce_b) = {
            let mut inner = boot.state.inner.lock().unwrap();
            let wait_b = crate::tests::session_stop_idle_wait::seeded_delegation_wait(
                &format!("boot-pred-{timing}-b"),
                &target,
            );
            let mut batch = crate::delegations::WaitRefreshBatchState::new();
            let mut rows = Vec::new();
            let queued_b = crate::delegations::queue_native_wait_resume_in_batch_locked(
                &mut inner,
                &target,
                format!("boot-pred-{timing}-b"),
                crate::prompt_queue::wait_delivery::Source::Delegation(&wait_b),
                &mut rows,
                &mut batch,
                false,
            );
            batch.finish(&mut inner);
            let wait_b_id = queued_b.eligible_prompt_id.expect("wait B queued");
            let target_b = inner
                .wait_behind_predecessor_wakes
                .get(&wait_b_id)
                .expect("separate refresh must track B behind boot-deferred/replaying A");
            assert!(
                target_b.same_batch_predecessors.contains(&wait_a_id),
                "B ({timing}) must include boot-deferred/replaying A in predecessors"
            );
            let index = inner.find_session_index(&target).unwrap();
            let nonce_b = inner.sessions[index]
                .queued_prompt_durability_holds
                .get(&wait_b_id)
                .unwrap()
                .nonce
                .clone();
            boot.state.commit_locked(&mut inner).unwrap();
            (wait_b_id, nonce_b)
        };
        // Cancel A and ACK B -> M then B must deliver once on attached Idle.
        boot.state
            .cancel_queued_prompt(&target, &wait_a_id)
            .expect("cancel A");
        boot.state
            .settle_queued_prompt_durability(&target, &wait_b_id, &nonce_b, Ok(()));
        let deferred = extracted_deferred.unwrap_or_else(|| {
            boot.state
                .release_boot_queue_predecessors_and_wake_continuations()
        });
        boot.state
            .dispatch_boot_deferred_ordinary_wakes(deferred, &HashSet::new());

        let AcpRuntimeCommand::Prompt(mail_turn) =
            phase_sync::receive(&prompts, "leading M delivers once")
        else {
            panic!("expected M");
        };
        assert!(mail_turn.prompt.contains(&mailbox_id));
        finish_active_session_turn(&boot.state, &target);
        let AcpRuntimeCommand::Prompt(wait_b_turn) =
            phase_sync::receive(&prompts, "B delivers once after M")
        else {
            panic!("expected B");
        };
        assert!(
            wait_b_turn
                .prompt
                .contains(&format!("boot-pred-{timing}-b"))
        );
        finish_active_session_turn(&boot.state, &target);
        assert!(prompts.try_recv().is_err());
        {
            let inner = boot.state.inner.lock().unwrap();
            assert!(
                !inner
                    .wait_predecessor_dependencies
                    .contains_key(&(target.clone(), wait_b_id.clone())),
                "successful promotion of B must retire its wait_predecessor_dependencies entry"
            );
            assert!(
                !inner
                    .in_flight_wait_behind_predecessor_wakes
                    .contains_key(&wait_a_id),
                "extracted replay in-flight token for A must be released after replay"
            );
        }
        boot.state.shutdown_persist_blocking();
    }

    // Part D: Config snapshot includes Kimi/OpenCode/Gemini requested+inherited
    // dispatch settings and ignores display-only observations (`kimi_current_*`,
    // `gemini_reasoning.current`/`options`/`catalog_observed`).
    {
        let temp = TestTempRoot::create("reset-config-snapshot-kimi-and-observations");
        let boot = boot_before_listen(temp.path());
        boot.state
            .run_post_listen_boot()
            .expect("post-listen boot completes");
        let target = create_cursor_session(&boot.state, "config-snapshot-kimi");
        let mut inner = boot.state.inner.lock().unwrap();
        let index = inner.find_session_index(&target).unwrap();
        let base = crate::runtime::process_tree::dedicated_reset_runtime_config_snapshot(
            &inner.sessions[index],
        );
        // Display-only observation refresh must NOT change snapshot.
        inner.sessions[index].session.kimi_current_mode = Some("agent".to_owned());
        inner.sessions[index].session.kimi_current_effort = Some("high".to_owned());
        inner.sessions[index].session.gemini_reasoning.current = Some("high".to_owned());
        inner.sessions[index]
            .session
            .gemini_reasoning
            .catalog_observed = true;
        let after_obs = crate::runtime::process_tree::dedicated_reset_runtime_config_snapshot(
            &inner.sessions[index],
        );
        assert_eq!(
            base, after_obs,
            "display-only observations must not invalidate reset config snapshot"
        );
        // Dispatch-controlling Kimi mode change MUST change snapshot.
        inner.sessions[index].session.kimi_mode = Some(crate::wire::KimiMode::Plan);
        let after_kimi_mode = crate::runtime::process_tree::dedicated_reset_runtime_config_snapshot(
            &inner.sessions[index],
        );
        assert_ne!(
            base, after_kimi_mode,
            "dispatch-controlling kimi_mode change must invalidate reset config snapshot"
        );
        // Check remaining dispatch-controlling Kimi/OpenCode/Gemini fields too.
        inner.sessions[index].session.kimi_mode = None;
        inner.sessions[index].session.kimi_effort = Some("high".to_owned());
        assert_ne!(
            base,
            crate::runtime::process_tree::dedicated_reset_runtime_config_snapshot(
                &inner.sessions[index]
            )
        );
        inner.sessions[index].session.kimi_effort = None;
        inner.sessions[index].session.kimi_approval_mode =
            Some(crate::wire::KimiApprovalMode::AutoApprove);
        assert_ne!(
            base,
            crate::runtime::process_tree::dedicated_reset_runtime_config_snapshot(
                &inner.sessions[index]
            )
        );
        inner.sessions[index].session.kimi_approval_mode = None;
        inner.sessions[index].session.opencode_approval_mode =
            Some(crate::wire::OpenCodeApprovalMode::AutoApprove);
        assert_ne!(
            base,
            crate::runtime::process_tree::dedicated_reset_runtime_config_snapshot(
                &inner.sessions[index]
            )
        );
        inner.sessions[index].session.opencode_approval_mode = None;
        inner.sessions[index].session.gemini_reasoning.requested = Some("high".to_owned());
        assert_ne!(
            base,
            crate::runtime::process_tree::dedicated_reset_runtime_config_snapshot(
                &inner.sessions[index]
            )
        );
        inner.sessions[index].session.gemini_reasoning.requested = None;
        inner.sessions[index].session.gemini_reasoning.inherited = Some("medium".to_owned());
        assert_ne!(
            base,
            crate::runtime::process_tree::dedicated_reset_runtime_config_snapshot(
                &inner.sessions[index]
            )
        );
        drop(inner);
        boot.state.shutdown_persist_blocking();
    }
}

#[test]
fn completed_reset_pause_and_withdrawal_dependency_cleanup_preserve_fences() {
    // Part A: `pause_after_completed_reset_if_still_owned` pauses visibly with
    // `RuntimeResetFailed` when caller still owns the completed reset, and
    // refuses to overwrite a newer operator Stop, pause, runtime, or turn.
    {
        let temp = TestTempRoot::create("completed-reset-pause-ownership");
        let boot = boot_before_listen(temp.path());
        boot.state
            .run_post_listen_boot()
            .expect("post-listen boot completes");
        let target = create_cursor_session(&boot.state, "completed-reset-pause-target");
        let (reset_gen, turn_gen, op_stop, pause_epoch) = {
            let inner = boot.state.inner.lock().unwrap();
            let record = &inner.sessions[inner.find_session_index(&target).unwrap()];
            (
                record.runtime_stop_generation,
                record.active_turn_generation,
                record.operator_stop_generation,
                record.auto_dispatch_pause_epoch,
            )
        };
        // Stale reset generation must not pause.
        crate::turn::pause_after_completed_reset_if_still_owned(
            &boot.state,
            &target,
            "prompt-a",
            reset_gen + 1,
            turn_gen,
            Some(op_stop),
            pause_epoch,
        );
        {
            let inner = boot.state.inner.lock().unwrap();
            let record = &inner.sessions[inner.find_session_index(&target).unwrap()];
            assert!(!record.orchestrator_auto_dispatch_blocked);
        }
        // Newer operator Stop generation must not be overwritten.
        crate::turn::pause_after_completed_reset_if_still_owned(
            &boot.state,
            &target,
            "prompt-a",
            reset_gen,
            turn_gen,
            Some(op_stop + 1),
            pause_epoch,
        );
        {
            let inner = boot.state.inner.lock().unwrap();
            let record = &inner.sessions[inner.find_session_index(&target).unwrap()];
            assert!(!record.orchestrator_auto_dispatch_blocked);
        }
        // Exact still-owned completed reset sets visible `RuntimeResetFailed`.
        crate::turn::pause_after_completed_reset_if_still_owned(
            &boot.state,
            &target,
            "prompt-a",
            reset_gen,
            turn_gen,
            Some(op_stop),
            pause_epoch,
        );
        {
            let inner = boot.state.inner.lock().unwrap();
            let record = &inner.sessions[inner.find_session_index(&target).unwrap()];
            assert!(record.orchestrator_auto_dispatch_blocked);
            assert_eq!(
                record.queue_pause_reason.as_ref().map(|r| r.cause),
                Some(crate::prompt_queue::QueuePauseCause::RuntimeResetFailed)
            );
        }
        boot.state.shutdown_persist_blocking();
    }

    // Part B: `retire_wait_predecessor_dependency` locally prunes
    // `failed_wait_withdrawal_predecessors` only once no dependency,
    // wait-behind, boot-deferred, or in-flight reference remains.
    {
        let temp = TestTempRoot::create("withdrawal-dependency-local-pruning");
        let boot = boot_before_listen(temp.path());
        boot.state
            .run_post_listen_boot()
            .expect("post-listen boot completes");
        let target = create_cursor_session(&boot.state, "withdrawal-prune-target");
        {
            let mut inner = boot.state.inner.lock().unwrap();
            inner.record_wait_predecessor_dependencies(
                &target,
                "prompt-b",
                vec!["prompt-a".to_owned()],
            );
            inner.record_wait_predecessor_dependencies(
                &target,
                "prompt-c",
                vec!["prompt-a".to_owned()],
            );
            inner.note_failed_wait_withdrawal_predecessor(&target, "prompt-a");
            assert!(inner.has_failed_wait_withdrawal_predecessor(&target, "prompt-a"));
            // Retiring B while C still references A must retain A's tombstone.
            inner.retire_wait_predecessor_dependency(&target, "prompt-b");
            assert!(
                !inner
                    .wait_predecessor_dependencies
                    .contains_key(&(target.clone(), "prompt-b".to_owned()))
            );
            assert!(
                inner.has_failed_wait_withdrawal_predecessor(&target, "prompt-a"),
                "sibling C still depends on A, so A's failed withdrawal must remain"
            );
            // While an in-flight token exists for C, retiring C must still
            // retain A's tombstone; releasing the final token retries local
            // pruning immediately without recreating any dependency.
            let token = inner.claim_in_flight_wait_behind_predecessor_wake("prompt-c");
            inner.retire_wait_predecessor_dependency(&target, "prompt-c");
            assert!(
                inner.has_failed_wait_withdrawal_predecessor(&target, "prompt-a"),
                "in-flight wake for C must keep A's failed withdrawal tombstone"
            );
            inner.release_in_flight_wait_behind_predecessor_wake("prompt-c", token);
            assert!(
                !inner.has_failed_wait_withdrawal_predecessor(&target, "prompt-a"),
                "releasing the final in-flight token must locally prune A's failed withdrawal tombstone"
            );
        }
        boot.state.shutdown_persist_blocking();
    }
}
