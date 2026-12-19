//! Boot-deferred Human Send precedence, pause guards, relay and federation
//! wake precedence, carrier checks, and predecessor prefix sharing tests.
//!
//! Owns these tests only; shared fixtures live in `super` (`settled_delivery.rs`).

use super::*;

#[test]
fn boot_deferred_unpaused_human_send_preserves_explicit_claude_declaration_check_and_pause_guard() {
    #[derive(Clone, Copy)]
    enum ReplayCase {
        DeclarationReadFails,
        PausedBeforeBootRelease,
        CancelledBeforeBootRelease,
    }

    struct ClaudeHookCleanup;
    impl Drop for ClaudeHookCleanup {
        fn drop(&mut self) {
            TEST_CLAUDE_EXECUTABLE.with(|slot| slot.replace(None));
            TEST_DEDICATED_COMMAND_INSPECTOR.with(|slot| slot.replace(None));
            TEST_CLAUDE_BEFORE_DECLARATION_READ.with(|slot| slot.replace(None));
        }
    }

    for case in [
        ReplayCase::DeclarationReadFails,
        ReplayCase::PausedBeforeBootRelease,
        ReplayCase::CancelledBeforeBootRelease,
    ] {
        let _cleanup = ClaudeHookCleanup;
        let label = match case {
            ReplayCase::DeclarationReadFails => "boot-unpaused-human-send-claude-decl-fail",
            ReplayCase::PausedBeforeBootRelease => "boot-unpaused-human-send-claude-paused",
            ReplayCase::CancelledBeforeBootRelease => "boot-unpaused-human-send-claude-cancelled",
        };
        let temp = TestTempRoot::create(label);
        let project_root = temp.path().join("repo");
        fs::create_dir_all(&project_root).expect("create project root");
        let declaration = project_root.join(".engram-project");
        fs::write(&declaration, "github.com/example/boot-human-claude\n")
            .expect("write .engram-project");

        let mut inner = StateInner::new();
        let project_id = inner
            .create_project(
                Some("ClaudeBoot".to_owned()),
                project_root.to_string_lossy().into_owned(),
                LOCAL_REMOTE_ID.to_owned(),
            )
            .id;
        inner
            .projects
            .iter_mut()
            .find(|project| project.id == project_id)
            .expect("project exists")
            .engram = Some(EngramProjectSettings {
            enabled: true,
            execution_observability: true,
            binary_path: Some("C:/tools/engram.exe".to_owned()),
            home: Some("C:/engram-home".to_owned()),
            deadline_ms: Some(250),
            ..EngramProjectSettings::default()
        });
        inner.preferences.engram.developer_name = "boot-human-claude-test".to_owned();
        let session_id = inner
            .create_session(
                Agent::Claude,
                Some("ClaudeRoot".to_owned()),
                project_root.to_string_lossy().into_owned(),
                Some(project_id.clone()),
                None,
            )
            .session
            .id;
        {
            let index = inner.find_session_index(&session_id).unwrap();
            let record = inner.session_mut_by_index(index).unwrap();
            // Seed a preexisting queued Human head so a new explicit Human Send
            // on an unpaused session hits the Human-head boot fence.
            queue_prompt_on_record_with_source(
                record,
                PendingPrompt {
                    engram_interrupted: false,
                    is_engram_retained: false,
                    attachments: Vec::new(),
                    id: "existing-human-head".to_owned(),
                    timestamp: stamp_now(),
                    text: "Existing queued human head".to_owned(),
                    expanded_text: None,
                    source: None,
                },
                Vec::new(),
                QueuedPromptSource::Human,
            );
            sync_pending_prompts(record);
        }
        let state_path = temp.path().join("termal.sqlite");
        persist_state(&state_path, &inner).expect("persist Claude boot state");

        let mut state = AppState::new_before_listen_with_paths(
            temp.path().to_string_lossy().into_owned(),
            temp.path().join("termal.sqlite"),
            temp.path().join("orchestrators.json"),
        )
        .expect("boot state before listen");
        state.select_test_scripted_engram_budget_clock();
        // Enable runtime spawning and intercept the Claude launch command so
        // only the strict per-launch Engram declaration check can refuse launch
        // in `DeclarationReadFails` (a fallback to the shared cache would hit
        // the launch inspector and fail the assertion below).
        state.agent_runtime_spawning_enabled = true;
        let (launch_tx, launch_rx) = mpsc::sync_channel::<()>(1);
        let unused_claude = temp.path().join("unused-claude");
        TEST_CLAUDE_EXECUTABLE.with(|slot| slot.replace(Some(unused_claude)));
        TEST_DEDICATED_COMMAND_INSPECTOR.with(|slot| {
            slot.replace(Some(Box::new(move |_command| {
                let _ = launch_tx.send(());
                bail!("fixture stopped before Claude process launch")
            })));
        });
        state
            .load_delegation_inventory_observed(|_| {})
            .expect("load inventory");

        // Warm the shared metadata/cache path while `.engram-project` is valid,
        // so only the strict explicit-launch declaration check catches the
        // read failure injected during replay.
        assert!(
            state.refresh_engram_project_declaration_for_session_off_lock(&session_id),
            "warmed shared cache must see valid .engram-project before replay"
        );

        // Submit an explicit Human Send while the queue is UNPAUSED and boot is
        // still fenced (`boot_queue_predecessors_ready == false`).
        let result = state
            .dispatch_human_turn(
                &session_id,
                SendMessageRequest {
                    text: "Follow-up explicit Human Send".to_owned(),
                    expanded_text: None,
                    attachments: Vec::new(),
                    source_session_id: None,
                    source_mailbox: None,
                },
            )
            .expect("unpaused Human Send queues behind existing Human head during boot");
        assert!(matches!(result, DispatchTurnResult::Queued));

        let send_prompt_id = {
            let inner = state.inner.lock().unwrap();
            let index = inner.find_session_index(&session_id).unwrap();
            let record = &inner.sessions[index];
            assert_eq!(record.queued_prompts.len(), 2);
            assert!(
                !record.orchestrator_auto_dispatch_blocked,
                "session started unpaused"
            );
            let deferred_list = inner
                .boot_deferred_ordinary_wakes
                .get(&session_id)
                .expect("Human Send recorded a boot-deferred Owned wake");
            assert!(deferred_list.iter().any(|wake| matches!(
                wake,
                BootDeferredOrdinaryWake::Owned {
                    allow_pause_override: false,
                    resume_intent: Some(QueuedResumeIntent::HumanSend(_)),
                    ..
                }
            )));
            record.queued_prompts[1].pending_prompt.id.clone()
        };

        let saved_declaration = project_root.join("saved-engram-project");
        match case {
            ReplayCase::DeclarationReadFails => {
                // Swap `.engram-project` for a directory right after the strict
                // pre-read metadata check so the strict read itself fails with
                // `Engram eligibility is unavailable because TermAl could not inspect ...`.
                let saved_for_hook = saved_declaration.clone();
                TEST_CLAUDE_BEFORE_DECLARATION_READ.with(|slot| {
                    slot.replace(Some(Box::new(move |path| {
                        assert!(fs::metadata(path).unwrap().is_file());
                        fs::rename(path, &saved_for_hook).unwrap();
                        fs::create_dir(path).unwrap();
                    })));
                });
            }
            ReplayCase::PausedBeforeBootRelease => {
                let mut inner = state.inner.lock().unwrap();
                let index = inner.find_session_index(&session_id).unwrap();
                inner.sessions[index].set_auto_dispatch_blocked(true);
                state.commit_locked(&mut inner).unwrap();
            }
            ReplayCase::CancelledBeforeBootRelease => {
                state
                    .cancel_queued_prompt(&session_id, &send_prompt_id)
                    .expect("cancel accepted Human Send before boot release");
            }
        }

        let deferred = state.release_boot_queue_predecessors_and_wake_continuations();
        state.dispatch_boot_deferred_ordinary_wakes(deferred, &HashSet::new());

        assert!(
            launch_rx.try_recv().is_err(),
            "Claude launch must not be attempted for {label}"
        );
        let inner = state.inner.lock().unwrap();
        let index = inner.find_session_index(&session_id).unwrap();
        let record = &inner.sessions[index];
        assert!(
            matches!(record.runtime, SessionRuntime::None),
            "Claude must not launch for {label}"
        );
        match case {
            ReplayCase::DeclarationReadFails => {
                assert_eq!(record.session.status, SessionStatus::Error);
                assert!(
                    record.orchestrator_auto_dispatch_blocked,
                    "declaration failure during explicit Human Send replay must pause auto-dispatch"
                );
                assert!(
                    record
                        .session
                        .preview
                        .contains("Engram eligibility is unavailable")
                        && record.session.preview.contains("TermAl could not inspect"),
                    "expected strict Claude declaration-read failure preview, got: {}",
                    record.session.preview
                );
                assert_eq!(record.queued_prompts.len(), 2);
            }
            ReplayCase::PausedBeforeBootRelease => {
                assert_eq!(record.session.status, SessionStatus::Idle);
                assert!(record.orchestrator_auto_dispatch_blocked);
                assert_eq!(record.queued_prompts.len(), 2);
            }
            ReplayCase::CancelledBeforeBootRelease => {
                assert_eq!(record.session.status, SessionStatus::Idle);
                assert_eq!(record.queued_prompts.len(), 1);
                assert_eq!(
                    record.queued_prompts[0].pending_prompt.id,
                    "existing-human-head"
                );
            }
        }
        drop(inner);
        state.shutdown_persist_blocking();
    }
}

#[test]
fn boot_owned_replay_recaptures_when_leading_mailbox_removed_before_runtime_reset() {
    struct ResetHookCleanup;
    impl Drop for ResetHookCleanup {
        fn drop(&mut self) {
            TEST_BEFORE_ORDINARY_RUNTIME_RESET.with(|slot| slot.borrow_mut().take());
        }
    }
    let _cleanup = ResetHookCleanup;

    let (temp, _project_root, target, _mailbox_id, wait_id, run_id) =
        seed_persisted_boot_wait("owned-replay-removed-mail-before-reset", true, false, false);
    let boot = boot_before_listen(temp.path());
    boot.state
        .load_delegation_inventory_observed(|_| {})
        .expect("load inventory");

    // Attach a live idle runtime so only `BootDeferredOrdinaryWake::Owned`
    // drives the queue at boot release (orphan scan skips attached runtimes).
    let (runtime, prompts) = test_acp_runtime_handle(AcpAgent::Cursor, "removed-mail-before-reset");
    {
        let mut inner = boot.state.inner.lock().unwrap();
        let index = inner.find_session_index(&target).unwrap();
        inner.sessions[index].runtime = SessionRuntime::Acp(runtime);
        inner.sessions[index].session.status = SessionStatus::Idle;
    }

    // Seed the persisted pre-boot workflow prompt, materialize older unread
    // mail ahead of it, and release boot readiness.
    let _ = seed_pre_boot_queued_workflow_prompt(&boot.state, &target, &wait_id, &run_id, true);
    boot.state.reconcile_unread_mailbox_wakeups_after_boot();
    let deferred = boot
        .state
        .release_boot_queue_predecessors_and_wake_continuations();

    // Remove the leading mailbox wake inside the exact window between initial
    // owner validation (`turn_dispatch.rs:1645`) and runtime-reset owner check
    // (`process_tree.rs:970`), forcing `OrdinaryQueueOwnerChanged` on attempt 1.
    let state_for_hook = boot.state.clone();
    let target_for_hook = target.clone();
    TEST_BEFORE_ORDINARY_RUNTIME_RESET.with(|slot| {
        slot.replace(Some(Arc::new(move || {
            let mailbox_prompt_id = {
                let inner = state_for_hook.inner.lock().unwrap();
                let index = inner.find_session_index(&target_for_hook).unwrap();
                let head = inner.sessions[index]
                    .queued_prompts
                    .front()
                    .expect("leading mailbox prompt present before reset");
                assert!(head.source.is_mailbox());
                head.pending_prompt.id.clone()
            };
            state_for_hook
                .cancel_queued_prompt(&target_for_hook, &mailbox_prompt_id)
                .expect("remove leading mailbox prompt before runtime reset");
        })));
    });

    boot.state
        .dispatch_boot_deferred_ordinary_wakes(deferred, &HashSet::new());

    // Bounded recapture catches `OrdinaryQueueOwnerChanged`, re-verifies the
    // intact settled wait and epochs, and starts the settled wait once.
    let AcpRuntimeCommand::Prompt(turn_1) = phase_sync::receive(
        &prompts,
        "settled wait starts via bounded recapture after pre-reset mailbox removal",
    ) else {
        panic!("expected settled wait turn");
    };
    assert!(turn_1.prompt.contains(&wait_id));
    assert!(turn_1.prompt.contains(&run_id));
    finish_active_session_turn(&boot.state, &target);
    assert!(prompts.try_recv().is_err());
}

#[test]
fn batch_settled_test_run_waits_cancelling_first_still_delivers_second_wait() {
    for cancel_both in [false, true] {
        let label = if cancel_both {
            "batch-waits-cancel-both"
        } else {
            "batch-waits-cancel-first-deliver-second"
        };
        let (temp, project_root, target, _mailbox_id, wait_id_1, run_id_1) =
            seed_persisted_boot_wait(label, true, false, false);
        let run_id_2 = "test-boot-settled-run-2".to_owned();
        let wait_id_2 = "test-run-wait-boot-settled-2".to_owned();
        write_settled_run(&project_root, &run_id_2);

        let boot = boot_before_listen(temp.path());
        boot.state
            .load_delegation_inventory_observed(|_| {})
            .expect("load inventory");

        let (runtime, prompts) = test_acp_runtime_handle(AcpAgent::Cursor, label);
        {
            let mut inner = boot.state.inner.lock().unwrap();
            let index = inner.find_session_index(&target).unwrap();
            inner.sessions[index].runtime = SessionRuntime::Acp(runtime);
            inner.sessions[index].session.status = SessionStatus::Idle;
            inner.test_run_waits.push(persisted_wait_record(
                &wait_id_2,
                &target,
                &project_root,
                &run_id_2,
            ));
            boot.state.commit_locked(&mut inner).unwrap();
        }

        // Complete boot with a dormant recovered mailbox wake already queued.
        boot.state.reconcile_unread_mailbox_wakeups_after_boot();
        let _ = boot
            .state
            .release_boot_queue_predecessors_and_wake_continuations();
        assert!(prompts.try_recv().is_err());

        // Cancel W1 (or both W1 and W2) in the gap after `refresh_test_run_waits`
        // commits/unlocks and immediately before `dispatch_test_run_wait_resumes`.
        let state_for_hook = boot.state.clone();
        let target_for_hook = target.clone();
        let w1_marker = format!("`{wait_id_1}`");
        let w2_marker = format!("`{wait_id_2}`");
        TEST_BEFORE_TEST_RUN_WAIT_DISPATCH.with(|slot| {
            slot.replace(Some(Arc::new(move || {
                let to_cancel: Vec<String> = {
                    let inner = state_for_hook.inner.lock().unwrap();
                    let index = inner.find_session_index(&target_for_hook).unwrap();
                    inner.sessions[index]
                        .queued_prompts
                        .iter()
                        .filter(|queued| {
                            queued.source == QueuedPromptSource::Orchestrator
                                && (queued.pending_prompt.text.contains(&w1_marker)
                                    || (cancel_both
                                        && queued.pending_prompt.text.contains(&w2_marker)))
                        })
                        .map(|queued| queued.pending_prompt.id.clone())
                        .collect()
                };
                assert_eq!(to_cancel.len(), if cancel_both { 2 } else { 1 });
                for prompt_id in to_cancel {
                    state_for_hook
                        .cancel_queued_prompt(&target_for_hook, &prompt_id)
                        .expect("cancel settled batch wait prompt before dispatch");
                }
            })));
        });

        boot.state
            .refresh_test_runs_with(&|_, _| false, &|inner, event| {
                boot.state.publish_delta_locked(inner, event.clone())
            });
        let refresh = boot.state.refresh_test_run_waits();
        assert!(refresh.revision.is_some());

        if cancel_both {
            assert!(
                prompts.try_recv().is_err(),
                "cancelling both settled waits in a batch must leave dormant mailbox head untouched"
            );
            let inner = boot.state.inner.lock().unwrap();
            let index = inner.find_session_index(&target).unwrap();
            assert_eq!(inner.sessions[index].queued_prompts.len(), 1);
            assert!(inner.sessions[index].queued_prompts[0].source.is_mailbox());
        } else {
            let AcpRuntimeCommand::Prompt(turn_1) = phase_sync::receive(
                &prompts,
                "intact second batch wait activates leading mailbox head in FIFO order",
            ) else {
                panic!("expected leading mailbox turn first");
            };
            assert!(turn_1.prompt.contains("TermAl mailbox notification"));
            finish_active_session_turn(&boot.state, &target);

            let AcpRuntimeCommand::Prompt(turn_2) = phase_sync::receive(
                &prompts,
                "intact second batch wait runs once after leading mailbox turn finishes",
            ) else {
                panic!("expected second batch wait turn second");
            };
            assert!(turn_2.prompt.contains(&wait_id_2));
            assert!(turn_2.prompt.contains(&run_id_2));
            assert!(!turn_2.prompt.contains(&format!("`{run_id_1}`")));
            finish_active_session_turn(&boot.state, &target);
            assert!(prompts.try_recv().is_err());
        }
    }
}

#[test]
fn boot_deferred_federation_wake_disabled_with_older_local_mail_does_not_wake_dormant_mail() {
    let (temp, _project_root, target, _mailbox_id, _wait_id, _run_id) =
        seed_persisted_boot_wait("boot-fed-wake-disabled-with-local-mail", true, false, false);
    let boot = boot_before_listen(temp.path());
    boot.state
        .load_delegation_inventory_observed(|_| {})
        .expect("load inventory");

    let (runtime, prompts) = test_acp_runtime_handle(AcpAgent::Cursor, "fed-disabled-local-mail");
    let central_identity = FederationHostIdentity {
        host_id: "11111111-1111-4111-8111-111111111111".to_owned(),
        host_generation: 1,
    };
    let mut peer_record = federation_registry::peer(8787);
    peer_record.identity = central_identity.clone();
    peer_record.enrollment_generation = 1;
    peer_record.membership = FederationMembershipState::Active;
    let live_owner = {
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
        let operation = FederationExecutorOperation {
            central_host_id: central_identity.host_id.clone(),
            central_epoch: central_identity.host_generation,
            operation_key: "op-boot-fed-disabled-mail".to_owned(),
            target_host_id: local_identity.host_id,
            enrollment_generation: 1,
            session_id: target.clone(),
            creation_id: "creation-boot-fed-disabled".to_owned(),
            placement_generation: 1,
            command_kind: "wake".to_owned(),
            payload: "Remote federation wake carrier".to_owned(),
        };
        let carrier_prompt_id = operation.queue_identity();
        let record = inner.session_mut_by_index(index).unwrap();
        record.runtime = SessionRuntime::Acp(runtime);
        record.session.status = SessionStatus::Idle;
        record.federation_mailbox_binding = Some(operation.mailbox_binding());
        queue_prompt_on_record_with_source(
            record,
            PendingPrompt {
                engram_interrupted: false,
                is_engram_retained: false,
                attachments: Vec::new(),
                id: carrier_prompt_id.clone(),
                timestamp: stamp_now(),
                text: "Remote federation wake carrier".to_owned(),
                expanded_text: None,
                source: None,
            },
            Vec::new(),
            QueuedPromptSource::User,
        );
        record.prompt_deliveries.insert_mut(
            carrier_prompt_id,
            PromptDelivery {
                remote_prompt: None,
                federation_operation: Some(operation.clone()),
                federation_handoff_started: false,
                disposition: PromptDeliveryDisposition::Pending,
                attempt: 0,
                write_ahead: "wa-boot-fed-disabled-mail".to_owned(),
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
        sync_pending_prompts(record);
        boot.state.commit_locked(&mut inner).unwrap();
        let record = &inner.sessions[index];
        FederationExecutorLiveOwner {
            queue: QueuedTurnOwner::capture(record).expect("capture federation queue owner"),
            operation,
            stop_generation: record.runtime_stop_generation,
            pause_epoch: record.auto_dispatch_pause_epoch,
            signal: Arc::new(FederationExecutorWakeSignal::default()),
        }
    };
    boot.state
        .mailbox_store
        .admit_federation_executor_operation(&live_owner.operation, || Ok(()))
        .expect("admit remote federation operation into mailbox store");

    // Defer the federation wake during pre-readiness boot.
    assert!(
        boot.state
            .dispatch_next_queued_turn_for_federation_wake(&target, live_owner)
            .expect("federation wake defers cleanly")
            .is_none()
    );

    // Disable federation BEFORE boot materializes the older local mailbox wake
    // ahead of the federation carrier and releases boot readiness.
    {
        let mut inner = boot.state.inner.lock().unwrap();
        inner.preferences.federation.enabled = false;
        boot.state.commit_locked(&mut inner).unwrap();
    }

    boot.state.reconcile_unread_mailbox_wakeups_after_boot();
    let deferred = boot
        .state
        .release_boot_queue_predecessors_and_wake_continuations();
    boot.state
        .dispatch_boot_deferred_ordinary_wakes(deferred, &HashSet::new());

    assert!(
        prompts.try_recv().is_err(),
        "disabling federation before boot release must prevent a displaced federation wake from starting dormant local mail"
    );
    let inner = boot.state.inner.lock().unwrap();
    let index = inner.find_session_index(&target).unwrap();
    assert_eq!(inner.sessions[index].session.status, SessionStatus::Idle);
    assert_eq!(inner.sessions[index].queued_prompts.len(), 2);
    assert!(inner.sessions[index].queued_prompts[0].source.is_mailbox());
}

#[test]
fn active_turn_completion_during_boot_with_ack_rewritten_mailbox_head_still_delivers_settled_wait_on_attached_runtime()
 {
    struct HookCleanup;
    impl Drop for HookCleanup {
        fn drop(&mut self) {
            TEST_BOOT_RESET_HELD_BOUNDARY.with(|slot| slot.borrow_mut().take());
        }
    }

    #[derive(Clone, Copy)]
    enum GapAction {
        AckAfterDeferral,
        AckInHeldGap,
        CancelMailAndReleaseBootInHeldGap,
    }

    for action in [
        GapAction::AckAfterDeferral,
        GapAction::AckInHeldGap,
        GapAction::CancelMailAndReleaseBootInHeldGap,
    ] {
        let _cleanup = HookCleanup;
        let label = match action {
            GapAction::AckAfterDeferral => "active-boot-ack-rewrites-mail-head",
            GapAction::AckInHeldGap => "active-boot-ack-in-held-gap",
            GapAction::CancelMailAndReleaseBootInHeldGap => "active-boot-cancel-mail-release-gap",
        };
        let (temp, _project_root, target, mailbox_id, wait_id, run_id) =
            seed_persisted_boot_wait(label, true, false, false);
        let mailbox_id = mailbox_id.expect("unread mailbox seeded");
        let boot = boot_before_listen(temp.path());
        boot.state
            .load_delegation_inventory_observed(|_| {})
            .expect("load inventory");

        // Attach a live runtime and start Turn 0 BEFORE boot readiness, so the
        // session is Active when the wait settles and the orphan scan will skip it.
        let (runtime, prompts) = test_acp_runtime_handle(AcpAgent::Cursor, label);
        boot.state
            .install_test_acp_runtime_override(AcpAgent::Cursor, runtime);
        let dispatch = match boot
            .state
            .dispatch_human_turn(&target, human_send_request("Pre-boot active turn"))
            .expect("start initial active turn on empty queue during boot")
        {
            DispatchTurnResult::Dispatched(d) | DispatchTurnResult::DispatchedAfterQueue(d) => d,
            DispatchTurnResult::Queued => {
                panic!("expected immediate dispatch for initial active turn")
            }
        };
        assert!(matches!(
            deliver_turn_dispatch(&boot.state, dispatch),
            TurnDispatchDeliveryOutcome::Delivered
        ));
        let AcpRuntimeCommand::Prompt(turn_0) =
            phase_sync::receive(&prompts, "initial active turn reaches attached runtime")
        else {
            panic!("expected initial active turn prompt");
        };
        assert!(turn_0.prompt.contains("Pre-boot active turn"));

        // While Turn 0 is Active and boot is still fenced:
        // 1. Materialize the unread mailbox wake (seq 1) ahead of the wait.
        // 2. Seed the persisted workflow prompt behind it (because status is
        //    Active, no Owned wake is recorded yet).
        boot.state.reconcile_unread_mailbox_wakeups_after_boot();
        let _ =
            seed_pre_boot_queued_workflow_prompt(&boot.state, &target, &wait_id, &run_id, false);

        let leading_mail_prompt_id = {
            let inner = boot.state.inner.lock().unwrap();
            let record = &inner.sessions[inner.find_session_index(&target).unwrap()];
            assert_eq!(record.session.status, SessionStatus::Active);
            assert_eq!(record.queued_prompts.len(), 2);
            assert!(record.queued_prompts[0].source.is_mailbox());
            assert_eq!(
                record.queued_prompts[1].source,
                QueuedPromptSource::Orchestrator
            );
            record.queued_prompts[0].pending_prompt.id.clone()
        };

        // Issue the mailbox read receipt ahead of ACK so either the
        // `TEST_BOOT_RESET_HELD_BOUNDARY` interleaving or post-deferral ACK can
        // rewrite seq 1 into a continuation wake in-place.
        let page = boot
            .state
            .mailbox_store
            .read_range(&target, &mailbox_id, None, 1)
            .expect("issue mailbox read receipt before ACK");
        assert_eq!(page.messages.len(), 1);
        let msg_seq = page.messages[0].sequence;
        let gap_hook_fired = Arc::new(AtomicBool::new(false));

        match action {
            GapAction::AckAfterDeferral => {}
            GapAction::AckInHeldGap => {
                // Interleave normal ACK AFTER `start_next_queued_turn_inner_step_off_lock`
                // captures `automatic_owner` (the pre-ACK mailbox head) and BEFORE
                // `decide_ordinary_reset_held_locked` reacquires `StateInner`.
                let state_for_hook = boot.state.clone();
                let target_for_hook = target.clone();
                let mailbox_for_hook = mailbox_id.clone();
                let processed_through = page.processed_through;
                let fired = gap_hook_fired.clone();
                TEST_BOOT_RESET_HELD_BOUNDARY.with(|slot| {
                    slot.replace(Some(Arc::new(move || {
                        state_for_hook
                            .acknowledge_mailbox_and_refresh_covered_wakeups(
                                &target_for_hook,
                                &mailbox_for_hook,
                                processed_through,
                                msg_seq,
                            )
                            .expect(
                                "normal ACK inside Held boundary rewrites leading mailbox intent",
                            );
                        fired.store(true, Ordering::SeqCst);
                    })));
                });
            }
            GapAction::CancelMailAndReleaseBootInHeldGap => {
                // Cancel ONLY the leading mail prompt AND release boot readiness
                // inside `TEST_BOOT_RESET_HELD_BOUNDARY`: forces actual
                // `automatic_owner` mismatch after readiness release while the
                // intact settled wait becomes the eligible FIFO head.
                let state_for_hook = boot.state.clone();
                let target_for_hook = target.clone();
                let mail_id = leading_mail_prompt_id.clone();
                let fired = gap_hook_fired.clone();
                TEST_BOOT_RESET_HELD_BOUNDARY.with(|slot| {
                    slot.replace(Some(Arc::new(move || {
                        state_for_hook
                            .cancel_queued_prompt(&target_for_hook, &mail_id)
                            .expect("cancel leading mail inside Held gap");
                        let deferred =
                            state_for_hook.release_boot_queue_predecessors_and_wake_continuations();
                        assert!(
                            deferred.is_empty(),
                            "no deferred wake was recorded yet before the Held gap"
                        );
                        fired.store(true, Ordering::SeqCst);
                    })));
                });
            }
        }

        // Turn 0 finishes while `!boot_queue_predecessors_ready`.
        finish_active_session_turn(&boot.state, &target);

        match action {
            GapAction::CancelMailAndReleaseBootInHeldGap => {
                assert!(
                    gap_hook_fired.load(Ordering::SeqCst),
                    "Held-boundary cancel+release hook must fire during completion drain"
                );
                // The bounded retry on readiness transition immediately rebinds
                // to the intact settled wait and delivers it once without any
                // external wake.
                let AcpRuntimeCommand::Prompt(wait_turn) = phase_sync::receive(
                    &prompts,
                    "settled wait delivers directly after mail cancel and boot release in Held gap",
                ) else {
                    panic!("expected settled wait prompt immediately");
                };
                assert!(wait_turn.prompt.contains(&wait_id));
                assert!(wait_turn.prompt.contains(&run_id));
                finish_active_session_turn(&boot.state, &target);
                assert!(prompts.try_recv().is_err());
                continue;
            }
            GapAction::AckInHeldGap => {
                assert!(prompts.try_recv().is_err());
                assert!(
                    gap_hook_fired.load(Ordering::SeqCst),
                    "Held-boundary ACK interleaving hook must fire during completion drain"
                );
            }
            GapAction::AckAfterDeferral => {
                assert!(prompts.try_recv().is_err());
                boot.state
                    .acknowledge_mailbox_and_refresh_covered_wakeups(
                        &target,
                        &mailbox_id,
                        page.processed_through,
                        msg_seq,
                    )
                    .expect("normal ACK of seq 1 rewrites leading mailbox wake intent");
            }
        }

        // Release boot readiness and replay deferred wakes. Even though the
        // automatic drain's original mailbox intent was rewritten by ACK (before
        // or after deferral), the workflow-bound wake drives the continuation
        // mail first and then delivers the settled wait once.
        let deferred = boot
            .state
            .release_boot_queue_predecessors_and_wake_continuations();
        boot.state
            .dispatch_boot_deferred_ordinary_wakes(deferred, &HashSet::new());

        let AcpRuntimeCommand::Prompt(turn_1) = phase_sync::receive(
            &prompts,
            "rewritten continuation mailbox wake runs first at boot release",
        ) else {
            panic!("expected rewritten mailbox prompt first");
        };
        assert!(turn_1.prompt.contains(&mailbox_id));
        finish_active_session_turn(&boot.state, &target);

        let AcpRuntimeCommand::Prompt(turn_2) = phase_sync::receive(
            &prompts,
            "settled wait delivers once after rewritten mailbox continuation finishes",
        ) else {
            panic!("expected settled wait prompt second");
        };
        assert!(turn_2.prompt.contains(&wait_id));
        assert!(turn_2.prompt.contains(&run_id));
        finish_active_session_turn(&boot.state, &target);
        assert!(prompts.try_recv().is_err());
    }
}

#[test]
fn boot_deferred_displaced_native_mailbox_relay_enforces_live_relay_authority_before_local_mail() {
    for revoke_relay_authority in [true, false] {
        let label = if revoke_relay_authority {
            "boot-displaced-relay-revoked"
        } else {
            "boot-displaced-relay-active"
        };
        let (temp, _project_root, target, local_mailbox_id, _wait_id, _run_id) =
            seed_persisted_boot_wait(label, true, false, false);
        let local_mailbox_id = local_mailbox_id.expect("older local unread mailbox seeded");
        let boot = boot_before_listen(temp.path());
        boot.state
            .load_delegation_inventory_observed(|_| {})
            .expect("load inventory");

        let (runtime, prompts) = test_acp_runtime_handle(AcpAgent::Cursor, label);

        // Configure a real local home federation identity + active enrolled peer
        // and store a real native relay wake notification for `target`.
        let mut peer_record = federation_registry::peer(8787);
        peer_record.enrollment_generation = 1;
        peer_record.record_generation = 1;
        peer_record.transport_generation = 1;
        peer_record.membership = FederationMembershipState::Active;
        let peer_host = peer_record.identity.clone();

        let (relay_mailbox_locator, relay_owner) = {
            let mut inner = boot.state.inner.lock().unwrap();
            let local_identity = inner
                .federation
                .local
                .clone()
                .expect("boot state has local federation identity");
            let local_store_id = {
                let conn = boot
                    .state
                    .mailbox_store
                    .connection()
                    .expect("open mailbox store connection");
                mailbox_relay_store_id(&conn).expect("read local mailbox relay store id")
            };
            inner.preferences.federation.enabled = true;
            inner.preferences.federation.role = FederationRole::Central;
            inner.preferences.federation.central = Some(local_identity.clone());
            inner.federation_durable = true;
            inner.federation_continuity_lost = false;
            inner.federation.admission_quarantine = None;
            inner
                .federation
                .peers
                .insert(peer_host.host_id.clone(), peer_record.clone());

            let index = inner.find_session_index(&target).unwrap();
            let target_creation_id = inner.sessions[index].federation_native_creation_id.clone();
            let home = MailboxRelayHome {
                host: local_identity.clone(),
                store_id: local_store_id.clone(),
            };
            let target_principal = MailboxRelayPrincipal {
                host: local_identity.clone(),
                store_id: local_store_id.clone(),
                native_session_id: target.clone(),
                native_creation_id: target_creation_id,
            };
            let sender_principal = MailboxRelayPrincipal {
                host: peer_host.clone(),
                store_id: Uuid::new_v4().to_string(),
                native_session_id: "peer-session-1".to_owned(),
                native_creation_id: Uuid::new_v4().to_string(),
            };
            let conversation = MailboxRelayConversation::new(
                home.clone(),
                target_principal.clone(),
                sender_principal.clone(),
            )
            .expect("valid relay conversation");
            let peer_snapshot = FederationPeerSnapshot {
                local: local_identity.clone(),
                local_role: FederationRole::Central,
                central: local_identity.clone(),
                peer: peer_host.clone(),
                membership: FederationMembershipState::Active,
                enrollment_generation: 1,
                transport_generation: 1,
                record_generation: 1,
                pair_capability_ref: peer_record.pair_capability_ref.clone(),
                endpoint: peer_record.endpoint.clone(),
            };
            let relay_append = MailboxRelayAppend {
                test_request: None,
                requested_target: target.clone(),
                conversation: conversation.clone(),
                sender: sender_principal.clone(),
                target: target_principal.clone(),
                sender_name: "RemotePeer".to_owned(),
                target_name: "Target".to_owned(),
                message: "Inbound native relay message".to_owned(),
                idempotency_key: format!("idem-{label}"),
                topic: Some("Native relay carrier".to_owned()),
                state_stamp: None,
            };
            let receipt = boot
                .state
                .mailbox_store
                .append_mailbox_relay(&relay_append, &peer_snapshot, || Ok(()), |_| Ok(()))
                .expect("append native relay message into home store");
            let raw_mailbox_id = receipt.mailbox_id;
            let raw_message_id = receipt.message_id;
            let encoded_mailbox_id = MailboxRelayLocator::encode(&home, &raw_mailbox_id, false)
                .expect("encode relay locator");
            let encoded_message_id = MailboxRelayLocator::encode(&home, &raw_message_id, true)
                .expect("encode relay message locator");
            let wake = MailboxRelayWake {
                version: MAILBOX_RELAY_VERSION,
                conversation,
                sender: sender_principal,
                target: target_principal,
                mailbox_id: raw_mailbox_id.clone(),
                message_id: raw_message_id.clone(),
                sequence: receipt.sequence,
                unread_count: 1,
                sender_name: "RemotePeer".to_owned(),
                topic: Some("Native relay carrier".to_owned()),
            };
            boot.state
                .mailbox_store
                .receive_mailbox_relay_notification(&wake, &peer_snapshot, false, || Ok(()))
                .expect("persist native relay wake notification");

            let relay_prompt_id = inner.next_message_id();
            let record = inner.session_mut_by_index(index).unwrap();
            record.runtime = SessionRuntime::Acp(runtime);
            record.session.status = SessionStatus::Idle;
            let wake_text = mailbox_notification_text(
                &encoded_mailbox_id,
                1,
                receipt.sequence,
                "RemotePeer",
                Some("Native relay carrier"),
            );
            queue_prompt_on_record_with_source(
                record,
                PendingPrompt {
                    engram_interrupted: false,
                    is_engram_retained: false,
                    attachments: Vec::new(),
                    id: relay_prompt_id,
                    timestamp: stamp_now(),
                    text: wake_text,
                    expanded_text: None,
                    source: Some(MessageSource::mailbox(
                        wake.sender.participant_key(),
                        "RemotePeer".to_owned(),
                        MailboxMessageSource {
                            mailbox_id: encoded_mailbox_id.clone(),
                            message_id: encoded_message_id.clone(),
                            sequence: receipt.sequence,
                            unread_count: 1,
                        },
                    )),
                },
                Vec::new(),
                QueuedPromptSource::Mailbox,
            );
            sync_pending_prompts(record);
            boot.state.commit_locked(&mut inner).unwrap();

            let record = &inner.sessions[index];
            let owner = MailboxRelayDrainOwner {
                queue: QueuedTurnOwner::capture(record).expect("capture relay queue owner"),
                mailbox: encoded_mailbox_id.clone(),
                message: encoded_message_id,
                sequence: receipt.sequence,
                stop_generation: record.runtime_stop_generation,
                pause_epoch: record.auto_dispatch_pause_epoch,
                signal: Arc::new(FederationExecutorWakeSignal::default()),
            };
            (encoded_mailbox_id, owner)
        };

        // Defer the native relay wake while boot predecessors are unready.
        assert!(
            boot.state
                .dispatch_next_queued_turn_for_mailbox_relay(&target, relay_owner)
                .expect("native relay wake defers cleanly during boot")
                .is_none()
        );
        {
            let inner = boot.state.inner.lock().unwrap();
            assert!(
                inner
                    .boot_deferred_ordinary_wakes
                    .get(&target)
                    .is_some_and(|wakes| wakes
                        .iter()
                        .any(|wake| matches!(wake, BootDeferredOrdinaryWake::MailboxRelay(_)))),
                "pre-boot native relay drain must record BootDeferredOrdinaryWake::MailboxRelay"
            );
        }

        if revoke_relay_authority {
            let mut inner = boot.state.inner.lock().unwrap();
            inner
                .federation
                .peers
                .get_mut(&peer_host.host_id)
                .expect("enrolled peer present")
                .membership = FederationMembershipState::Revoked;
            boot.state.commit_locked(&mut inner).unwrap();
        }

        // Materialize the older local unread mailbox wake, ensure it sits
        // ahead of the relay carrier (`[local_mail, relay_carrier]`) so both
        // branches exercise `DisplacedMailboxRelay`, then release boot
        // readiness and replay deferred wakes.
        boot.state.reconcile_unread_mailbox_wakeups_after_boot();
        {
            let mut inner = boot.state.inner.lock().unwrap();
            let index = inner.find_session_index(&target).unwrap();
            let record = inner.session_mut_by_index(index).unwrap();
            if record.queued_prompts.len() == 2
                && record.queued_prompts[1]
                    .pending_prompt
                    .source
                    .as_ref()
                    .and_then(|source| source.mailbox.as_ref())
                    .is_some_and(|mailbox| mailbox.mailbox_id == local_mailbox_id)
            {
                record.queued_prompts.rotate_right(1);
                sync_pending_prompts(record);
                boot.state.commit_locked(&mut inner).unwrap();
            }
            let record = &inner.sessions[index];
            assert_eq!(record.queued_prompts.len(), 2);
            assert!(
                record.queued_prompts[0]
                    .pending_prompt
                    .source
                    .as_ref()
                    .and_then(|source| source.mailbox.as_ref())
                    .is_some_and(|mailbox| mailbox.mailbox_id == local_mailbox_id)
            );
            assert!(
                record.queued_prompts[1]
                    .pending_prompt
                    .source
                    .as_ref()
                    .and_then(|source| source.mailbox.as_ref())
                    .is_some_and(|mailbox| mailbox.mailbox_id == relay_mailbox_locator)
            );
        }
        let deferred = boot
            .state
            .release_boot_queue_predecessors_and_wake_continuations();
        boot.state
            .dispatch_boot_deferred_ordinary_wakes(deferred, &HashSet::new());

        if revoke_relay_authority {
            assert!(
                prompts.try_recv().is_err(),
                "revoked relay peer must prevent displaced native relay replay from starting dormant local mail"
            );
            let inner = boot.state.inner.lock().unwrap();
            let record = &inner.sessions[inner.find_session_index(&target).unwrap()];
            assert_eq!(record.session.status, SessionStatus::Idle);
            assert_eq!(record.queued_prompts.len(), 2);
            assert!(
                record.queued_prompts[0]
                    .pending_prompt
                    .source
                    .as_ref()
                    .and_then(|source| source.mailbox.as_ref())
                    .is_some_and(|mailbox| mailbox.mailbox_id == local_mailbox_id)
            );
        } else {
            let AcpRuntimeCommand::Prompt(turn_1) = phase_sync::receive(
                &prompts,
                "active relay authority allows displaced local mailbox head to run first",
            ) else {
                panic!("expected older local mailbox prompt first");
            };
            assert!(turn_1.prompt.contains(&local_mailbox_id));
            finish_active_session_turn(&boot.state, &target);

            let AcpRuntimeCommand::Prompt(turn_2) = phase_sync::receive(
                &prompts,
                "native relay carrier runs second after older local mail finishes",
            ) else {
                panic!("expected native relay prompt second");
            };
            assert!(turn_2.prompt.contains(&relay_mailbox_locator));
            finish_active_session_turn(&boot.state, &target);
            assert!(prompts.try_recv().is_err());
        }
    }
}

#[test]
fn boot_deferred_human_send_precedes_earlier_peer_wake_on_dormant_claude_human_head() {
    struct HookCleanup;
    impl Drop for HookCleanup {
        fn drop(&mut self) {
            TEST_CLAUDE_EXECUTABLE.with(|slot| slot.borrow_mut().take());
            TEST_DEDICATED_COMMAND_INSPECTOR.with(|slot| slot.borrow_mut().take());
            TEST_CLAUDE_BEFORE_DECLARATION_READ.with(|slot| slot.borrow_mut().take());
            TEST_CARRIER_BOUND_WAKE_AFTER_CAPTURE.with(|slot| slot.borrow_mut().take());
        }
    }

    // Exercise both:
    // 1. `include_human_send == false`: a boot-window peer send behind a
    //    dormant Human head (no HumanSend) must leave the Human head dormant.
    // 2. `include_human_send == true`: older leading local mail ahead of the
    //    dormant Human head lets the earlier peer wake record and capture the
    //    mail first; cancelling that mail mid-capture exposes the Human head,
    //    where the peer wake must NOT auto-start it and the valid HumanSend
    //    runs next with its strict Claude `.engram-project` declaration check.
    for include_human_send in [false, true] {
        let _cleanup = HookCleanup;
        let label = if include_human_send {
            "boot-human-send-precedes-peer-after-mail-cancel"
        } else {
            "boot-peer-behind-dormant-human-stays-dormant"
        };
        let temp = TestTempRoot::create(label);
        let project_root = temp.path().join("project");
        fs::create_dir_all(&project_root).expect("create project root");
        fs::write(
            project_root.join(".engram-project"),
            "project = github.com/grlap/TermAl\n",
        )
        .expect("write .engram-project");

        let mut inner = StateInner::new();
        let project_id = inner
            .create_project(
                Some("ClaudeBootPrecedence".to_owned()),
                project_root.to_string_lossy().into_owned(),
                LOCAL_REMOTE_ID.to_owned(),
            )
            .id;
        inner
            .projects
            .iter_mut()
            .find(|project| project.id == project_id)
            .expect("project exists")
            .engram = Some(EngramProjectSettings {
            enabled: true,
            execution_observability: true,
            binary_path: Some("C:/tools/engram.exe".to_owned()),
            home: Some("C:/engram-home".to_owned()),
            deadline_ms: Some(250),
            ..EngramProjectSettings::default()
        });
        inner.preferences.engram.developer_name = "boot-human-precedence-test".to_owned();
        let session_id = inner
            .create_session(
                Agent::Claude,
                Some("ClaudeRoot".to_owned()),
                project_root.to_string_lossy().into_owned(),
                Some(project_id.clone()),
                None,
            )
            .session
            .id;
        let peer_session = inner
            .create_session(
                Agent::Cursor,
                Some("PeerSender".to_owned()),
                project_root.to_string_lossy().into_owned(),
                Some(project_id),
                None,
            )
            .session
            .id;
        {
            let index = inner.find_session_index(&session_id).unwrap();
            let record = inner.session_mut_by_index(index).unwrap();
            if include_human_send {
                queue_prompt_on_record_with_source(
                    record,
                    PendingPrompt {
                        engram_interrupted: false,
                        is_engram_retained: false,
                        attachments: Vec::new(),
                        id: "leading-local-mail".to_owned(),
                        timestamp: stamp_now(),
                        text: "Leading local mailbox wake ahead of dormant human".to_owned(),
                        expanded_text: None,
                        source: Some(MessageSource::mailbox(
                            peer_session.clone(),
                            "PeerSender".to_owned(),
                            MailboxMessageSource {
                                mailbox_id: "mailbox-leading-local".to_owned(),
                                message_id: "msg-leading-local-1".to_owned(),
                                sequence: 1,
                                unread_count: 1,
                            },
                        )),
                    },
                    Vec::new(),
                    QueuedPromptSource::Mailbox,
                );
            }
            queue_prompt_on_record_with_source(
                record,
                PendingPrompt {
                    engram_interrupted: false,
                    is_engram_retained: false,
                    attachments: Vec::new(),
                    id: "existing-human-head".to_owned(),
                    timestamp: stamp_now(),
                    text: "Existing dormant human head".to_owned(),
                    expanded_text: None,
                    source: None,
                },
                Vec::new(),
                QueuedPromptSource::Human,
            );
            sync_pending_prompts(record);
        }
        let state_path = temp.path().join("termal.sqlite");
        persist_state(&state_path, &inner).expect("persist Claude precedence boot state");

        let mut state = AppState::new_before_listen_with_paths(
            temp.path().to_string_lossy().into_owned(),
            temp.path().join("termal.sqlite"),
            temp.path().join("orchestrators.json"),
        )
        .expect("boot state before listen");
        state.select_test_scripted_engram_budget_clock();
        state.agent_runtime_spawning_enabled = true;
        let (launch_tx, launch_rx) = mpsc::sync_channel::<()>(1);
        let unused_claude = temp.path().join("unused-claude");
        TEST_CLAUDE_EXECUTABLE.with(|slot| slot.replace(Some(unused_claude)));
        TEST_DEDICATED_COMMAND_INSPECTOR.with(|slot| {
            slot.replace(Some(Box::new(move |_command| {
                let _ = launch_tx.send(());
                bail!("fixture stopped before Claude process launch")
            })));
        });
        state
            .load_delegation_inventory_observed(|_| {})
            .expect("load inventory");
        assert!(state.refresh_engram_project_declaration_for_session_off_lock(&session_id));

        // 1. Queue a peer message during `!boot_queue_predecessors_ready`.
        let peer_result = state
            .dispatch_turn(
                &session_id,
                SendMessageRequest {
                    text: "Earlier peer message".to_owned(),
                    expanded_text: None,
                    attachments: Vec::new(),
                    source_session_id: Some(peer_session),
                    source_mailbox: None,
                },
            )
            .expect("peer send queues during boot");
        assert!(matches!(peer_result, DispatchTurnResult::Queued));

        let mail_cancel_hook_fired = Arc::new(AtomicBool::new(false));
        if include_human_send {
            // 2. Submit an unpaused explicit Human Send, recording a later
            //    Owned wake with `QueuedResumeIntent::HumanSend`.
            let human_result = state
                .dispatch_human_turn(
                    &session_id,
                    SendMessageRequest {
                        text: "Later explicit Human Send".to_owned(),
                        expanded_text: None,
                        attachments: Vec::new(),
                        source_session_id: None,
                        source_mailbox: None,
                    },
                )
                .expect("explicit Human Send queues during boot");
            assert!(matches!(human_result, DispatchTurnResult::Queued));

            // Confirm BOTH wakes were recorded (peer first while mail is head,
            // HumanSend second).
            {
                let inner = state.inner.lock().unwrap();
                let deferred_list = inner
                    .boot_deferred_ordinary_wakes
                    .get(&session_id)
                    .expect("both wakes recorded");
                assert_eq!(deferred_list.len(), 2);
                assert!(matches!(
                    deferred_list[0],
                    BootDeferredOrdinaryWake::Owned {
                        resume_intent: None,
                        ..
                    }
                ));
                assert!(matches!(
                    deferred_list[1],
                    BootDeferredOrdinaryWake::Owned {
                        resume_intent: Some(QueuedResumeIntent::HumanSend(_)),
                        ..
                    }
                ));
            }

            // Cancel the leading local mail right after the peer wake captures
            // it, exposing `existing-human-head` mid-recapture.
            let state_for_hook = state.clone();
            let session_for_hook = session_id.clone();
            let fired = mail_cancel_hook_fired.clone();
            TEST_CARRIER_BOUND_WAKE_AFTER_CAPTURE.with(|slot| {
                slot.replace(Some(Arc::new(move || {
                    state_for_hook
                        .cancel_queued_prompt(&session_for_hook, "leading-local-mail")
                        .expect("cancel leading mail mid-capture");
                    fired.store(true, Ordering::SeqCst);
                })));
            });

            // Inject strict `.engram-project` declaration read failure for
            // the explicit `HumanSend` replay.
            let saved_declaration = project_root.join("saved-engram-project");
            TEST_CLAUDE_BEFORE_DECLARATION_READ.with(|slot| {
                slot.replace(Some(Box::new(move |path| {
                    assert!(fs::metadata(path).unwrap().is_file());
                    fs::rename(path, &saved_declaration).unwrap();
                    fs::create_dir(path).unwrap();
                })));
            });
        }

        let deferred = state.release_boot_queue_predecessors_and_wake_continuations();
        state.dispatch_boot_deferred_ordinary_wakes(deferred, &HashSet::new());

        assert!(
            launch_rx.try_recv().is_err(),
            "Claude launch must not proceed for {label}"
        );
        let inner = state.inner.lock().unwrap();
        let record = &inner.sessions[inner.find_session_index(&session_id).unwrap()];
        assert!(matches!(record.runtime, SessionRuntime::None));
        if include_human_send {
            assert!(
                mail_cancel_hook_fired.load(Ordering::SeqCst),
                "mid-capture mail cancellation hook must fire"
            );
            assert_eq!(record.session.status, SessionStatus::Error);
            assert!(record.orchestrator_auto_dispatch_blocked);
            assert!(
                record
                    .session
                    .preview
                    .contains("Engram eligibility is unavailable")
                    && record.session.preview.contains("TermAl could not inspect"),
                "expected strict Claude declaration-read failure preview, got: {}",
                record.session.preview
            );
        } else {
            assert_eq!(
                record.session.status,
                SessionStatus::Idle,
                "boot-window peer send behind dormant Human head must leave Human head dormant"
            );
            assert_eq!(record.queued_prompts.len(), 2);
            assert_eq!(record.queued_prompts[0].source, QueuedPromptSource::Human);
        }
        drop(inner);
        state.shutdown_persist_blocking();
    }
}

#[test]
fn cancelled_human_send_does_not_suppress_named_root_continuation_boot_wake() {
    let (temp, _project_root, target, _mailbox_id, _wait_id, _run_id) =
        seed_persisted_boot_wait("cancelled-human-send-validity", false, false, false);
    let boot = boot_before_listen(temp.path());
    boot.state
        .load_delegation_inventory_observed(|_| {})
        .expect("load inventory");

    // Seed a dormant Human head, then submit an unpaused explicit Human Send
    // during `!boot_queue_predecessors_ready`.
    {
        let mut inner = boot.state.inner.lock().unwrap();
        let index = inner.find_session_index(&target).unwrap();
        let record = inner.session_mut_by_index(index).unwrap();
        queue_prompt_on_record_with_source(
            record,
            PendingPrompt {
                engram_interrupted: false,
                is_engram_retained: false,
                attachments: Vec::new(),
                id: "dormant-human-head".to_owned(),
                timestamp: stamp_now(),
                text: "Dormant human head".to_owned(),
                expanded_text: None,
                source: None,
            },
            Vec::new(),
            QueuedPromptSource::Human,
        );
        sync_pending_prompts(record);
        boot.state.commit_locked(&mut inner).unwrap();
    }
    let result = boot
        .state
        .dispatch_human_turn(&target, human_send_request("Accepted boot Human Send"))
        .expect("Human Send queues behind dormant Human head");
    assert!(matches!(result, DispatchTurnResult::Queued));

    let (send_prompt_id, human_send_wake) = {
        let mut inner = boot.state.inner.lock().unwrap();
        inner.boot_queue_predecessors_ready = true;
        let index = inner.find_session_index(&target).unwrap();
        let record = &inner.sessions[index];
        assert_eq!(record.queued_prompts.len(), 2);
        let send_id = record.queued_prompts[1].pending_prompt.id.clone();
        let wake = inner
            .boot_deferred_ordinary_wakes
            .get(&target)
            .and_then(|wakes| {
                wakes.iter().find(|wake| {
                    matches!(
                        wake,
                        BootDeferredOrdinaryWake::Owned {
                            resume_intent: Some(QueuedResumeIntent::HumanSend(_)),
                            ..
                        }
                    )
                })
            })
            .cloned()
            .expect("HumanSend wake recorded");
        assert!(
            boot_deferred_human_send_is_valid_for_human_head_locked(&inner, record, &wake),
            "live HumanSend behind dormant Human head must be valid before cancellation"
        );
        // Pausing an unpaused HumanSend invalidates it.
        inner.sessions[index].set_auto_dispatch_blocked(true);
        assert!(
            !boot_deferred_human_send_is_valid_for_human_head_locked(
                &inner,
                &inner.sessions[index],
                &wake
            ),
            "paused unpaused-HumanSend must not suppress continuation wake"
        );
        inner.sessions[index].set_auto_dispatch_blocked(false);
        // Advancing stop_generation invalidates it.
        inner.sessions[index].runtime_stop_generation += 1;
        assert!(
            !boot_deferred_human_send_is_valid_for_human_head_locked(
                &inner,
                &inner.sessions[index],
                &wake
            ),
            "stopped HumanSend must not suppress continuation wake"
        );
        inner.sessions[index].runtime_stop_generation -= 1;
        (send_id, wake)
    };

    // Cancelling the accepted HumanSend removes its carrier and must
    // immediately make `boot_deferred_human_send_is_valid_for_human_head_locked`
    // return `false` so a ready named-root continuation is never suppressed.
    boot.state
        .cancel_queued_prompt(&target, &send_prompt_id)
        .expect("cancel accepted Human Send");
    {
        let inner = boot.state.inner.lock().unwrap();
        let record = &inner.sessions[inner.find_session_index(&target).unwrap()];
        assert!(
            !boot_deferred_human_send_is_valid_for_human_head_locked(
                &inner,
                record,
                &human_send_wake
            ),
            "cancelled HumanSend must not suppress continuation wake"
        );
    }

    // Integrated release-then-cancel flow: seed an attached idle runtime,
    // `[dormant Human head, exposed successor prompt]`, a post-naming boot
    // wake, and a valid boot-window HumanSend. Release boot readiness (which
    // suppresses the immediate continuation observer and attaches the
    // `PostNamingContinuation` fallback), THEN cancel both the HumanSend and
    // dormant Human head before ordinary replay runs, and verify the fallback
    // fires and delivers the exposed successor prompt once.
    let (temp_int, _project_int, target_int, _mail_int, _wait_int, _run_int) =
        seed_persisted_boot_wait(
            "release-then-cancel-human-send-fallback",
            false,
            false,
            false,
        );
    let boot_int = boot_before_listen(temp_int.path());
    boot_int
        .state
        .load_delegation_inventory_observed(|_| {})
        .expect("load inventory");
    let (runtime_int, prompts_int) =
        test_acp_runtime_handle(AcpAgent::Cursor, "release-then-cancel-fallback");
    {
        let mut inner = boot_int.state.inner.lock().unwrap();
        let index = inner.find_session_index(&target_int).unwrap();
        let record = inner.session_mut_by_index(index).unwrap();
        record.runtime = SessionRuntime::Acp(runtime_int);
        record.session.status = SessionStatus::Idle;
        queue_prompt_on_record_with_source(
            record,
            PendingPrompt {
                engram_interrupted: false,
                is_engram_retained: false,
                attachments: Vec::new(),
                id: "dormant-human-head-int".to_owned(),
                timestamp: stamp_now(),
                text: "Dormant human head before continuation".to_owned(),
                expanded_text: None,
                source: None,
            },
            Vec::new(),
            QueuedPromptSource::Human,
        );
        queue_prompt_on_record_with_source(
            record,
            PendingPrompt {
                engram_interrupted: false,
                is_engram_retained: false,
                attachments: Vec::new(),
                id: "post-naming-exposed-prompt".to_owned(),
                timestamp: stamp_now(),
                text: "Exposed post-naming continuation prompt".to_owned(),
                expanded_text: None,
                source: None,
            },
            Vec::new(),
            QueuedPromptSource::User,
        );
        sync_pending_prompts(record);
        inner
            .engram_post_naming_boot_wakes
            .insert(target_int.clone());
        boot_int.state.commit_locked(&mut inner).unwrap();
    }
    let send_res = boot_int
        .state
        .dispatch_human_turn(&target_int, human_send_request("Boot HumanSend to cancel"))
        .expect("HumanSend queues behind dormant Human head");
    assert!(matches!(send_res, DispatchTurnResult::Queued));
    let send_id_int = {
        let inner = boot_int.state.inner.lock().unwrap();
        let record = &inner.sessions[inner.find_session_index(&target_int).unwrap()];
        assert_eq!(record.queued_prompts.len(), 3);
        record.queued_prompts[2].pending_prompt.id.clone()
    };

    // Release boot readiness while HumanSend is still valid: suppresses
    // immediate observer launch and carries the PostNamingContinuation fallback.
    let deferred = boot_int
        .state
        .release_boot_queue_predecessors_and_wake_continuations();
    assert!(
        prompts_int.try_recv().is_err(),
        "valid HumanSend must suppress immediate continuation observer at boot release"
    );
    assert!(
        deferred
            .get(&target_int)
            .is_some_and(|wakes| wakes.iter().any(|wake| matches!(
                wake,
                BootDeferredOrdinaryWake::PostNamingContinuation {
                    had_post_naming_wake: true
                }
            ))),
        "suppressed post-naming wake must be carried into replay as fallback"
    );

    // Between boot release and replay, cancel both the HumanSend and the
    // dormant Human head, exposing the queued post-naming prompt.
    boot_int
        .state
        .cancel_queued_prompt(&target_int, &send_id_int)
        .expect("cancel HumanSend after boot release");
    boot_int
        .state
        .cancel_queued_prompt(&target_int, "dormant-human-head-int")
        .expect("remove older Human head after boot release");

    boot_int
        .state
        .dispatch_boot_deferred_ordinary_wakes(deferred, &HashSet::new());

    let AcpRuntimeCommand::Prompt(exposed_turn) = phase_sync::receive(
        &prompts_int,
        "PostNamingContinuation fallback wakes exposed prompt after HumanSend cancellation",
    ) else {
        panic!("expected exposed post-naming prompt turn");
    };
    assert!(
        exposed_turn
            .prompt
            .contains("Exposed post-naming continuation prompt")
    );
    finish_active_session_turn(&boot_int.state, &target_int);
    assert!(prompts_int.try_recv().is_err());
}

#[test]
fn automatic_human_turn_completion_before_boot_with_no_mail_delivers_second_human_prompt_at_boot_release()
 {
    let (temp, _project_root, target, _mailbox_id, _wait_id, _run_id) =
        seed_persisted_boot_wait("auto-human-complete-no-mail-boot", false, false, false);
    let boot = boot_before_listen(temp.path());
    boot.state
        .load_delegation_inventory_observed(|_| {})
        .expect("load inventory");

    let (runtime, prompts) =
        test_acp_runtime_handle(AcpAgent::Cursor, "auto-human-complete-no-mail");
    boot.state
        .install_test_acp_runtime_override(AcpAgent::Cursor, runtime);

    // 1. Start Human Turn 0 before boot readiness (empty queue).
    let dispatch = match boot
        .state
        .dispatch_human_turn(&target, human_send_request("First pre-boot Human turn"))
        .expect("start Turn 0 on empty queue before boot")
    {
        DispatchTurnResult::Dispatched(d) | DispatchTurnResult::DispatchedAfterQueue(d) => d,
        DispatchTurnResult::Queued => panic!("expected immediate dispatch for Turn 0"),
    };
    assert!(matches!(
        deliver_turn_dispatch(&boot.state, dispatch),
        TurnDispatchDeliveryOutcome::Delivered
    ));
    let AcpRuntimeCommand::Prompt(turn_0) =
        phase_sync::receive(&prompts, "Turn 0 starts on attached runtime")
    else {
        panic!("expected Turn 0 prompt");
    };
    assert!(turn_0.prompt.contains("First pre-boot Human turn"));

    // 2. While Turn 0 is Active, queue a second Human prompt.
    let second = boot
        .state
        .dispatch_human_turn(&target, human_send_request("Second queued Human turn"))
        .expect("second Human prompt queues while Turn 0 is Active");
    assert!(matches!(second, DispatchTurnResult::Queued));

    // 3. Turn 0 completes BEFORE boot readiness with NO unread mail: automatic
    //    completion drain records an authorized Human wake (`allow_human_head: true`).
    finish_active_session_turn(&boot.state, &target);
    assert!(
        prompts.try_recv().is_err(),
        "second Human prompt must wait for boot readiness"
    );

    // 4. Release boot readiness and replay: the authorized second Human prompt
    //    delivers automatically once with zero unrelated wakes.
    let deferred = boot
        .state
        .release_boot_queue_predecessors_and_wake_continuations();
    boot.state
        .dispatch_boot_deferred_ordinary_wakes(deferred, &HashSet::new());

    let AcpRuntimeCommand::Prompt(turn_1) = phase_sync::receive(
        &prompts,
        "second Human prompt delivers automatically at boot release with no mail",
    ) else {
        panic!("expected second Human prompt turn");
    };
    assert!(turn_1.prompt.contains("Second queued Human turn"));
    finish_active_session_turn(&boot.state, &target);
    assert!(prompts.try_recv().is_err());
}

#[test]
fn pre_boot_completion_drain_rebinds_once_across_exposed_native_relay_and_enforces_single_rebind_budget()
 {
    struct HookCleanup;
    impl Drop for HookCleanup {
        fn drop(&mut self) {
            TEST_BOOT_RESET_HELD_BOUNDARY.with(|slot| slot.borrow_mut().take());
            TEST_BEFORE_FRONT_RELAY_VALIDATION.with(|slot| slot.borrow_mut().take());
        }
    }

    // Part 1 (exposed native relay head): pre-readiness completion drain captures
    // `[local mail A, native-relay mail B, settled wait W]`. Boot releases while
    // A is still head; A is cancelled right before locked front-relay validation
    // (`TEST_BEFORE_FRONT_RELAY_VALIDATION`). When B is authorized, the single
    // bounded rebind obtains fresh relay authority and starts B then W once;
    // when B's peer is revoked, promotion hard-refuses and starts neither.
    for revoke_relay in [false, true] {
        let _cleanup = HookCleanup;
        let label = if revoke_relay {
            "pre-boot-drain-exposed-relay-revoked"
        } else {
            "pre-boot-drain-exposed-relay-active"
        };
        let (temp, _project_root, target, _local_mailbox_id, wait_id, run_id) =
            seed_persisted_boot_wait(label, true, false, false);
        let boot = boot_before_listen(temp.path());
        boot.state
            .load_delegation_inventory_observed(|_| {})
            .expect("load inventory");

        let (runtime, prompts) = test_acp_runtime_handle(AcpAgent::Cursor, label);
        boot.state
            .install_test_acp_runtime_override(AcpAgent::Cursor, runtime);
        let dispatch = match boot
            .state
            .dispatch_human_turn(&target, human_send_request("Pre-boot Turn 0"))
            .expect("start Turn 0")
        {
            DispatchTurnResult::Dispatched(d) | DispatchTurnResult::DispatchedAfterQueue(d) => d,
            DispatchTurnResult::Queued => panic!("expected immediate dispatch for Turn 0"),
        };
        assert!(matches!(
            deliver_turn_dispatch(&boot.state, dispatch),
            TurnDispatchDeliveryOutcome::Delivered
        ));
        let _ = phase_sync::receive(&prompts, "Turn 0 starts");

        // Configure local Central home + active (or revoked) native relay peer,
        // and queue `[local mail A, native-relay mail B, settled wait W]`.
        let mut peer_record = federation_registry::peer(8787);
        peer_record.enrollment_generation = 1;
        peer_record.record_generation = 1;
        peer_record.transport_generation = 1;
        peer_record.membership = if revoke_relay {
            FederationMembershipState::Revoked
        } else {
            FederationMembershipState::Active
        };
        let peer_host = peer_record.identity.clone();
        boot.state.reconcile_unread_mailbox_wakeups_after_boot();
        let (local_mail_id, relay_locator) = {
            let mut inner = boot.state.inner.lock().unwrap();
            let local_identity = inner
                .federation
                .local
                .clone()
                .expect("local federation identity");
            let local_store_id = {
                let conn = boot.state.mailbox_store.connection().unwrap();
                mailbox_relay_store_id(&conn).unwrap()
            };
            inner.preferences.federation.enabled = true;
            inner.preferences.federation.role = FederationRole::Central;
            inner.preferences.federation.central = Some(local_identity.clone());
            inner.federation_durable = true;
            inner.federation_continuity_lost = false;
            inner.federation.admission_quarantine = None;
            inner
                .federation
                .peers
                .insert(peer_host.host_id.clone(), peer_record.clone());

            let index = inner.find_session_index(&target).unwrap();
            let target_creation_id = inner.sessions[index].federation_native_creation_id.clone();
            let home = MailboxRelayHome {
                host: local_identity.clone(),
                store_id: local_store_id.clone(),
            };
            let target_principal = MailboxRelayPrincipal {
                host: local_identity.clone(),
                store_id: local_store_id,
                native_session_id: target.clone(),
                native_creation_id: target_creation_id,
            };
            let sender_principal = MailboxRelayPrincipal {
                host: peer_host.clone(),
                store_id: Uuid::new_v4().to_string(),
                native_session_id: "peer-session-relay".to_owned(),
                native_creation_id: Uuid::new_v4().to_string(),
            };
            let conversation = MailboxRelayConversation::new(
                home.clone(),
                target_principal.clone(),
                sender_principal.clone(),
            )
            .unwrap();
            let peer_snapshot = FederationPeerSnapshot {
                local: local_identity.clone(),
                local_role: FederationRole::Central,
                central: local_identity,
                peer: peer_host,
                membership: FederationMembershipState::Active,
                enrollment_generation: 1,
                transport_generation: 1,
                record_generation: 1,
                pair_capability_ref: peer_record.pair_capability_ref,
                endpoint: peer_record.endpoint,
            };
            let receipt = boot
                .state
                .mailbox_store
                .append_mailbox_relay(
                    &MailboxRelayAppend {
                        test_request: None,
                        requested_target: target.clone(),
                        conversation: conversation.clone(),
                        sender: sender_principal.clone(),
                        target: target_principal.clone(),
                        sender_name: "RemotePeer".to_owned(),
                        target_name: "Target".to_owned(),
                        message: "Native relay mail B".to_owned(),
                        idempotency_key: format!("idem-{label}"),
                        topic: Some("Relay B".to_owned()),
                        state_stamp: None,
                    },
                    &peer_snapshot,
                    || Ok(()),
                    |_| Ok(()),
                )
                .unwrap();
            let encoded_mailbox_id =
                MailboxRelayLocator::encode(&home, &receipt.mailbox_id, false).unwrap();
            let encoded_message_id =
                MailboxRelayLocator::encode(&home, &receipt.message_id, true).unwrap();
            let wake = MailboxRelayWake {
                version: MAILBOX_RELAY_VERSION,
                conversation,
                sender: sender_principal,
                target: target_principal,
                mailbox_id: receipt.mailbox_id,
                message_id: receipt.message_id,
                sequence: receipt.sequence,
                unread_count: 1,
                sender_name: "RemotePeer".to_owned(),
                topic: Some("Relay B".to_owned()),
            };
            boot.state
                .mailbox_store
                .receive_mailbox_relay_notification(&wake, &peer_snapshot, false, || Ok(()))
                .unwrap();

            let relay_prompt_id = inner.next_message_id();
            let record = inner.session_mut_by_index(index).unwrap();
            let local_mail_id = record.queued_prompts[0].pending_prompt.id.clone();
            queue_prompt_on_record_with_source(
                record,
                PendingPrompt {
                    engram_interrupted: false,
                    is_engram_retained: false,
                    attachments: Vec::new(),
                    id: relay_prompt_id,
                    timestamp: stamp_now(),
                    text: mailbox_notification_text(
                        &encoded_mailbox_id,
                        1,
                        receipt.sequence,
                        "RemotePeer",
                        Some("Relay B"),
                    ),
                    expanded_text: None,
                    source: Some(MessageSource::mailbox(
                        wake.sender.participant_key(),
                        "RemotePeer".to_owned(),
                        MailboxMessageSource {
                            mailbox_id: encoded_mailbox_id.clone(),
                            message_id: encoded_message_id,
                            sequence: receipt.sequence,
                            unread_count: 1,
                        },
                    )),
                },
                Vec::new(),
                QueuedPromptSource::Mailbox,
            );
            sync_pending_prompts(record);
            boot.state.commit_locked(&mut inner).unwrap();
            (local_mail_id, encoded_mailbox_id)
        };
        let _ =
            seed_pre_boot_queued_workflow_prompt(&boot.state, &target, &wait_id, &run_id, false);

        // Release boot during the Held gap (keeping A as head), then cancel A
        // right before locked front-relay validation (`TEST_BEFORE_FRONT_RELAY_VALIDATION`).
        let state_held = boot.state.clone();
        TEST_BOOT_RESET_HELD_BOUNDARY.with(|slot| {
            slot.replace(Some(Arc::new(move || {
                let _ = state_held.release_boot_queue_predecessors_and_wake_continuations();
            })));
        });
        let state_relay = boot.state.clone();
        let target_relay = target.clone();
        let fired = Arc::new(AtomicBool::new(false));
        let fired_hook = fired.clone();
        TEST_BEFORE_FRONT_RELAY_VALIDATION.with(|slot| {
            slot.replace(Some(Arc::new(move || {
                state_relay
                    .cancel_queued_prompt(&target_relay, &local_mail_id)
                    .expect("cancel local mail A right before front relay validation");
                fired_hook.store(true, Ordering::SeqCst);
            })));
        });

        finish_active_session_turn(&boot.state, &target);
        assert!(fired.load(Ordering::SeqCst));

        if revoke_relay {
            assert!(
                prompts.try_recv().is_err(),
                "revoked relay B must hard-refuse after single bounded rebind"
            );
            let inner = boot.state.inner.lock().unwrap();
            let record = &inner.sessions[inner.find_session_index(&target).unwrap()];
            assert_eq!(record.session.status, SessionStatus::Idle);
            assert_eq!(record.queued_prompts.len(), 2);
        } else {
            let AcpRuntimeCommand::Prompt(turn_1) = phase_sync::receive(
                &prompts,
                "single rebind obtains fresh relay authority and starts B",
            ) else {
                panic!("expected relay B first");
            };
            assert!(turn_1.prompt.contains(&relay_locator));
            finish_active_session_turn(&boot.state, &target);
            let AcpRuntimeCommand::Prompt(turn_2) =
                phase_sync::receive(&prompts, "settled wait W runs once after B finishes")
            else {
                panic!("expected settled wait W second");
            };
            assert!(turn_2.prompt.contains(&wait_id));
            assert!(turn_2.prompt.contains(&run_id));
            finish_active_session_turn(&boot.state, &target);
            assert!(prompts.try_recv().is_err());
        }
    }

    // Part 2 (single shared rebind budget): with `[mail A, mail B, wait W1, wait W2]`,
    // cancelling A + releasing boot in Held gap uses the drain's ONLY rebind budget
    // to bind `B + W1`. Cancelling W1 right before locked validation must NOT rebind
    // a second time to W2.
    let _cleanup = HookCleanup;
    let (temp, _project_root, target, _mailbox_id, _wait_id, _run_id) =
        seed_persisted_boot_wait("single-shared-rebind-budget", true, false, false);
    let boot = boot_before_listen(temp.path());
    boot.state
        .load_delegation_inventory_observed(|_| {})
        .expect("load inventory");
    let (runtime, prompts) = test_acp_runtime_handle(AcpAgent::Cursor, "single-rebind-budget");
    boot.state
        .install_test_acp_runtime_override(AcpAgent::Cursor, runtime);
    let dispatch = match boot
        .state
        .dispatch_human_turn(&target, human_send_request("Turn 0"))
        .unwrap()
    {
        DispatchTurnResult::Dispatched(d) | DispatchTurnResult::DispatchedAfterQueue(d) => d,
        DispatchTurnResult::Queued => panic!("expected immediate dispatch"),
    };
    assert!(matches!(
        deliver_turn_dispatch(&boot.state, dispatch),
        TurnDispatchDeliveryOutcome::Delivered
    ));
    let _ = phase_sync::receive(&prompts, "Turn 0 starts");
    boot.state.reconcile_unread_mailbox_wakeups_after_boot();
    let (mail_a_id, w1_id) = {
        let mut inner = boot.state.inner.lock().unwrap();
        let index = inner.find_session_index(&target).unwrap();
        let record = inner.session_mut_by_index(index).unwrap();
        let mail_a_id = record.queued_prompts[0].pending_prompt.id.clone();
        queue_prompt_on_record_with_source(
            record,
            PendingPrompt {
                engram_interrupted: false,
                is_engram_retained: false,
                attachments: Vec::new(),
                id: "mail-b-prompt".to_owned(),
                timestamp: stamp_now(),
                text: "Mail B".to_owned(),
                expanded_text: None,
                source: Some(MessageSource::mailbox(
                    "peer".to_owned(),
                    "Peer".to_owned(),
                    MailboxMessageSource {
                        mailbox_id: "mailbox-b".to_owned(),
                        message_id: "msg-b-1".to_owned(),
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
                id: "wait-w1".to_owned(),
                timestamp: stamp_now(),
                text: "Wait W1".to_owned(),
                expanded_text: None,
                source: None,
            },
            Vec::new(),
            QueuedPromptSource::Orchestrator,
        );
        queue_prompt_on_record_with_source(
            record,
            PendingPrompt {
                engram_interrupted: false,
                is_engram_retained: false,
                attachments: Vec::new(),
                id: "wait-w2".to_owned(),
                timestamp: stamp_now(),
                text: "Wait W2".to_owned(),
                expanded_text: None,
                source: None,
            },
            Vec::new(),
            QueuedPromptSource::Orchestrator,
        );
        sync_pending_prompts(record);
        boot.state.commit_locked(&mut inner).unwrap();
        (mail_a_id, "wait-w1".to_owned())
    };
    let state_held = boot.state.clone();
    let target_held = target.clone();
    TEST_BOOT_RESET_HELD_BOUNDARY.with(|slot| {
        slot.replace(Some(Arc::new(move || {
            state_held
                .cancel_queued_prompt(&target_held, &mail_a_id)
                .unwrap();
            let _ = state_held.release_boot_queue_predecessors_and_wake_continuations();
        })));
    });
    let state_post = boot.state.clone();
    let target_post = target.clone();
    let cancel_w1_fired = Arc::new(AtomicBool::new(false));
    let cancel_w1_hook = cancel_w1_fired.clone();
    TEST_BEFORE_FRONT_RELAY_VALIDATION.with(|slot| {
        slot.replace(Some(Arc::new(move || {
            state_post
                .cancel_queued_prompt(&target_post, &w1_id)
                .unwrap();
            cancel_w1_hook.store(true, Ordering::SeqCst);
        })));
    });
    finish_active_session_turn(&boot.state, &target);
    assert!(cancel_w1_fired.load(Ordering::SeqCst));
    assert!(
        prompts.try_recv().is_err(),
        "cancelling bound W1 after Held rebind must not consume a second rebind to W2"
    );
    let inner = boot.state.inner.lock().unwrap();
    let record = &inner.sessions[inner.find_session_index(&target).unwrap()];
    assert_eq!(record.session.status, SessionStatus::Idle);
    assert_eq!(record.queued_prompts.len(), 2);
}

#[test]
fn automatic_human_wake_yields_to_valid_human_send_when_leading_mail_cancelled_mid_capture() {
    struct HookCleanup;
    impl Drop for HookCleanup {
        fn drop(&mut self) {
            TEST_CLAUDE_EXECUTABLE.with(|slot| slot.borrow_mut().take());
            TEST_DEDICATED_COMMAND_INSPECTOR.with(|slot| slot.borrow_mut().take());
            TEST_CLAUDE_BEFORE_DECLARATION_READ.with(|slot| slot.borrow_mut().take());
            TEST_CARRIER_BOUND_WAKE_AFTER_CAPTURE.with(|slot| slot.borrow_mut().take());
        }
    }
    let _cleanup = HookCleanup;

    let temp = TestTempRoot::create("auto-human-yields-to-human-send-on-mail-cancel");
    let project_root = temp.path().join("project");
    fs::create_dir_all(&project_root).unwrap();
    fs::write(
        project_root.join(".engram-project"),
        "project = github.com/grlap/TermAl\n",
    )
    .unwrap();

    let mut inner = StateInner::new();
    let project_id = inner
        .create_project(
            Some("ClaudeAutoYield".to_owned()),
            project_root.to_string_lossy().into_owned(),
            LOCAL_REMOTE_ID.to_owned(),
        )
        .id;
    inner
        .projects
        .iter_mut()
        .find(|project| project.id == project_id)
        .unwrap()
        .engram = Some(EngramProjectSettings {
        enabled: true,
        execution_observability: true,
        binary_path: Some("C:/tools/engram.exe".to_owned()),
        home: Some("C:/engram-home".to_owned()),
        deadline_ms: Some(250),
        ..EngramProjectSettings::default()
    });
    inner.preferences.engram.developer_name = "auto-human-yield-test".to_owned();
    let session_id = inner
        .create_session(
            Agent::Claude,
            Some("ClaudeRoot".to_owned()),
            project_root.to_string_lossy().into_owned(),
            Some(project_id),
            None,
        )
        .session
        .id;
    {
        let index = inner.find_session_index(&session_id).unwrap();
        let record = inner.session_mut_by_index(index).unwrap();
        queue_prompt_on_record_with_source(
            record,
            PendingPrompt {
                engram_interrupted: false,
                is_engram_retained: false,
                attachments: Vec::new(),
                id: "leading-mail-before-h2".to_owned(),
                timestamp: stamp_now(),
                text: "Leading mail before H2".to_owned(),
                expanded_text: None,
                source: Some(MessageSource::mailbox(
                    "peer".to_owned(),
                    "Peer".to_owned(),
                    MailboxMessageSource {
                        mailbox_id: "mailbox-before-h2".to_owned(),
                        message_id: "msg-before-h2-1".to_owned(),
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
                id: "h2-auto-human".to_owned(),
                timestamp: stamp_now(),
                text: "H2 queued behind mail".to_owned(),
                expanded_text: None,
                source: None,
            },
            Vec::new(),
            QueuedPromptSource::Human,
        );
        sync_pending_prompts(record);
    }
    persist_state(&temp.path().join("termal.sqlite"), &inner).unwrap();

    let mut state = AppState::new_before_listen_with_paths(
        temp.path().to_string_lossy().into_owned(),
        temp.path().join("termal.sqlite"),
        temp.path().join("orchestrators.json"),
    )
    .unwrap();
    state.select_test_scripted_engram_budget_clock();
    state.agent_runtime_spawning_enabled = true;
    let (launch_tx, launch_rx) = mpsc::sync_channel::<()>(1);
    TEST_CLAUDE_EXECUTABLE.with(|slot| slot.replace(Some(temp.path().join("unused-claude"))));
    TEST_DEDICATED_COMMAND_INSPECTOR.with(|slot| {
        slot.replace(Some(Box::new(move |_command| {
            let _ = launch_tx.send(());
            bail!("fixture stopped before Claude process launch")
        })));
    });
    state.load_delegation_inventory_observed(|_| {}).unwrap();
    assert!(state.refresh_engram_project_declaration_for_session_off_lock(&session_id));

    // 1. Record an earlier automatic Human completion wake for H2 (`allow_human_head: true`)
    //    plus a post-naming boot wake while mail is at head.
    {
        let mut inner = state.inner.lock().unwrap();
        let index = inner.find_session_index(&session_id).unwrap();
        record_boot_deferred_automatic_human_wake_locked(&mut inner, index, "h2-auto-human");
        inner
            .engram_post_naming_boot_wakes
            .insert(session_id.clone());
    }
    // 2. Submit a later explicit HumanSend H3 during boot.
    let human_res = state
        .dispatch_human_turn(&session_id, human_send_request("Explicit H3 HumanSend"))
        .unwrap();
    assert!(matches!(human_res, DispatchTurnResult::Queued));

    // Release boot readiness: even with leading mail ahead of H2, the parallel
    // post-naming observer must be suppressed (carried as PostNamingContinuation
    // fallback) because a valid HumanSend can reach H2 behind mail.
    let deferred = state.release_boot_queue_predecessors_and_wake_continuations();
    assert!(
        deferred
            .get(&session_id)
            .is_some_and(|wakes| wakes.iter().any(|wake| matches!(
                wake,
                BootDeferredOrdinaryWake::PostNamingContinuation {
                    had_post_naming_wake: true
                }
            ))),
        "post-naming observer must defer to replay while valid HumanSend reaches Human behind mail"
    );

    // Cancel leading mail mid-capture when the earlier automatic H2 wake runs,
    // and inject strict `.engram-project` declaration read failure.
    let state_hook = state.clone();
    let session_hook = session_id.clone();
    let cancel_fired = Arc::new(AtomicBool::new(false));
    let cancel_flag = cancel_fired.clone();
    TEST_CARRIER_BOUND_WAKE_AFTER_CAPTURE.with(|slot| {
        slot.replace(Some(Arc::new(move || {
            state_hook
                .cancel_queued_prompt(&session_hook, "leading-mail-before-h2")
                .unwrap();
            cancel_flag.store(true, Ordering::SeqCst);
        })));
    });
    let saved_decl = project_root.join("saved-engram-project");
    TEST_CLAUDE_BEFORE_DECLARATION_READ.with(|slot| {
        slot.replace(Some(Box::new(move |path| {
            assert!(fs::metadata(path).unwrap().is_file());
            fs::rename(path, &saved_decl).unwrap();
            fs::create_dir(path).unwrap();
        })));
    });

    state.dispatch_boot_deferred_ordinary_wakes(deferred, &HashSet::new());

    assert!(cancel_fired.load(Ordering::SeqCst));
    assert!(
        launch_rx.try_recv().is_err(),
        "automatic H2 wake must yield to valid HumanSend H3 so strict Claude declaration check runs"
    );
    let inner = state.inner.lock().unwrap();
    let record = &inner.sessions[inner.find_session_index(&session_id).unwrap()];
    assert!(matches!(record.runtime, SessionRuntime::None));
    assert_eq!(record.session.status, SessionStatus::Error);
    assert!(record.orchestrator_auto_dispatch_blocked);
    assert!(
        record
            .session
            .preview
            .contains("Engram eligibility is unavailable")
            && record.session.preview.contains("TermAl could not inspect"),
        "expected strict Claude declaration-read failure preview, got: {}",
        record.session.preview
    );
    drop(inner);
    state.shutdown_persist_blocking();
}

#[test]
fn paused_leading_mailbox_explicit_human_send_starts_human_first_before_and_after_boot_readiness() {
    // Subcase 1 & 2: Paused `[M, H1]` with explicit HumanSend both BEFORE and
    // AFTER boot readiness. Eligible `H1` must start first; `M` must not start
    // from `H1`'s pause-override privilege; after `H1` finishes, `M` stays
    // paused until an independent explicit `Resume`.
    for before_boot_readiness in [true, false] {
        let label = if before_boot_readiness {
            "paused-mail-h1-pre-boot"
        } else {
            "paused-mail-h1-post-boot"
        };
        let state = test_app_state();
        let session_id = create_cursor_session(&state, label);
        let (runtime, prompts) = test_acp_runtime_handle(AcpAgent::Cursor, label);
        {
            let mut inner = state.inner.lock().unwrap();
            inner.boot_queue_predecessors_ready = !before_boot_readiness;
            let index = inner.find_session_index(&session_id).unwrap();
            let record = inner.session_mut_by_index(index).unwrap();
            record.runtime = SessionRuntime::Acp(runtime);
            record.session.status = SessionStatus::Idle;
            record.orchestrator_auto_dispatch_blocked = true;
            queue_prompt_on_record_with_source(
                record,
                PendingPrompt {
                    id: format!("mail-paused-{label}"),
                    timestamp: stamp_now(),
                    text: format!("Paused leading mailbox {label}"),
                    expanded_text: None,
                    attachments: Vec::new(),
                    source: None,
                    engram_interrupted: false,
                    is_engram_retained: false,
                },
                Vec::new(),
                QueuedPromptSource::Mailbox,
            );
            state.commit_locked(&mut inner).unwrap();
        }

        let send_text = format!("Explicit human prompt H1 {label}");
        let result = state
            .dispatch_human_turn(
                &session_id,
                SendMessageRequest {
                    text: send_text.clone(),
                    expanded_text: None,
                    attachments: Vec::new(),
                    source_session_id: None,
                    source_mailbox: None,
                },
            )
            .expect("explicit HumanSend should be accepted");

        if before_boot_readiness {
            assert!(matches!(result, DispatchTurnResult::Queued));
            assert!(
                prompts.try_recv().is_err(),
                "pre-boot HumanSend behind leading mailbox must wait for boot readiness"
            );
            let deferred = state.release_boot_queue_predecessors_and_wake_continuations();
            state.dispatch_boot_deferred_ordinary_wakes(deferred, &HashSet::new());
        } else {
            let DispatchTurnResult::DispatchedAfterQueue(dispatch) = result else {
                panic!(
                    "post-boot explicit HumanSend on paused [M, H1] should dispatch immediately"
                );
            };
            assert!(matches!(
                deliver_turn_dispatch(&state, dispatch),
                TurnDispatchDeliveryOutcome::Delivered
            ));
        }

        let AcpRuntimeCommand::Prompt(first_turn) = phase_sync::receive(
            &prompts,
            "eligible explicit HumanSend H1 must start first ahead of paused mailbox M",
        ) else {
            panic!("expected H1 prompt");
        };
        assert!(
            first_turn.prompt.contains(&send_text),
            "paused [M, H1] ({label}) must start H1 first, NOT M; got: {}",
            first_turn.prompt
        );
        assert!(
            !first_turn.prompt.contains("Paused leading mailbox"),
            "paused mailbox M must never start from H1's explicit HumanSend privilege"
        );
        {
            let inner = state.inner.lock().unwrap();
            let record = &inner.sessions[inner.find_session_index(&session_id).unwrap()];
            assert_eq!(record.queued_prompts.len(), 1);
            assert_eq!(record.queued_prompts[0].source, QueuedPromptSource::Mailbox);
        }

        // Starting H1 lifts the session pause (`start_turn_on_record`), so M
        // runs second only AFTER H1 completes — never before H1.
        finish_active_session_turn(&state, &session_id);
        let AcpRuntimeCommand::Prompt(second_turn) =
            phase_sync::receive(&prompts, "mailbox M runs second only after H1 finishes")
        else {
            panic!("expected M prompt after H1 finishes");
        };
        assert!(second_turn.prompt.contains("Paused leading mailbox"));
        finish_active_session_turn(&state, &session_id);
        assert!(prompts.try_recv().is_err());
        state.shutdown_persist_blocking();
    }

    // Subcase 3: Unpaused `[M, H1]` with pre-boot explicit HumanSend preserves
    // normal FIFO mail-first order (`M` first, then `H1` after `M` finishes).
    {
        let state = test_app_state();
        let session_id = create_cursor_session(&state, "unpaused-mail-h1-pre");
        let (runtime, prompts) = test_acp_runtime_handle(AcpAgent::Cursor, "unpaused-mail-h1-pre");
        {
            let mut inner = state.inner.lock().unwrap();
            inner.boot_queue_predecessors_ready = false;
            let index = inner.find_session_index(&session_id).unwrap();
            let record = inner.session_mut_by_index(index).unwrap();
            record.runtime = SessionRuntime::Acp(runtime);
            record.session.status = SessionStatus::Idle;
            record.orchestrator_auto_dispatch_blocked = false;
            queue_prompt_on_record_with_source(
                record,
                PendingPrompt {
                    id: "mail-unpaused-pre".to_owned(),
                    timestamp: stamp_now(),
                    text: "Unpaused leading mailbox M".to_owned(),
                    expanded_text: None,
                    attachments: Vec::new(),
                    source: None,
                    engram_interrupted: false,
                    is_engram_retained: false,
                },
                Vec::new(),
                QueuedPromptSource::Mailbox,
            );
            state.commit_locked(&mut inner).unwrap();
        }

        let result = state
            .dispatch_human_turn(
                &session_id,
                SendMessageRequest {
                    text: "Unpaused human prompt H1".to_owned(),
                    expanded_text: None,
                    attachments: Vec::new(),
                    source_session_id: None,
                    source_mailbox: None,
                },
            )
            .expect("explicit HumanSend should be accepted");
        assert!(matches!(result, DispatchTurnResult::Queued));
        assert!(prompts.try_recv().is_err());

        let deferred = state.release_boot_queue_predecessors_and_wake_continuations();
        state.dispatch_boot_deferred_ordinary_wakes(deferred, &HashSet::new());

        let AcpRuntimeCommand::Prompt(first_turn) =
            phase_sync::receive(&prompts, "unpaused [M, H1] must run M first in FIFO order")
        else {
            panic!("expected M first");
        };
        assert!(first_turn.prompt.contains("Unpaused leading mailbox M"));
        finish_active_session_turn(&state, &session_id);

        let AcpRuntimeCommand::Prompt(second_turn) =
            phase_sync::receive(&prompts, "H1 runs after M finishes")
        else {
            panic!("expected H1 second");
        };
        assert!(second_turn.prompt.contains("Unpaused human prompt H1"));
        finish_active_session_turn(&state, &session_id);
        assert!(prompts.try_recv().is_err());
        state.shutdown_persist_blocking();
    }

    // Subcase 4: Paused `[M, H1]` with Stop before boot readiness must start
    // neither H1 nor M on boot release.
    {
        let state = test_app_state();
        let session_id = create_cursor_session(&state, "paused-mail-h1-stop");
        let (runtime, prompts) = test_acp_runtime_handle(AcpAgent::Cursor, "paused-mail-h1-stop");
        {
            let mut inner = state.inner.lock().unwrap();
            inner.boot_queue_predecessors_ready = false;
            let index = inner.find_session_index(&session_id).unwrap();
            let record = inner.session_mut_by_index(index).unwrap();
            record.runtime = SessionRuntime::Acp(runtime);
            record.session.status = SessionStatus::Idle;
            record.orchestrator_auto_dispatch_blocked = true;
            queue_prompt_on_record_with_source(
                record,
                PendingPrompt {
                    id: "mail-paused-stop".to_owned(),
                    timestamp: stamp_now(),
                    text: "Paused mailbox before Stop".to_owned(),
                    expanded_text: None,
                    attachments: Vec::new(),
                    source: None,
                    engram_interrupted: false,
                    is_engram_retained: false,
                },
                Vec::new(),
                QueuedPromptSource::Mailbox,
            );
            state.commit_locked(&mut inner).unwrap();
        }

        let result = state
            .dispatch_human_turn(
                &session_id,
                SendMessageRequest {
                    text: "Paused H1 before Stop".to_owned(),
                    expanded_text: None,
                    attachments: Vec::new(),
                    source_session_id: None,
                    source_mailbox: None,
                },
            )
            .expect("explicit HumanSend should be accepted");
        assert!(matches!(result, DispatchTurnResult::Queued));
        {
            let mut inner = state.inner.lock().unwrap();
            let index = inner.find_session_index(&session_id).unwrap();
            let record = inner.session_mut_by_index(index).unwrap();
            record.runtime_stop_generation = record.runtime_stop_generation.wrapping_add(1);
            record.operator_stop_generation = record.operator_stop_generation.wrapping_add(1);
        }

        let deferred = state.release_boot_queue_predecessors_and_wake_continuations();
        state.dispatch_boot_deferred_ordinary_wakes(deferred, &HashSet::new());
        assert!(
            prompts.try_recv().is_err(),
            "Stop before boot readiness must prevent both H1 and M from starting"
        );
        state.shutdown_persist_blocking();
    }

    // Subcase 5: Paused `[M (durability-held), H1]` before boot readiness must
    // preserve the durability hold and start neither H1 nor M on boot release.
    {
        let state = test_app_state();
        let session_id = create_cursor_session(&state, "paused-mail-held-h1-pre");
        let (runtime, prompts) =
            test_acp_runtime_handle(AcpAgent::Cursor, "paused-mail-held-h1-pre");
        {
            let mut inner = state.inner.lock().unwrap();
            inner.boot_queue_predecessors_ready = false;
            let index = inner.find_session_index(&session_id).unwrap();
            let record = inner.session_mut_by_index(index).unwrap();
            record.runtime = SessionRuntime::Acp(runtime);
            record.session.status = SessionStatus::Idle;
            record.orchestrator_auto_dispatch_blocked = true;
            let mail_id = "mail-durability-held".to_owned();
            queue_prompt_on_record_with_source(
                record,
                PendingPrompt {
                    id: mail_id.clone(),
                    timestamp: stamp_now(),
                    text: "Durability-held leading mailbox".to_owned(),
                    expanded_text: None,
                    attachments: Vec::new(),
                    source: None,
                    engram_interrupted: false,
                    is_engram_retained: false,
                },
                Vec::new(),
                QueuedPromptSource::Mailbox,
            );
            let content = queued_prompt_durability_content(&record.queued_prompts[0]);
            record.queued_prompt_durability_holds.insert(
                mail_id,
                QueuedPromptDurabilityHold {
                    wait_key: None,
                    nonce: "held-mail-nonce".to_owned(),
                    content,
                    failure: None,
                    acknowledged: false,
                },
            );
            state.commit_locked(&mut inner).unwrap();
        }

        let result = state
            .dispatch_human_turn(
                &session_id,
                SendMessageRequest {
                    text: "H1 behind durability-held M".to_owned(),
                    expanded_text: None,
                    attachments: Vec::new(),
                    source_session_id: None,
                    source_mailbox: None,
                },
            )
            .expect("explicit HumanSend should be accepted");
        assert!(matches!(result, DispatchTurnResult::Queued));

        let deferred = state.release_boot_queue_predecessors_and_wake_continuations();
        state.dispatch_boot_deferred_ordinary_wakes(deferred, &HashSet::new());
        assert!(
            prompts.try_recv().is_err(),
            "durability-held leading mailbox must block both H1 and M"
        );
        state.shutdown_persist_blocking();
    }

    // Subcase 6: Paused `[native wait replacement_at_head, H1]` before boot
    // readiness must preserve the `replacement_at_head` guard so H1 never
    // overtakes the replacement head on boot release.
    {
        let temp = TestTempRoot::create("paused-wait-replacement-h1-pre");
        let boot = boot_before_listen(temp.path());
        boot.state
            .load_delegation_inventory_observed(|_| {})
            .expect("load inventory");
        let session_id = create_cursor_session(&boot.state, "paused-wait-replacement-h1-pre");
        let (runtime, prompts) =
            test_acp_runtime_handle(AcpAgent::Cursor, "paused-wait-replacement-h1-pre");
        let orig_id = {
            let mut inner = boot.state.inner.lock().unwrap();
            inner.boot_queue_predecessors_ready = false;
            let wait = crate::tests::session_stop_idle_wait::seeded_delegation_wait(
                "native-wait-replacement-head",
                &session_id,
            );
            let index = inner.find_session_index(&session_id).unwrap();
            let orig_id = crate::prompt_queue::wait_delivery::queue(
                &mut inner,
                index,
                crate::prompt_queue::wait_delivery::Source::Delegation(&wait),
                "Native wait replacement head".to_owned(),
            )
            .expect("queue native wait head");
            let record = inner.session_mut_by_index(index).unwrap();
            record.runtime = SessionRuntime::Acp(runtime);
            record.session.status = SessionStatus::Idle;
            let queued_entry = record.queued_prompts.pop_front().unwrap();
            record.queued_prompt_durability_holds.remove(&orig_id);
            let active_gen = record.active_turn_generation;
            let mut delivery = record.prompt_deliveries.get(&orig_id).unwrap().clone();
            delivery.disposition = PromptDeliveryDisposition::Rejected;
            delivery.turn_generation = Some(active_gen);
            delivery.entry = Some(queued_entry);
            record
                .prompt_deliveries
                .insert_mut(orig_id.clone(), delivery);
            boot.state.commit_locked(&mut inner).unwrap();
            orig_id
        };
        let rep_id = boot
            .state
            .requeue_rejected_prompt_delivery_at(&session_id, &orig_id, true)
            .expect("requeue rejected native wait into replacement_at_head");
        {
            let mut inner = boot.state.inner.lock().unwrap();
            let index = inner.find_session_index(&session_id).unwrap();
            let record = inner.session_mut_by_index(index).unwrap();
            assert_eq!(record.queued_prompts[0].pending_prompt.id, rep_id);
            record
                .queued_prompt_durability_holds
                .get_mut(&rep_id)
                .unwrap()
                .acknowledged = true;
            record.orchestrator_auto_dispatch_blocked = true;
            assert!(crate::prompt_queue::wait_delivery::replacement_at_head(
                record
            ));
            boot.state.commit_locked(&mut inner).unwrap();
        }

        let result = boot
            .state
            .dispatch_human_turn(
                &session_id,
                SendMessageRequest {
                    text: "H1 behind paused native wait replacement head".to_owned(),
                    expanded_text: None,
                    attachments: Vec::new(),
                    source_session_id: None,
                    source_mailbox: None,
                },
            )
            .expect("explicit HumanSend should be accepted");
        assert!(matches!(result, DispatchTurnResult::Queued));

        let deferred = boot
            .state
            .release_boot_queue_predecessors_and_wake_continuations();
        boot.state
            .dispatch_boot_deferred_ordinary_wakes(deferred, &HashSet::new());
        assert!(
            prompts.try_recv().is_err(),
            "paused native wait replacement_at_head must block H1 from overtaking it and stay paused"
        );
        {
            let inner = boot.state.inner.lock().unwrap();
            let record = &inner.sessions[inner.find_session_index(&session_id).unwrap()];
            assert!(record.orchestrator_auto_dispatch_blocked);
            assert_eq!(record.queued_prompts.len(), 2);
            assert_eq!(record.queued_prompts[0].pending_prompt.id, rep_id);
        }
        // Explicit Resume starts native wait replacement_at_head first, then H1 second.
        boot.state
            .resume_session_queue(&session_id)
            .expect("explicit Resume should start native wait replacement_at_head first");
        let AcpRuntimeCommand::Prompt(first_turn) = phase_sync::receive(
            &prompts,
            "explicit Resume starts native wait replacement_at_head before H1",
        ) else {
            panic!("expected native wait replacement head first");
        };
        assert!(
            first_turn.prompt.contains("Native wait replacement head"),
            "H1 must never overtake native wait replacement_at_head; got: {}",
            first_turn.prompt
        );
        finish_active_session_turn(&boot.state, &session_id);
        let AcpRuntimeCommand::Prompt(second_turn) = phase_sync::receive(
            &prompts,
            "H1 runs second after native wait replacement_at_head",
        ) else {
            panic!("expected H1 second");
        };
        assert!(
            second_turn
                .prompt
                .contains("H1 behind paused native wait replacement head")
        );
        finish_active_session_turn(&boot.state, &session_id);
        assert!(prompts.try_recv().is_err());
        boot.state.shutdown_persist_blocking();
    }

    // Subcase 7: Paused `[M, H1]` with `H1` cancelled before boot readiness
    // leaves `M` paused (`M` never starts from the cancelled HumanSend), and an
    // independent explicit `Resume` starts `M`.
    {
        let state = test_app_state();
        let session_id = create_cursor_session(&state, "paused-mail-h1-cancelled");
        let (runtime, prompts) =
            test_acp_runtime_handle(AcpAgent::Cursor, "paused-mail-h1-cancelled");
        {
            let mut inner = state.inner.lock().unwrap();
            inner.boot_queue_predecessors_ready = false;
            let index = inner.find_session_index(&session_id).unwrap();
            let record = inner.session_mut_by_index(index).unwrap();
            record.runtime = SessionRuntime::Acp(runtime);
            record.session.status = SessionStatus::Idle;
            record.orchestrator_auto_dispatch_blocked = true;
            queue_prompt_on_record_with_source(
                record,
                PendingPrompt {
                    id: "mail-paused-cancel-h1".to_owned(),
                    timestamp: stamp_now(),
                    text: "Paused mailbox when H1 cancelled".to_owned(),
                    expanded_text: None,
                    attachments: Vec::new(),
                    source: None,
                    engram_interrupted: false,
                    is_engram_retained: false,
                },
                Vec::new(),
                QueuedPromptSource::Mailbox,
            );
            state.commit_locked(&mut inner).unwrap();
        }
        let result = state
            .dispatch_human_turn(
                &session_id,
                SendMessageRequest {
                    text: "Cancelled H1".to_owned(),
                    expanded_text: None,
                    attachments: Vec::new(),
                    source_session_id: None,
                    source_mailbox: None,
                },
            )
            .expect("explicit HumanSend accepted");
        assert!(matches!(result, DispatchTurnResult::Queued));
        let h1_id = {
            let inner = state.inner.lock().unwrap();
            inner.sessions[inner.find_session_index(&session_id).unwrap()].queued_prompts[1]
                .pending_prompt
                .id
                .clone()
        };
        state
            .cancel_queued_prompt(&session_id, &h1_id)
            .expect("cancel H1 before boot readiness");

        let deferred = state.release_boot_queue_predecessors_and_wake_continuations();
        state.dispatch_boot_deferred_ordinary_wakes(deferred, &HashSet::new());
        assert!(
            prompts.try_recv().is_err(),
            "cancelling H1 must leave paused mailbox M untouched"
        );
        {
            let inner = state.inner.lock().unwrap();
            let record = &inner.sessions[inner.find_session_index(&session_id).unwrap()];
            assert!(record.orchestrator_auto_dispatch_blocked);
            assert_eq!(record.queued_prompts.len(), 1);
        }
        state
            .resume_session_queue(&session_id)
            .expect("independent explicit Resume starts paused M");
        let AcpRuntimeCommand::Prompt(resumed) =
            phase_sync::receive(&prompts, "explicit Resume starts M")
        else {
            panic!("expected M on explicit Resume");
        };
        assert!(resumed.prompt.contains("Paused mailbox when H1 cancelled"));
        finish_active_session_turn(&state, &session_id);
        assert!(prompts.try_recv().is_err());
        state.shutdown_persist_blocking();
    }

    // Subcase 8: Paused `[U, H1]` (explicit `HumanSend`) and paused `[U, U2]`
    // (ordinary `User` Send via `recover_blocked_queue_with_existing_user_prompt`)
    // with an ordinary `User` head at first capture where a real never-woken
    // mailbox `M` is inserted at head by
    // `reconcile_never_woken_mailbox_notifications_for_session` before the next
    // capture must NEVER lend the deferred Send's pause bypass to `M` (nor skip
    // to `U`): `M` stays queued at head, pause stays active, zero starts occur,
    // and only an independent explicit `Resume` starts `M` once. Without `M`,
    // the same deferred Send still starts `U` once.
    for use_ordinary_user_send in [false, true] {
        let send_kind = if use_ordinary_user_send {
            "user-send"
        } else {
            "human-send"
        };
        let expected_second_source = if use_ordinary_user_send {
            QueuedPromptSource::User
        } else {
            QueuedPromptSource::Human
        };
        for with_never_woken_mail in [true, false] {
            let mode = if with_never_woken_mail {
                format!("{send_kind}-reconciled-never-woken-mail")
            } else {
                format!("{send_kind}-without-mail-control")
            };
            let temp = TestTempRoot::create(&format!("paused-u-send-{mode}"));
            let boot = boot_before_listen(temp.path());
            boot.state
                .load_delegation_inventory_observed(|_| {})
                .expect("load inventory");
            let state = boot.state.clone();
            let sender_id = create_cursor_session(&state, &format!("paused-u-sender-{mode}"));
            let session_id = create_cursor_session(&state, &format!("paused-u-target-{mode}"));
            let (runtime, prompts) =
                test_acp_runtime_handle(AcpAgent::Cursor, &format!("paused-u-send-{mode}"));
            {
                let mut inner = state.inner.lock().unwrap();
                inner.boot_queue_predecessors_ready = false;
                let index = inner.find_session_index(&session_id).unwrap();
                let record = inner.session_mut_by_index(index).unwrap();
                record.runtime = SessionRuntime::Acp(runtime);
                record.session.status = SessionStatus::Idle;
                record.orchestrator_auto_dispatch_blocked = true;
                queue_prompt_on_record_with_source(
                    record,
                    PendingPrompt {
                        id: format!("user-head-{mode}"),
                        timestamp: stamp_now(),
                        text: format!("Ordinary User head U ({mode})"),
                        expanded_text: None,
                        attachments: Vec::new(),
                        source: None,
                        engram_interrupted: false,
                        is_engram_retained: false,
                    },
                    Vec::new(),
                    QueuedPromptSource::User,
                );
                state.commit_locked(&mut inner).unwrap();
            }

            let send_text = format!("Deferred Send behind U ({mode})");
            let send_req = SendMessageRequest {
                text: send_text.clone(),
                expanded_text: None,
                attachments: Vec::new(),
                source_session_id: None,
                source_mailbox: None,
            };
            let result = if use_ordinary_user_send {
                state
                    .dispatch_turn(&session_id, send_req)
                    .expect("ordinary User Send behind ordinary U should queue before boot")
            } else {
                state
                    .dispatch_human_turn(&session_id, send_req)
                    .expect("explicit HumanSend behind ordinary U should queue before boot")
            };
            assert!(matches!(result, DispatchTurnResult::Queued));
            assert!(prompts.try_recv().is_err());

            let expected_mailbox_id = if with_never_woken_mail {
                // Append a real never-woken unread mailbox message in the store
                // WITHOUT queueing it yet, so at initial capture the FIFO head is
                // still ordinary `U` and `reconcile_never_woken_mailbox_notifications_for_session`
                // inserts `M` at head before recapture.
                let appended = state
                    .mailbox_store
                    .append(&MailboxAppendInput {
                        sender_session_id: sender_id.clone(),
                        sender_name: "Sender".to_owned(),
                        target_session_id: session_id.clone(),
                        target_name: "Target".to_owned(),
                        body: "Never-woken unread mail M reconciled mid-replay".to_owned(),
                        idempotency_key: format!("paused-u-never-woken-{mode}"),
                        topic: Some("Reconciled never-woken topic".to_owned()),
                        state_stamp: None,
                    })
                    .expect("append real never-woken unread mailbox message");
                Some(appended.mailbox_id.clone())
            } else {
                None
            };

            // Confirm that right before boot replay, ordinary `U` is still head and
            // the deferred Send is intact behind `U` (no mailbox queued yet).
            {
                let inner = state.inner.lock().unwrap();
                let record = &inner.sessions[inner.find_session_index(&session_id).unwrap()];
                assert!(record.orchestrator_auto_dispatch_blocked);
                assert_eq!(record.queued_prompts.len(), 2);
                assert_eq!(record.queued_prompts[0].source, QueuedPromptSource::User);
                assert_eq!(record.queued_prompts[1].source, expected_second_source);
            }

            let deferred = state.release_boot_queue_predecessors_and_wake_continuations();
            state.dispatch_boot_deferred_ordinary_wakes(deferred, &HashSet::new());

            if let Some(mailbox_id) = expected_mailbox_id {
                assert!(
                    prompts.try_recv().is_err(),
                    "reconciled never-woken mailbox M must NOT start via deferred {send_kind} pause bypass (and must not skip to U)"
                );
                {
                    let inner = state.inner.lock().unwrap();
                    let record = &inner.sessions[inner.find_session_index(&session_id).unwrap()];
                    assert!(
                        record.orchestrator_auto_dispatch_blocked,
                        "session pause must remain active after blocking reconciled M ({send_kind})"
                    );
                    assert_eq!(
                        record.queued_prompts.len(),
                        3,
                        "reconciled M must sit ahead of U and deferred Send with zero promotions ({send_kind})"
                    );
                    assert!(
                        record.queued_prompts[0].source.is_mailbox(),
                        "reconciled M must remain queued at FIFO head ({send_kind})"
                    );
                    assert_eq!(record.queued_prompts[1].source, QueuedPromptSource::User);
                    assert_eq!(record.queued_prompts[2].source, expected_second_source);
                }

                // Independent explicit Resume starts M once (then U, then deferred Send).
                state
                    .resume_session_queue(&session_id)
                    .expect("independent explicit Resume starts reconciled paused M");
                let AcpRuntimeCommand::Prompt(mail_turn) =
                    phase_sync::receive(&prompts, "explicit Resume starts reconciled M once")
                else {
                    panic!("expected reconciled M first on explicit Resume");
                };
                assert!(mail_turn.prompt.contains(&mailbox_id));
                finish_active_session_turn(&state, &session_id);

                let AcpRuntimeCommand::Prompt(user_turn) =
                    phase_sync::receive(&prompts, "ordinary U runs second after M completes")
                else {
                    panic!("expected ordinary U second");
                };
                assert!(
                    user_turn
                        .prompt
                        .contains(&format!("Ordinary User head U ({mode})"))
                );
                finish_active_session_turn(&state, &session_id);

                let AcpRuntimeCommand::Prompt(second_turn) =
                    phase_sync::receive(&prompts, "deferred Send runs third after U completes")
                else {
                    panic!("expected deferred Send third");
                };
                assert!(second_turn.prompt.contains(&send_text));
                finish_active_session_turn(&state, &session_id);
                assert!(prompts.try_recv().is_err());
            } else {
                let AcpRuntimeCommand::Prompt(user_turn) = phase_sync::receive(
                    &prompts,
                    "without reconciled M, deferred Send still starts ordinary U once",
                ) else {
                    panic!("expected ordinary U first in control");
                };
                assert!(
                    user_turn
                        .prompt
                        .contains(&format!("Ordinary User head U ({mode})"))
                );
                finish_active_session_turn(&state, &session_id);

                let AcpRuntimeCommand::Prompt(second_turn) =
                    phase_sync::receive(&prompts, "deferred Send runs second after U in control")
                else {
                    panic!("expected deferred Send second in control");
                };
                assert!(second_turn.prompt.contains(&send_text));
                finish_active_session_turn(&state, &session_id);
                assert!(prompts.try_recv().is_err());
            }
            state.shutdown_persist_blocking();
        }
    }
}

#[test]
fn post_boot_paused_mailbox_user_human_send_absent_starts_mail_then_fifo_in_order() {
    // Post-boot steady-state `HumanPromptDrain::Absent` control:
    // After boot readiness, a paused queue `[M (Mailbox), U (User)]` receiving
    // a new explicit Human Send `H` preserves the steady-state contract: `H`
    // cannot overtake `U`, `Absent` activates the already-visible FIFO head `M`
    // once (clearing pause without a separate Resume), then `U` and `H` run in
    // FIFO order.
    let temp = TestTempRoot::create("post-boot-paused-m-u-human-send-absent");
    let boot = boot_before_listen(temp.path());
    boot.state
        .run_post_listen_boot()
        .expect("post-listen boot completes");
    let state = boot.state.clone();
    let session_id = create_cursor_session(&state, "post-boot-paused-m-u-target");
    let (runtime, prompts) =
        test_acp_runtime_handle(AcpAgent::Cursor, "post-boot-paused-m-u-runtime");
    {
        let mut inner = state.inner.lock().unwrap();
        let index = inner.find_session_index(&session_id).unwrap();
        let record = inner.session_mut_by_index(index).unwrap();
        record.runtime = SessionRuntime::Acp(runtime);
        record.session.status = SessionStatus::Idle;
        record.orchestrator_auto_dispatch_blocked = true;
        queue_prompt_on_record_with_source(
            record,
            PendingPrompt {
                id: "post-boot-mail-head".to_owned(),
                timestamp: stamp_now(),
                text: "Already-visible paused mailbox head M".to_owned(),
                expanded_text: None,
                attachments: Vec::new(),
                source: None,
                engram_interrupted: false,
                is_engram_retained: false,
            },
            Vec::new(),
            QueuedPromptSource::Mailbox,
        );
        queue_prompt_on_record_with_source(
            record,
            PendingPrompt {
                id: "post-boot-user-second".to_owned(),
                timestamp: stamp_now(),
                text: "Already-visible paused User U behind M".to_owned(),
                expanded_text: None,
                attachments: Vec::new(),
                source: None,
                engram_interrupted: false,
                is_engram_retained: false,
            },
            Vec::new(),
            QueuedPromptSource::User,
        );
        state.commit_locked(&mut inner).unwrap();
    }

    let send_text = "Steady-state explicit HumanSend H behind [M, U]".to_owned();
    let dispatch = match state
        .dispatch_human_turn(
            &session_id,
            SendMessageRequest {
                text: send_text.clone(),
                expanded_text: None,
                attachments: Vec::new(),
                source_session_id: None,
                source_mailbox: None,
            },
        )
        .expect("post-boot explicit HumanSend on paused [M, U] succeeds")
    {
        DispatchTurnResult::DispatchedAfterQueue(dispatch) => dispatch,
        DispatchTurnResult::Dispatched(_) => {
            panic!("post-boot HumanSend on paused [M, U] must start FIFO head M, not direct H")
        }
        DispatchTurnResult::Queued => panic!(
            "post-boot HumanSend on paused [M, U] must activate visible FIFO head M via Absent without a separate Resume"
        ),
    };
    let _ = deliver_turn_dispatch(&state, dispatch);
    let AcpRuntimeCommand::Prompt(mail_turn) = phase_sync::receive(
        &prompts,
        "post-boot Absent starts already-visible M first once",
    ) else {
        panic!("expected M first");
    };
    assert!(
        mail_turn
            .prompt
            .contains("Already-visible paused mailbox head M")
    );
    {
        let inner = state.inner.lock().unwrap();
        let record = &inner.sessions[inner.find_session_index(&session_id).unwrap()];
        assert!(
            !record.orchestrator_auto_dispatch_blocked,
            "starting M via post-boot explicit HumanSend must clear session pause"
        );
    }
    finish_active_session_turn(&state, &session_id);

    let AcpRuntimeCommand::Prompt(user_turn) =
        phase_sync::receive(&prompts, "U runs second after M completes")
    else {
        panic!("expected U second");
    };
    assert!(
        user_turn
            .prompt
            .contains("Already-visible paused User U behind M")
    );
    finish_active_session_turn(&state, &session_id);

    let AcpRuntimeCommand::Prompt(human_turn) =
        phase_sync::receive(&prompts, "H runs third after U completes")
    else {
        panic!("expected H third");
    };
    assert!(human_turn.prompt.contains(&send_text));
    finish_active_session_turn(&state, &session_id);
    assert!(prompts.try_recv().is_err());
    {
        let inner = state.inner.lock().unwrap();
        let record = &inner.sessions[inner.find_session_index(&session_id).unwrap()];
        assert!(record.queued_prompts.is_empty());
        assert!(!record.orchestrator_auto_dispatch_blocked);
    }
    state.shutdown_persist_blocking();
}

#[test]
fn revoke_last_wait_carrier_avoids_unrelated_intent_hashing_and_preserves_carrier_checks() {
    let temp = TestTempRoot::create("revoke-carrier-lazy-intent-check");
    let boot = boot_before_listen(temp.path());
    boot.state
        .run_post_listen_boot()
        .expect("post-listen boot completes");
    let state = boot.state.clone();
    let target = create_cursor_session(&state, "revoke-lazy-intent-target");

    // 1. Unrelated Human cancellation with a queued image-bearing row must do
    //    ZERO `receipted_prompt_intent` computations inside `revoke_last_wait_carrier`.
    let unrelated_human_id = {
        let mut inner = state.inner.lock().unwrap();
        let index = inner.find_session_index(&target).unwrap();
        let img_id = inner.next_message_id();
        let unrelated_id = inner.next_message_id();
        let record = inner.session_mut_by_index(index).unwrap();
        record.orchestrator_auto_dispatch_blocked = true;
        let image_meta = crate::wire::MessageImageAttachment {
            byte_size: 4096,
            file_name: "unrelated.png".to_owned(),
            media_type: "image/png".to_owned(),
        };
        queue_prompt_on_record_with_source(
            record,
            PendingPrompt {
                id: img_id,
                timestamp: stamp_now(),
                text: "Unrelated queued image prompt".to_owned(),
                expanded_text: None,
                attachments: vec![image_meta.clone()],
                source: None,
                engram_interrupted: false,
                is_engram_retained: false,
            },
            vec![crate::runtime::PromptImageAttachment {
                data: "A".repeat(4096),
                metadata: image_meta,
            }],
            QueuedPromptSource::User,
        );
        queue_prompt_on_record_with_source(
            record,
            PendingPrompt {
                id: unrelated_id.clone(),
                timestamp: stamp_now(),
                text: "Unrelated Human prompt to cancel".to_owned(),
                expanded_text: None,
                attachments: Vec::new(),
                source: None,
                engram_interrupted: false,
                is_engram_retained: false,
            },
            Vec::new(),
            QueuedPromptSource::Human,
        );
        state.commit_locked(&mut inner).unwrap();
        unrelated_id
    };

    crate::reset_test_revoke_last_wait_carrier_intent_calls();
    state
        .cancel_queued_prompt(&target, &unrelated_human_id)
        .expect("cancel unrelated Human prompt");
    assert_eq!(
        crate::test_revoke_last_wait_carrier_intent_calls(),
        0,
        "cancelling an unrelated Human prompt must compute zero prompt intents under StateInner"
    );

    // 1b. Unrelated Human cancellation while a promoted, restored head holds an
    //     explicit `Resume` in `HandingOff` must still compute ZERO
    //     `receipted_prompt_intent` calls (filtering grant & carrier identity
    //     before checking `ordinary_queue_entry_is_runnable`).
    let unrelated_human_with_resume_id = {
        let mut inner = state.inner.lock().unwrap();
        let index = inner.find_session_index(&target).unwrap();
        let promoted_id = inner.next_message_id();
        let unrelated_id = inner.next_message_id();
        let record = inner.session_mut_by_index(index).unwrap();
        queue_prompt_on_record_with_source(
            record,
            PendingPrompt {
                id: promoted_id.clone(),
                timestamp: stamp_now(),
                text: "Restored promoted head with explicit Resume".to_owned(),
                expanded_text: None,
                attachments: Vec::new(),
                source: None,
                engram_interrupted: false,
                is_engram_retained: false,
            },
            Vec::new(),
            QueuedPromptSource::User,
        );
        let mut promoted_record = record.queued_prompts.pop_back().expect("promoted record");
        promoted_record.promoted_message_index = Some(0);
        let promoted_intent = crate::prompt_queue::receipted_prompt_intent(&promoted_record);
        let write_ahead = "wa-promoted-resume-unrelated".to_owned();
        let active_turn_generation = record.active_turn_generation;
        let stop_generation = record.runtime_stop_generation;
        let pause_epoch = record.auto_dispatch_pause_epoch;
        record.queued_prompts.push_front(promoted_record);
        record.prompt_deliveries.insert_mut(
            promoted_id.clone(),
            PromptDelivery {
                remote_prompt: None,
                federation_operation: None,
                federation_handoff_started: false,
                disposition: PromptDeliveryDisposition::HandingOff,
                attempt: 1,
                write_ahead: write_ahead.clone(),
                sequence: 1,
                message_id: None,
                turn_generation: None,
                attempt_key: None,
                reason: None,
                entry: None,
                write_ahead_acknowledged: false,
                resume: Some(crate::prompt_queue::PromptDeliveryResume {
                    attempt: 1,
                    write_ahead,
                    promoted_message_index: Some(0),
                    intent: promoted_intent,
                    capacity_nonce: None,
                    active_turn_generation,
                    stop_generation,
                    pause_epoch,
                }),
                runtime_write: PromptRuntimeWrite::default(),
                wait_resume: None,
            },
        );
        queue_prompt_on_record_with_source(
            record,
            PendingPrompt {
                id: unrelated_id.clone(),
                timestamp: stamp_now(),
                text: "Second unrelated Human prompt to cancel".to_owned(),
                expanded_text: None,
                attachments: Vec::new(),
                source: None,
                engram_interrupted: false,
                is_engram_retained: false,
            },
            Vec::new(),
            QueuedPromptSource::Human,
        );
        sync_pending_prompts(record);
        state.commit_locked(&mut inner).unwrap();
        (promoted_id, unrelated_id)
    };

    crate::reset_test_revoke_last_wait_carrier_intent_calls();
    state
        .cancel_queued_prompt(&target, &unrelated_human_with_resume_id.1)
        .expect("cancel unrelated Human prompt with promoted HandingOff Resume head");
    assert_eq!(
        crate::test_revoke_last_wait_carrier_intent_calls(),
        0,
        "cancelling an unrelated Human prompt must compute zero prompt intents even with a promoted HandingOff Resume head"
    );
    {
        let mut inner = state.inner.lock().unwrap();
        let index = inner.find_session_index(&target).unwrap();
        let record = inner.session_mut_by_index(index).unwrap();
        record
            .queued_prompts
            .retain(|q| q.pending_prompt.id != unrelated_human_with_resume_id.0);
        record
            .prompt_deliveries
            .remove_mut(&unrelated_human_with_resume_id.0);
        sync_pending_prompts(record);
        state.commit_locked(&mut inner).unwrap();
    }

    // 2. Affected wait with two confirmed carriers `[H1, H2]` (plus the
    //    unrelated queued image row):
    //    - Cancelling `H1` while `H2` matches preserves the grant and hashes
    //      ONLY the affected wait and surviving carrier `H2` (never the
    //      unrelated image row).
    //    - Mutating `H2`'s content so it no longer matches its recorded intent,
    //      then cancelling `H3` (the remaining matching carrier) revokes the
    //      wait (`requires_explicit_wake = true`).
    let (wait_id, h1_id, h2_id, h3_id) = {
        let mut inner = state.inner.lock().unwrap();
        let index = inner.find_session_index(&target).unwrap();
        let wait_rec = crate::tests::session_stop_idle_wait::seeded_delegation_wait(
            "revoke-lazy-affected-wait",
            &target,
        );
        let wait_id = crate::prompt_queue::wait_delivery::queue(
            &mut inner,
            index,
            crate::prompt_queue::wait_delivery::Source::Delegation(&wait_rec),
            "Affected wait with three carriers".to_owned(),
        )
        .expect("wait queued");
        let h1_id = inner.next_message_id();
        let h2_id = inner.next_message_id();
        let h3_id = inner.next_message_id();
        let record = inner.session_mut_by_index(index).unwrap();
        // Place the wait at the runnable FIFO head while keeping the unrelated
        // image-bearing row in `queued_prompts` to prove it is never hashed.
        let wait_pos = record
            .queued_prompts
            .iter()
            .position(|q| q.pending_prompt.id == wait_id)
            .unwrap();
        let wait_entry = record.queued_prompts.remove(wait_pos).unwrap();
        record.queued_prompts.push_front(wait_entry);
        record.orchestrator_auto_dispatch_blocked = false;
        sync_pending_prompts(record);
        for (id, text) in [
            (&h1_id, "Carrier H1"),
            (&h2_id, "Carrier H2"),
            (&h3_id, "Carrier H3"),
        ] {
            queue_prompt_on_record_with_source(
                record,
                PendingPrompt {
                    id: id.clone(),
                    timestamp: stamp_now(),
                    text: text.to_owned(),
                    expanded_text: None,
                    attachments: Vec::new(),
                    source: None,
                    engram_interrupted: false,
                    is_engram_retained: false,
                },
                Vec::new(),
                QueuedPromptSource::Human,
            );
        }
        let mut owner = crate::prompt_queue::QueuedTurnOwner::capture(record).unwrap();
        assert_eq!(owner.prompt_id, wait_id);
        for id in [&h1_id, &h2_id, &h3_id] {
            let row = record
                .queued_prompts
                .iter()
                .find(|q| q.pending_prompt.id == *id)
                .unwrap();
            owner.required_carriers.insert(
                id.clone(),
                crate::prompt_queue::receipted_prompt_intent(row),
            );
        }
        assert!(crate::prompt_queue::wait_delivery::activate_held_head(
            record, &owner
        ));
        state.commit_locked(&mut inner).unwrap();
        (wait_id, h1_id, h2_id, h3_id)
    };

    crate::reset_test_revoke_last_wait_carrier_intent_calls();
    state
        .cancel_queued_prompt(&target, &h1_id)
        .expect("cancel H1 while H2 and H3 survive");
    let calls_with_surviving = crate::test_revoke_last_wait_carrier_intent_calls();
    assert!(
        calls_with_surviving <= 2,
        "affected wait with matching surviving carrier must hash at most the wait row and one surviving carrier (never unrelated image rows); got {calls_with_surviving}"
    );
    {
        let mut inner = state.inner.lock().unwrap();
        let index = inner.find_session_index(&target).unwrap();
        let record = inner.session_mut_by_index(index).unwrap();
        assert!(
            crate::prompt_queue::wait_delivery::native_wait_allows_orphan_workflow_recovery(
                record, &wait_id
            ),
            "grant must stay active when a matching surviving carrier remains"
        );
        // Replace H2's text so its intent no longer matches the grant.
        let h2_row = record
            .queued_prompts
            .iter_mut()
            .find(|q| q.pending_prompt.id == h2_id)
            .unwrap();
        h2_row.pending_prompt.text = "Replaced H2 with different intent".to_owned();
        sync_pending_prompts(record);
        state.commit_locked(&mut inner).unwrap();
    }

    crate::reset_test_revoke_last_wait_carrier_intent_calls();
    state
        .cancel_queued_prompt(&target, &h3_id)
        .expect("cancel last matching carrier H3");
    let calls_on_revoke = crate::test_revoke_last_wait_carrier_intent_calls();
    assert!(
        calls_on_revoke <= 2,
        "revoking wait must hash only affected wait and remaining referenced carrier H2 (never unrelated image row); got {calls_on_revoke}"
    );
    {
        let inner = state.inner.lock().unwrap();
        let record = &inner.sessions[inner.find_session_index(&target).unwrap()];
        assert!(
            !crate::prompt_queue::wait_delivery::native_wait_allows_orphan_workflow_recovery(
                record, &wait_id
            ),
            "cancelling last matching carrier while H2 has replaced intent must revoke wait"
        );
    }
    state.shutdown_persist_blocking();
}

#[test]
fn wait_batch_refresh_shares_predecessor_prefix_without_quadratic_scans() {
    let temp = TestTempRoot::create("wait-batch-linear-shared-prefix");
    let boot = boot_before_listen(temp.path());
    boot.state
        .run_post_listen_boot()
        .expect("post-listen boot completes");
    let state = boot.state.clone();
    let target = create_cursor_session(&state, "wait-batch-linear-target");

    // Seed three satisfied delegation waits for the same idle empty session so
    // one locked refresh settles A, B, C.
    let wait_ids = ["wait-linear-a", "wait-linear-b", "wait-linear-c"];
    {
        let mut inner = state.inner.lock().unwrap();
        for wait_id in wait_ids {
            inner.delegation_waits.push(
                crate::tests::session_stop_idle_wait::seeded_delegation_wait(wait_id, &target),
            );
        }
        state.commit_locked(&mut inner).unwrap();
    }

    crate::reset_test_wait_batch_predecessor_scan_visits();
    let refresh = {
        let mut inner = state.inner.lock().unwrap();
        crate::delegations::refresh_delegation_waits_locked(&mut inner)
    };
    let scan_visits = crate::test_wait_batch_predecessor_scan_visits();
    assert_eq!(
        scan_visits, 0,
        "settling A, B, C onto an initially empty idle session must scan the initial empty queue once (0 visits) with zero rescans on append; got {scan_visits}"
    );
    assert_eq!(refresh.dispatch_parents.len(), 3);
    assert!(
        refresh
            .queue_result_for_wait(wait_ids[0])
            .dispatch_requested
    );
    assert!(
        !refresh
            .queue_result_for_wait(wait_ids[1])
            .dispatch_requested
    );
    assert!(
        !refresh
            .queue_result_for_wait(wait_ids[2])
            .dispatch_requested
    );
    let prompt_a = refresh.dispatch_parents[0].1.clone();
    let prompt_b = refresh.dispatch_parents[1].1.clone();
    let prompt_c = refresh.dispatch_parents[2].1.clone();
    let (prompt_d, prompt_e) = {
        let mut inner = state.inner.lock().unwrap();
        assert!(
            !inner
                .wait_predecessor_dependencies
                .contains_key(&(target.clone(), prompt_a.clone()))
        );
        assert!(!inner.wait_behind_predecessor_wakes.contains_key(&prompt_a));
        let target_b = inner
            .wait_behind_predecessor_wakes
            .get(&prompt_b)
            .expect("B target");
        let target_c = inner
            .wait_behind_predecessor_wakes
            .get(&prompt_c)
            .expect("C target");
        let dep_b = inner
            .wait_predecessor_dependencies
            .get(&(target.clone(), prompt_b.clone()))
            .expect("B dependency entry");
        let dep_c = inner
            .wait_predecessor_dependencies
            .get(&(target.clone(), prompt_c.clone()))
            .expect("C dependency entry");
        assert!(
            target_b
                .same_batch_predecessors
                .shares_backing_with(&target_c.same_batch_predecessors),
            "targets B and C must share one frozen predecessor slice"
        );
        assert!(
            target_b.same_batch_predecessors.shares_backing_with(dep_b),
            "target B and dependency map B must share the frozen initial prefix"
        );
        assert!(
            target_c.same_batch_predecessors.shares_backing_with(dep_c),
            "target C and dependency map C must share the frozen initial prefix"
        );
        assert_eq!(target_c.same_batch_predecessors.shared_backing_len(), 2);
        assert_eq!(target_b.same_batch_predecessors.owned_len(), 0);
        assert_eq!(target_c.same_batch_predecessors.owned_len(), 0);
        let preds_b: Vec<&str> = target_b
            .same_batch_predecessors
            .iter()
            .map(String::as_str)
            .collect();
        let preds_c: Vec<&str> = target_c
            .same_batch_predecessors
            .iter()
            .map(String::as_str)
            .collect();
        assert_eq!(preds_b, vec![prompt_a.as_str()]);
        assert_eq!(preds_c, vec![prompt_a.as_str(), prompt_b.as_str()]);

        // Retiring B's dependency entry preserves B's target and C's dependency
        // independently while sharing the underlying immutable slice.
        inner.retire_wait_predecessor_dependency(&target, &prompt_b);
        assert!(
            !inner
                .wait_predecessor_dependencies
                .contains_key(&(target.clone(), prompt_b.clone()))
        );
        assert_eq!(
            inner
                .wait_behind_predecessor_wakes
                .get(&prompt_b)
                .unwrap()
                .same_batch_predecessors
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            vec![prompt_a.as_str()]
        );
        assert_eq!(
            inner
                .wait_predecessor_dependencies
                .get(&(target.clone(), prompt_c.clone()))
                .unwrap()
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            vec![prompt_a.as_str(), prompt_b.as_str()]
        );

        // Second refresh with 3 pre-existing live waits [A, B, C]:
        // - Duplicate wait (same wait_id as A -> `wait_delivery::queue` returns None)
        //   must NOT advance the boundary or consume `dispatch_requested`.
        // - First new eligible wait D gets `dispatch_requested = true` with `[A, B, C]`.
        // - Second new eligible wait E gets `dispatch_requested = false` with `[A, B, C, D]`.
        // - Total predecessor scan visits across dup + D + E = 3 (one initial scan of [A, B, C]).
        let dup_wait =
            crate::tests::session_stop_idle_wait::seeded_delegation_wait(wait_ids[0], &target);
        let wait_d =
            crate::tests::session_stop_idle_wait::seeded_delegation_wait("wait-linear-d", &target);
        let wait_e =
            crate::tests::session_stop_idle_wait::seeded_delegation_wait("wait-linear-e", &target);
        let mut rows = Vec::new();
        let mut batch = crate::delegations::WaitRefreshBatchState::new();
        crate::reset_test_wait_batch_predecessor_scan_visits();
        let res_dup = crate::delegations::queue_native_wait_resume_in_batch_locked(
            &mut inner,
            &target,
            "Duplicate A".to_owned(),
            crate::prompt_queue::wait_delivery::Source::Delegation(&dup_wait),
            &mut rows,
            &mut batch,
            false,
        );
        assert!(!res_dup.prompt_queued);
        assert!(!res_dup.dispatch_requested);
        let res_d = crate::delegations::queue_native_wait_resume_in_batch_locked(
            &mut inner,
            &target,
            "Wait D".to_owned(),
            crate::prompt_queue::wait_delivery::Source::Delegation(&wait_d),
            &mut rows,
            &mut batch,
            false,
        );
        let res_e = crate::delegations::queue_native_wait_resume_in_batch_locked(
            &mut inner,
            &target,
            "Wait E".to_owned(),
            crate::prompt_queue::wait_delivery::Source::Delegation(&wait_e),
            &mut rows,
            &mut batch,
            false,
        );
        batch.finish(&mut inner);
        assert_eq!(
            crate::test_wait_batch_predecessor_scan_visits(),
            3,
            "second refresh with 3 pre-existing waits must scan the initial queue once across dup, D, and E"
        );
        assert!(
            res_d.dispatch_requested,
            "first new eligible wait in second refresh must still report dispatch_requested after pre-existing waits and duplicate None"
        );
        assert!(!res_e.dispatch_requested);
        let prompt_d = res_d.eligible_prompt_id.expect("D prompt id");
        let prompt_e = res_e.eligible_prompt_id.expect("E prompt id");
        let target_d = inner
            .wait_behind_predecessor_wakes
            .get(&prompt_d)
            .expect("D target");
        let target_e = inner
            .wait_behind_predecessor_wakes
            .get(&prompt_e)
            .expect("E target");
        assert!(
            target_d
                .same_batch_predecessors
                .shares_backing_with(&target_e.same_batch_predecessors)
        );
        assert_eq!(
            target_d
                .same_batch_predecessors
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            vec![prompt_a.as_str(), prompt_b.as_str(), prompt_c.as_str()]
        );
        assert_eq!(
            target_e
                .same_batch_predecessors
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            vec![
                prompt_a.as_str(),
                prompt_b.as_str(),
                prompt_c.as_str(),
                prompt_d.as_str()
            ]
        );

        // Logical equality on `WaitPredecessorList` must depend only on the
        // exposed predecessor sequence, not internal `shared` vs `extra` layout.
        let shared_longer = crate::delegations::WaitPredecessorList::from_shared_prefix(
            Arc::from([prompt_a.clone(), prompt_b.clone()]),
            1,
        );
        let shared_exact = crate::delegations::WaitPredecessorList::from_shared_prefix(
            Arc::from([prompt_a.clone()]),
            1,
        );
        let owned_exact =
            crate::delegations::WaitPredecessorList::from_owned(vec![prompt_a.clone()]);
        let owned_other =
            crate::delegations::WaitPredecessorList::from_owned(vec![prompt_b.clone()]);
        assert_eq!(shared_longer, shared_exact);
        assert_eq!(shared_exact, owned_exact);
        assert_ne!(shared_exact, owned_other);

        // Boot batch initialization must compute ZERO `receipted_prompt_intent`
        // hashes for leading mailbox rows when (a) only a duplicate wait is
        // queued (`wait_delivery::queue` returns `None`) or (b) a runnable User
        // barrier follows the leading mailbox.
        let boot_mail_id = inner.next_message_id();
        let index = inner.find_session_index(&target).unwrap();
        let record = inner.session_mut_by_index(index).unwrap();
        queue_prompt_on_record_with_source(
            record,
            PendingPrompt {
                id: boot_mail_id.clone(),
                timestamp: stamp_now(),
                text: "Recovered boot mailbox predecessor".to_owned(),
                expanded_text: None,
                attachments: Vec::new(),
                source: None,
                engram_interrupted: false,
                is_engram_retained: false,
            },
            Vec::new(),
            QueuedPromptSource::Mailbox,
        );
        let mail_row = record.queued_prompts.pop_back().expect("mail row");
        record.queued_prompts.push_front(mail_row);
        sync_pending_prompts(record);

        let mut dup_rows = Vec::new();
        let mut dup_batch = crate::delegations::WaitRefreshBatchState::new();
        crate::reset_test_receipted_prompt_intent_calls();
        let dup_boot_res = crate::delegations::queue_native_wait_resume_in_batch_locked(
            &mut inner,
            &target,
            "Duplicate A during boot".to_owned(),
            crate::prompt_queue::wait_delivery::Source::Delegation(&dup_wait),
            &mut dup_rows,
            &mut dup_batch,
            true,
        );
        dup_batch.finish(&mut inner);
        assert!(!dup_boot_res.prompt_queued);
        assert_eq!(
            crate::test_receipted_prompt_intent_calls(),
            0,
            "duplicate-only boot batch must not hash leading mailbox rows"
        );

        let barrier_id = inner.next_message_id();
        let index = inner.find_session_index(&target).unwrap();
        let record = inner.session_mut_by_index(index).unwrap();
        queue_prompt_on_record_with_source(
            record,
            PendingPrompt {
                id: barrier_id,
                timestamp: stamp_now(),
                text: "Runnable User barrier after boot mail".to_owned(),
                expanded_text: None,
                attachments: Vec::new(),
                source: None,
                engram_interrupted: false,
                is_engram_retained: false,
            },
            Vec::new(),
            QueuedPromptSource::User,
        );
        let wait_f =
            crate::tests::session_stop_idle_wait::seeded_delegation_wait("wait-linear-f", &target);
        let mut barrier_rows = Vec::new();
        let mut barrier_batch = crate::delegations::WaitRefreshBatchState::new();
        crate::reset_test_receipted_prompt_intent_calls();
        let barrier_boot_res = crate::delegations::queue_native_wait_resume_in_batch_locked(
            &mut inner,
            &target,
            "Wait F behind User barrier during boot".to_owned(),
            crate::prompt_queue::wait_delivery::Source::Delegation(&wait_f),
            &mut barrier_rows,
            &mut barrier_batch,
            true,
        );
        barrier_batch.finish(&mut inner);
        assert!(barrier_boot_res.prompt_queued);
        assert!(!barrier_boot_res.dispatch_requested);
        assert_eq!(
            crate::test_receipted_prompt_intent_calls(),
            0,
            "boot batch blocked by a runnable User barrier must not hash leading mailbox rows"
        );
        (prompt_d, prompt_e)
    };

    // Durability ACK processing for a multi-wait batch (B and C acknowledging
    // while A stays held) must perform ZERO predecessor withdrawal scans under
    // StateInner when this session has no active withdrawal barriers — even
    // while a DIFFERENT session has both a pending and a failed barrier.
    let other_session = create_cursor_session(&state, "wait-batch-other-session-barrier");
    let (nonce_b, nonce_c) = {
        let mut inner = state.inner.lock().unwrap();
        let _other_token =
            inner.claim_pending_wait_withdrawal_barrier(&other_session, "other-pending-pred");
        inner.note_failed_wait_withdrawal_predecessor(&other_session, "other-failed-pred");
        let idx = inner.find_session_index(&target).unwrap();
        let record = &inner.sessions[idx];
        (
            record.queued_prompt_durability_holds[&prompt_b]
                .nonce
                .clone(),
            record.queued_prompt_durability_holds[&prompt_c]
                .nonce
                .clone(),
        )
    };
    StateInner::reset_test_wait_withdrawal_predecessor_visits();
    state.settle_queued_prompt_durability(&target, &prompt_b, &nonce_b, Ok(()));
    state.settle_queued_prompt_durability(&target, &prompt_c, &nonce_c, Ok(()));
    assert_eq!(
        StateInner::test_wait_withdrawal_predecessor_visits(),
        0,
        "durability ACKs on a session with no withdrawal barriers must perform 0 predecessor withdrawal visits even when another session has active barriers"
    );
    // Verify positive blocking still works end-to-end on this session when a
    // barrier or failure is recorded for A, while an independent prompt stays
    // unblocked:
    // - Pending withdrawal barrier on A keeps D parked on durability ACK.
    // - Failed withdrawal on A drops E's behind-predecessor wake on ACK.
    let (nonce_d, nonce_e) = {
        let mut inner = state.inner.lock().unwrap();
        let pend_token = inner.claim_pending_wait_withdrawal_barrier(&target, &prompt_a);
        assert!(
            inner.prompt_has_pending_wait_withdrawal_barrier(&target, &prompt_d),
            "pending withdrawal barrier on A must block dependent D (stored deps)"
        );
        assert!(
            inner.any_predecessor_has_pending_wait_withdrawal_barrier(
                &target,
                &inner.wait_behind_predecessor_wakes[&prompt_d].same_batch_predecessors,
            ),
            "pending withdrawal barrier on A must block dependent D (same_batch_predecessors)"
        );
        assert!(
            !inner.prompt_has_pending_wait_withdrawal_barrier(&target, "independent-wait-prompt"),
            "independent prompt without A dependency must stay unblocked"
        );
        let idx = inner.find_session_index(&target).unwrap();
        let nonce_d = inner.sessions[idx].queued_prompt_durability_holds[&prompt_d]
            .nonce
            .clone();
        let nonce_e = inner.sessions[idx].queued_prompt_durability_holds[&prompt_e]
            .nonce
            .clone();
        drop(inner);

        state.settle_queued_prompt_durability(&target, &prompt_d, &nonce_d, Ok(()));
        {
            let mut inner = state.inner.lock().unwrap();
            assert!(
                inner.wait_behind_predecessor_wakes.contains_key(&prompt_d),
                "D must stay parked on ACK while A has a pending withdrawal barrier"
            );
            inner.release_pending_wait_withdrawal_barrier(&target, &prompt_a, pend_token);
            assert!(
                !inner.prompt_has_pending_wait_withdrawal_barrier(&target, &prompt_d),
                "releasing A's pending barrier must clear D's pending predicate"
            );
            inner.note_failed_wait_withdrawal_predecessor(&target, &prompt_a);
            assert!(
                inner.prompt_failed_by_wait_withdrawal(&target, &prompt_e),
                "failed withdrawal on A must block dependent E"
            );
            assert!(
                !inner.prompt_failed_by_wait_withdrawal(&target, "independent-wait-prompt"),
                "independent prompt without A dependency must remain unblocked by A's failure"
            );
        }
        (nonce_d, nonce_e)
    };
    let _ = nonce_d;
    state.settle_queued_prompt_durability(&target, &prompt_e, &nonce_e, Ok(()));
    {
        let inner = state.inner.lock().unwrap();
        assert!(
            !inner.wait_behind_predecessor_wakes.contains_key(&prompt_e),
            "E must not retain behind-predecessor wake once A failed withdrawal"
        );
    }
    state.shutdown_persist_blocking();
}
