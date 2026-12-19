//! ACP wire delivery proof, cold-boot orphan rebind, out-of-order same-batch
//! ACK activation, carrier-bound reset rebind, scheduled Codex fast-rejection
//! retry, cross-refresh survival, and Windows reset loss transfer tests.
//!
//! Owns these tests only; shared fixtures live in `super` (`settled_delivery.rs`).

use super::*;

#[test]
fn settled_wait_acp_session_prompt_starts_once_directly_after_mail_and_not_on_repeat_release() {
    struct ScriptedAcpFrameWriter<F> {
        frame: Vec<u8>,
        on_request: F,
    }

    impl<F: FnMut(&Value)> std::io::Write for ScriptedAcpFrameWriter<F> {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.frame.extend_from_slice(buf);
            while let Some(newline) = self.frame.iter().position(|byte| *byte == b'\n') {
                let line: Vec<u8> = self.frame.drain(..=newline).collect();
                let line = std::str::from_utf8(&line).expect("ACP JSON-RPC line must be UTF-8");
                if !line.trim().is_empty() {
                    let request: Value =
                        serde_json::from_str(line).expect("ACP frame must be valid JSON");
                    (self.on_request)(&request);
                }
            }
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    let drive_one_acp_session_prompt =
        |state: &AppState,
         session_id: &str,
         expected_external_session_id: &str,
         handle: &AcpRuntimeHandle,
         runtime_state: &Arc<Mutex<AcpRuntimeState>>,
         pending: &AcpPendingRequestMap,
         command: AcpPromptCommand,
         accepted_frames: &mut Vec<Value>| {
            let token = RuntimeToken::Acp(handle.runtime_id.clone());
            let reply_done = crate::acp::register_acp_prompt_reply_done(&handle.turn_lifecycle);
            let state_for_reply = state.clone();
            let session_for_reply = session_id.to_owned();
            let token_for_reply = token.clone();
            let pending_for_reply = pending.clone();
            let runtime_for_reply = runtime_state.clone();
            let input_tx_for_reply = handle.input_tx.clone();
            handle_acp_prompt_command(
                &mut ScriptedAcpFrameWriter {
                    frame: Vec::new(),
                    on_request: |request: &Value| {
                        assert_eq!(request["method"], "session/prompt");
                        assert_eq!(
                            request["params"]["sessionId"].as_str(),
                            Some(expected_external_session_id),
                            "session/prompt frame must address the exact expected ACP conversation"
                        );
                        accepted_frames.push(request.clone());
                        let response = json!({
                            "jsonrpc": "2.0",
                            "id": request["id"],
                            "result": { "stopReason": "end_turn" }
                        });
                        handle_acp_message(
                            &response,
                            &state_for_reply,
                            &session_for_reply,
                            &token_for_reply,
                            &pending_for_reply,
                            &runtime_for_reply,
                            &input_tx_for_reply,
                            &mut AcpTurnState::default(),
                            &mut SessionRecorder::new(
                                state_for_reply.clone(),
                                session_for_reply.clone(),
                            ),
                            AcpAgent::Cursor,
                        )
                        .expect("scripted ACP session/prompt end_turn reply should succeed");
                    },
                },
                pending,
                state,
                session_id,
                runtime_state,
                &handle.turn_lifecycle,
                &token,
                None,
                AcpAgent::Cursor,
                command,
            )
            .expect("handle_acp_prompt_command should write and accept session/prompt");
            let _ = phase_sync::receive(reply_done.finished(), "ACP reply thread finishes");
        };

    // Case A: Direct ACP `session/prompt` acceptance + single turn start at first
    // eligible boundary, and zero duplicates on repeated release.
    {
        let temp = TestTempRoot::create("acp-wire-direct");
        let project_root = temp.path().join("repo");
        fs::create_dir_all(&project_root).expect("create project root");
        materialize_wait_fixture_git_repo(&project_root);
        let run_id = "test-acp-wire-direct";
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

        let (runtime, prompts) = test_acp_runtime_handle(AcpAgent::Cursor, "acp-wire-direct");
        let runtime_state = Arc::new(Mutex::new(AcpRuntimeState {
            current_session_id: Some("acp-wire-direct-conv".to_owned()),
            ..Default::default()
        }));
        let pending: AcpPendingRequestMap = Arc::new(Mutex::new(HashMap::new()));
        {
            let mut inner = boot.state.inner.lock().unwrap();
            let index = inner.find_session_index(&target).unwrap();
            let record = inner.session_mut_by_index(index).unwrap();
            record.runtime = SessionRuntime::Acp(runtime.clone());
            record.session.status = SessionStatus::Active;
            boot.state.commit_locked(&mut inner).unwrap();
        }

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
        let response = boot
            .state
            .create_test_run_wait_with(
                &target,
                serde_json::from_value(json!({ "runIds": [run_id], "mode": "all" })).unwrap(),
                &|| {},
            )
            .expect("register wait");
        assert!(response.resume_prompt_queued);
        assert!(!response.resume_dispatch_requested);
        phase_sync::receive(&wait_released, "native wait durability fence settles");
        assert!(
            prompts.try_recv().is_err(),
            "settled wait must remain queued until the active turn completes"
        );
        let wait_prompt_id = {
            let inner = boot.state.inner.lock().unwrap();
            let record = &inner.sessions[inner.find_session_index(&target).unwrap()];
            assert_eq!(record.queued_prompts.len(), 1);
            assert!(
                record
                    .queued_prompt_durability_holds
                    .get(&record.queued_prompts[0].pending_prompt.id)
                    .is_some_and(|hold| hold.acknowledged)
            );
            record.queued_prompts[0].pending_prompt.id.clone()
        };

        boot.state
            .finish_turn_ok_if_runtime_matches(
                &target,
                &RuntimeToken::Acp(runtime.runtime_id.clone()),
            )
            .expect("initial active turn finishes");

        let AcpRuntimeCommand::Prompt(wait_cmd) = phase_sync::receive(
            &prompts,
            "production drain dispatches wait prompt to ACP runtime",
        ) else {
            panic!("expected wait prompt command");
        };
        let mut accepted_frames = Vec::new();
        drive_one_acp_session_prompt(
            &boot.state,
            &target,
            "acp-wire-direct-conv",
            &runtime,
            &runtime_state,
            &pending,
            wait_cmd,
            &mut accepted_frames,
        );

        assert_eq!(accepted_frames.len(), 1);
        let frame_text = accepted_frames[0]["params"]["prompt"][0]["text"]
            .as_str()
            .expect("session/prompt text");
        assert!(frame_text.contains(&response.wait_id));
        assert!(frame_text.contains(run_id));
        {
            let inner = boot.state.inner.lock().unwrap();
            let record = &inner.sessions[inner.find_session_index(&target).unwrap()];
            let delivery = record
                .prompt_deliveries
                .get(&wait_prompt_id)
                .expect("wait prompt delivery receipt exists");
            assert_eq!(delivery.disposition, PromptDeliveryDisposition::Accepted);
            assert!(delivery.turn_generation.is_some());
            assert_eq!(
                delivery.message_id.as_deref(),
                Some(wait_prompt_id.as_str())
            );
        }
        let snapshot = boot.state.snapshot();
        let wait_view = snapshot.session_waits[&target]
            .iter()
            .find(|view| view.wait_id == response.wait_id)
            .expect("session wait view exists");
        assert_eq!(
            wait_view.delivery,
            crate::session_waits::SessionWaitDeliveryState::Started
        );

        // Repeated release / refresh must never start a duplicate session/prompt.
        boot.state.refresh_test_run_waits();
        boot.state
            .resume_ready_named_root_continuations_after_boot();
        assert!(
            prompts.try_recv().is_err(),
            "repeated release must not emit a duplicate session/prompt"
        );
        boot.state.shutdown_persist_blocking();
    }

    // Case B: Permitted intervening mailbox turn accepted via real ACP
    // `session/prompt`, whose real `end_turn` completion automatically drains
    // and starts the exact settled wait via real ACP `session/prompt` once,
    // with zero duplicates on repeated release.
    {
        let temp = TestTempRoot::create("acp-wire-after-mail");
        let project_root = temp.path().join("repo");
        fs::create_dir_all(&project_root).expect("create project root");
        materialize_wait_fixture_git_repo(&project_root);
        let run_id = "test-acp-wire-mail";
        write_settled_run(&project_root, run_id);

        let boot = boot_before_listen(temp.path());
        boot.state
            .run_post_listen_boot()
            .expect("post-listen boot completes");
        let project_id = create_test_project(&boot.state, &project_root, "Waits");
        let target =
            create_test_project_session(&boot.state, Agent::Cursor, &project_id, &project_root);
        let sender =
            create_test_project_session(&boot.state, Agent::Cursor, &project_id, &project_root);
        boot.state
            .refresh_test_runs_with(&|_, _| false, &|inner, event| {
                boot.state.publish_delta_locked(inner, event.clone())
            });

        let (runtime, prompts) = test_acp_runtime_handle(AcpAgent::Cursor, "acp-wire-mail");
        let runtime_state = Arc::new(Mutex::new(AcpRuntimeState {
            current_session_id: Some("acp-wire-mail-conv".to_owned()),
            ..Default::default()
        }));
        let pending: AcpPendingRequestMap = Arc::new(Mutex::new(HashMap::new()));
        {
            let mut inner = boot.state.inner.lock().unwrap();
            let index = inner.find_session_index(&target).unwrap();
            let record = inner.session_mut_by_index(index).unwrap();
            record.runtime = SessionRuntime::Acp(runtime.clone());
            record.session.status = SessionStatus::Active;
            boot.state.commit_locked(&mut inner).unwrap();
        }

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
        let response = boot
            .state
            .create_test_run_wait_with(
                &target,
                serde_json::from_value(json!({ "runIds": [run_id], "mode": "all" })).unwrap(),
                &|| {},
            )
            .expect("register wait");
        assert!(response.resume_prompt_queued);
        phase_sync::receive(&wait_released, "native wait durability fence settles");
        let wait_prompt_id = {
            let inner = boot.state.inner.lock().unwrap();
            let record = &inner.sessions[inner.find_session_index(&target).unwrap()];
            assert_eq!(record.queued_prompts.len(), 1);
            record.queued_prompts[0].pending_prompt.id.clone()
        };

        let appended = boot
            .state
            .mailbox_store
            .append(&MailboxAppendInput {
                sender_session_id: sender.clone(),
                sender_name: "Sender".to_owned(),
                target_session_id: target.clone(),
                target_name: "Target".to_owned(),
                body: "Permitted intervening mailbox message".to_owned(),
                idempotency_key: "acp-wire-intervening-mail-1".to_owned(),
                topic: Some("Intervening".to_owned()),
                state_stamp: None,
            })
            .expect("append mailbox message");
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
                        topic: Some("Intervening".to_owned()),
                        typed_test_request: false,
                    }],
                    MailboxWakeupRecovery::NeverWoken,
                )
                .expect("queue intervening mailbox wake")
        );

        // Finish the initial active turn -> real drain sends intervening mailbox turn.
        boot.state
            .finish_turn_ok_if_runtime_matches(
                &target,
                &RuntimeToken::Acp(runtime.runtime_id.clone()),
            )
            .expect("initial active turn finishes");

        let AcpRuntimeCommand::Prompt(mail_cmd) =
            phase_sync::receive(&prompts, "intervening mailbox turn runs first")
        else {
            panic!("expected mailbox prompt");
        };
        let mut accepted_frames = Vec::new();
        // Real ACP `session/prompt` + `end_turn` reply finishes the mailbox turn
        // and AUTOMATICALLY triggers TermAl's post-turn drain for the wait!
        drive_one_acp_session_prompt(
            &boot.state,
            &target,
            "acp-wire-mail-conv",
            &runtime,
            &runtime_state,
            &pending,
            mail_cmd,
            &mut accepted_frames,
        );
        assert_eq!(accepted_frames.len(), 1);
        assert!(
            accepted_frames[0]["params"]["prompt"][0]["text"]
                .as_str()
                .unwrap()
                .contains(&appended.mailbox_id)
        );

        let AcpRuntimeCommand::Prompt(wait_cmd) = phase_sync::receive(
            &prompts,
            "real ACP mailbox end_turn completion automatically starts wait resume",
        ) else {
            panic!("expected wait prompt second");
        };
        drive_one_acp_session_prompt(
            &boot.state,
            &target,
            "acp-wire-mail-conv",
            &runtime,
            &runtime_state,
            &pending,
            wait_cmd,
            &mut accepted_frames,
        );

        assert_eq!(accepted_frames.len(), 2);
        let wait_text = accepted_frames[1]["params"]["prompt"][0]["text"]
            .as_str()
            .expect("wait session/prompt text");
        assert!(wait_text.contains(&response.wait_id));
        assert!(wait_text.contains(run_id));
        {
            let inner = boot.state.inner.lock().unwrap();
            let record = &inner.sessions[inner.find_session_index(&target).unwrap()];
            let delivery = record
                .prompt_deliveries
                .get(&wait_prompt_id)
                .expect("wait prompt delivery receipt exists");
            assert_eq!(delivery.disposition, PromptDeliveryDisposition::Accepted);
            assert!(delivery.turn_generation.is_some());
            assert_eq!(
                delivery.message_id.as_deref(),
                Some(wait_prompt_id.as_str())
            );
        }
        let snapshot = boot.state.snapshot();
        let wait_view = snapshot.session_waits[&target]
            .iter()
            .find(|view| view.wait_id == response.wait_id)
            .expect("session wait view exists");
        assert_eq!(
            wait_view.delivery,
            crate::session_waits::SessionWaitDeliveryState::Started
        );

        boot.state.refresh_test_run_waits();
        boot.state
            .resume_ready_named_root_continuations_after_boot();
        assert!(
            prompts.try_recv().is_err(),
            "repeated release after mailbox->wait must not emit a duplicate session/prompt"
        );
        boot.state.shutdown_persist_blocking();
    }

    // Case C: Idle session with a dormant leading mailbox wake -> settled wait
    // records `WaitResumeDispatchTarget`, its durability ACK automatically
    // starts the leading mailbox turn via `BehindPredecessor` without any
    // unrelated wake, real ACP `session/prompt` + `end_turn` drains the wait
    // once with exact `params.sessionId`, `Accepted`, `Started`, and zero
    // duplicates on repeated release.
    {
        let temp = TestTempRoot::create("acp-wire-idle-dormant-mail");
        let project_root = temp.path().join("repo");
        fs::create_dir_all(&project_root).expect("create project root");
        materialize_wait_fixture_git_repo(&project_root);
        let run_id = "test-acp-wire-idle-mail";
        write_settled_run(&project_root, run_id);

        let boot = boot_before_listen(temp.path());
        boot.state
            .run_post_listen_boot()
            .expect("post-listen boot completes");
        let project_id = create_test_project(&boot.state, &project_root, "Waits");
        let target =
            create_test_project_session(&boot.state, Agent::Cursor, &project_id, &project_root);
        let sender =
            create_test_project_session(&boot.state, Agent::Cursor, &project_id, &project_root);
        boot.state
            .refresh_test_runs_with(&|_, _| false, &|inner, event| {
                boot.state.publish_delta_locked(inner, event.clone())
            });

        let (runtime, prompts) = test_acp_runtime_handle(AcpAgent::Cursor, "acp-wire-idle-mail");
        let runtime_state = Arc::new(Mutex::new(AcpRuntimeState {
            current_session_id: Some("acp-wire-idle-mail-conv".to_owned()),
            ..Default::default()
        }));
        let pending: AcpPendingRequestMap = Arc::new(Mutex::new(HashMap::new()));
        let appended = boot
            .state
            .mailbox_store
            .append(&MailboxAppendInput {
                sender_session_id: sender.clone(),
                sender_name: "Sender".to_owned(),
                target_session_id: target.clone(),
                target_name: "Target".to_owned(),
                body: "Dormant leading mailbox wake".to_owned(),
                idempotency_key: "acp-wire-dormant-mail-1".to_owned(),
                topic: Some("Dormant".to_owned()),
                state_stamp: None,
            })
            .expect("append mailbox message");
        {
            let mut inner = boot.state.inner.lock().unwrap();
            let index = inner.find_session_index(&target).unwrap();
            let record = inner.session_mut_by_index(index).unwrap();
            record.runtime = SessionRuntime::Acp(runtime.clone());
            record.session.status = SessionStatus::Idle;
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
                        topic: Some("Dormant".to_owned()),
                        typed_test_request: false,
                    }],
                    MailboxWakeupRecovery::NeverWoken,
                )
                .expect("queue dormant mailbox wake")
        );
        assert!(prompts.try_recv().is_err(), "dormant mailbox starts idle");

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
        let response = boot
            .state
            .create_test_run_wait_with(
                &target,
                serde_json::from_value(json!({ "runIds": [run_id], "mode": "all" })).unwrap(),
                &|| {},
            )
            .expect("register wait behind dormant mailbox wake");
        assert!(response.resume_prompt_queued);
        assert!(response.resume_dispatch_requested);

        let AcpRuntimeCommand::Prompt(mail_cmd) = phase_sync::receive(
            &prompts,
            "BehindPredecessor ACK automatically starts dormant leading mailbox turn",
        ) else {
            panic!("expected leading mailbox turn first");
        };
        let wait_prompt_id = {
            let inner = boot.state.inner.lock().unwrap();
            let record = &inner.sessions[inner.find_session_index(&target).unwrap()];
            assert_eq!(record.queued_prompts.len(), 1);
            record.queued_prompts[0].pending_prompt.id.clone()
        };

        let mut accepted_frames = Vec::new();
        drive_one_acp_session_prompt(
            &boot.state,
            &target,
            "acp-wire-idle-mail-conv",
            &runtime,
            &runtime_state,
            &pending,
            mail_cmd,
            &mut accepted_frames,
        );
        assert_eq!(accepted_frames.len(), 1);
        assert!(
            accepted_frames[0]["params"]["prompt"][0]["text"]
                .as_str()
                .unwrap()
                .contains(&appended.mailbox_id)
        );

        let AcpRuntimeCommand::Prompt(wait_cmd) = phase_sync::receive(
            &prompts,
            "mailbox ACP end_turn automatically drains settled wait resume",
        ) else {
            panic!("expected settled wait prompt second");
        };
        drive_one_acp_session_prompt(
            &boot.state,
            &target,
            "acp-wire-idle-mail-conv",
            &runtime,
            &runtime_state,
            &pending,
            wait_cmd,
            &mut accepted_frames,
        );

        assert_eq!(accepted_frames.len(), 2);
        let wait_text = accepted_frames[1]["params"]["prompt"][0]["text"]
            .as_str()
            .expect("wait session/prompt text");
        assert!(wait_text.contains(&response.wait_id));
        assert!(wait_text.contains(run_id));
        {
            let inner = boot.state.inner.lock().unwrap();
            let record = &inner.sessions[inner.find_session_index(&target).unwrap()];
            let delivery = record
                .prompt_deliveries
                .get(&wait_prompt_id)
                .expect("wait prompt delivery receipt exists");
            assert_eq!(delivery.disposition, PromptDeliveryDisposition::Accepted);
            assert!(delivery.turn_generation.is_some());
            assert_eq!(
                delivery.message_id.as_deref(),
                Some(wait_prompt_id.as_str())
            );
        }
        let snapshot = boot.state.snapshot();
        let wait_view = snapshot.session_waits[&target]
            .iter()
            .find(|view| view.wait_id == response.wait_id)
            .expect("session wait view exists");
        assert_eq!(
            wait_view.delivery,
            crate::session_waits::SessionWaitDeliveryState::Started
        );

        boot.state.refresh_test_run_waits();
        boot.state
            .resume_ready_named_root_continuations_after_boot();
        assert!(
            prompts.try_recv().is_err(),
            "repeated release after idle dormant-mail BehindPredecessor path must not duplicate session/prompt"
        );
        boot.state.shutdown_persist_blocking();
    }
}

#[test]
fn cold_boot_orphan_pass_rebinds_once_when_leading_mailbox_changes_before_reset() {
    let temp = TestTempRoot::create("cold-boot-orphan-rebind");
    let boot = boot_before_listen(temp.path());
    boot.state
        .run_post_listen_boot()
        .expect("post-listen boot completes");
    let session_id = create_cursor_session(&boot.state, "cold-boot-orphan-rebind");
    let (runtime, prompts) = test_acp_runtime_handle(AcpAgent::Cursor, "cold-boot-orphan-rebind");
    boot.state
        .install_test_acp_runtime_override(AcpAgent::Cursor, runtime);

    let (mail_id, wait_id) = {
        let mut inner = boot.state.inner.lock().unwrap();
        let index = inner.find_session_index(&session_id).unwrap();
        let mail_id = inner.next_message_id();
        let wait_id = inner.next_message_id();
        let record = inner.session_mut_by_index(index).unwrap();
        record.runtime = SessionRuntime::None;
        record.session.status = SessionStatus::Idle;
        queue_prompt_on_record_with_source(
            record,
            PendingPrompt {
                engram_interrupted: false,
                is_engram_retained: false,
                attachments: Vec::new(),
                id: mail_id.clone(),
                timestamp: stamp_now(),
                text: "Cold-boot leading mailbox wake".to_owned(),
                expanded_text: None,
                source: None,
            },
            Vec::new(),
            QueuedPromptSource::Mailbox,
        );
        queue_orchestrator_prompt_on_record(
            record,
            PendingPrompt {
                engram_interrupted: false,
                is_engram_retained: false,
                attachments: Vec::new(),
                id: wait_id.clone(),
                timestamp: stamp_now(),
                text: "Cold-boot settled wait behind mail".to_owned(),
                expanded_text: None,
                source: None,
            },
            Vec::new(),
        );
        boot.state.commit_locked(&mut inner).unwrap();
        (mail_id, wait_id)
    };

    struct HookGuard;
    impl Drop for HookGuard {
        fn drop(&mut self) {
            crate::turn::TEST_BEFORE_ORDINARY_RUNTIME_RESET.with(|slot| *slot.borrow_mut() = None);
        }
    }
    let _guard = HookGuard;
    let state_for_hook = boot.state.clone();
    let session_for_hook = session_id.clone();
    let mail_for_hook = mail_id.clone();
    crate::turn::TEST_BEFORE_ORDINARY_RUNTIME_RESET.with(|slot| {
        *slot.borrow_mut() = Some(Arc::new(move || {
            state_for_hook
                .cancel_queued_prompt(&session_for_hook, &mail_for_hook)
                .expect("cancel leading mailbox wake before reset preparation");
        }));
    });

    boot.state.dispatch_orphaned_workflow_prompts();

    let AcpRuntimeCommand::Prompt(wait_turn) = phase_sync::receive(
        &prompts,
        "cold-boot orphan pass must rebind once to reachable wait after leading mail cancellation",
    ) else {
        panic!("expected settled wait prompt");
    };
    assert!(
        wait_turn
            .prompt
            .contains("Cold-boot settled wait behind mail")
    );
    let inner = boot.state.inner.lock().unwrap();
    let record = &inner.sessions[inner.find_session_index(&session_id).unwrap()];
    assert!(
        record
            .queued_prompts
            .iter()
            .all(|q| q.pending_prompt.id != wait_id)
    );
}

#[test]
fn out_of_order_same_batch_wait_ack_activates_surviving_wait_when_earlier_wait_is_cancelled() {
    // Part A: Attached runtime, same-batch delegation waits behind dormant mail.
    {
        let temp = TestTempRoot::create("same-batch-ooo-ack");
        let boot = boot_before_listen(temp.path());
        boot.state
            .run_post_listen_boot()
            .expect("post-listen boot completes");
        let target = create_cursor_session(&boot.state, "same-batch-ooo-target");
        let sender = create_cursor_session(&boot.state, "same-batch-ooo-sender");

        let (runtime, prompts) = test_acp_runtime_handle(AcpAgent::Cursor, "same-batch-ooo-ack");
        let appended = boot
            .state
            .mailbox_store
            .append(&MailboxAppendInput {
                sender_session_id: sender.clone(),
                sender_name: "Sender".to_owned(),
                target_session_id: target.clone(),
                target_name: "Target".to_owned(),
                body: "Dormant mail ahead of same-batch waits".to_owned(),
                idempotency_key: "ooo-batch-mail-1".to_owned(),
                topic: Some("Batch".to_owned()),
                state_stamp: None,
            })
            .expect("append mailbox message");
        {
            let mut inner = boot.state.inner.lock().unwrap();
            let index = inner.find_session_index(&target).unwrap();
            let record = inner.session_mut_by_index(index).unwrap();
            record.runtime = SessionRuntime::Acp(runtime);
            record.session.status = SessionStatus::Idle;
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
                        topic: Some("Batch".to_owned()),
                        typed_test_request: false,
                    }],
                    MailboxWakeupRecovery::NeverWoken,
                )
                .expect("queue dormant mailbox wake")
        );

        let (wait_a_prompt_id, wait_b_prompt_id, nonce_b) = {
            let mut inner = boot.state.inner.lock().unwrap();
            inner.delegation_waits.push(
                crate::tests::session_stop_idle_wait::seeded_delegation_wait("wait-ooo-a", &target),
            );
            inner.delegation_waits.push(
                crate::tests::session_stop_idle_wait::seeded_delegation_wait("wait-ooo-b", &target),
            );
            let refresh = crate::delegations::refresh_delegation_waits_locked(&mut inner);
            assert_eq!(refresh.dispatch_parents.len(), 2);
            boot.state.commit_locked(&mut inner).unwrap();
            let wait_a_id = refresh.dispatch_parents[0].1.clone();
            let wait_b_id = refresh.dispatch_parents[1].1.clone();
            let record = &inner.sessions[inner.find_session_index(&target).unwrap()];
            let nonce_b = record
                .queued_prompt_durability_holds
                .get(&wait_b_id)
                .expect("wait B durability hold")
                .nonce
                .clone();
            assert!(inner.wait_behind_predecessor_wakes.contains_key(&wait_a_id));
            assert!(inner.wait_behind_predecessor_wakes.contains_key(&wait_b_id));
            (wait_a_id, wait_b_id, nonce_b)
        };

        // Settle wait B's durability ACK FIRST while wait A is still ahead of it.
        boot.state
            .settle_queued_prompt_durability(&target, &wait_b_prompt_id, &nonce_b, Ok(()));
        assert!(
            prompts.try_recv().is_err(),
            "wait B settling behind wait A must not bypass wait A"
        );
        {
            let inner = boot.state.inner.lock().unwrap();
            assert!(
                inner
                    .wait_behind_predecessor_wakes
                    .contains_key(&wait_b_prompt_id),
                "wait B's parked target must be retained while same-batch predecessor wait A is still live"
            );
        }

        boot.state
            .cancel_queued_prompt(&target, &wait_a_prompt_id)
            .expect("cancel wait A");

        let AcpRuntimeCommand::Prompt(mail_turn) = phase_sync::receive(
            &prompts,
            "cancelling wait A must release parked same-batch wait B to wake dormant mail",
        ) else {
            panic!("expected dormant mailbox turn first");
        };
        assert!(mail_turn.prompt.contains(&appended.mailbox_id));

        finish_active_session_turn(&boot.state, &target);
        let AcpRuntimeCommand::Prompt(wait_b_turn) =
            phase_sync::receive(&prompts, "surviving wait B delivers after mailbox turn")
        else {
            panic!("expected wait B turn second");
        };
        assert!(wait_b_turn.prompt.contains("wait-ooo-b"));
        finish_active_session_turn(&boot.state, &target);
        assert!(prompts.try_recv().is_err());
        boot.state.shutdown_persist_blocking();
    }

    // Part B: Cold boot (`SessionRuntime::None` + `during_boot_recovery = true`)
    // queues waits A and B; B's ACK arrives first while A stays held, orphan
    // pass returns on held A, then cancelling A releases B's parked target once.
    {
        let temp = TestTempRoot::create("cold-boot-ooo-ack");
        let boot = boot_before_listen(temp.path());
        boot.state
            .run_post_listen_boot()
            .expect("post-listen boot completes");
        let target = create_cursor_session(&boot.state, "cold-boot-ooo-target");
        let (runtime, prompts) = test_acp_runtime_handle(AcpAgent::Cursor, "cold-boot-ooo-ack");
        boot.state
            .install_test_acp_runtime_override(AcpAgent::Cursor, runtime);

        let (wait_a_prompt_id, wait_b_prompt_id, nonce_b) = {
            let mut inner = boot.state.inner.lock().unwrap();
            let index = inner.find_session_index(&target).unwrap();
            inner.sessions[index].runtime = SessionRuntime::None;
            inner.sessions[index].session.status = SessionStatus::Idle;
            let mut rows = Vec::new();
            let mut same_batch = crate::delegations::WaitRefreshBatchState::new();
            let wait_a = crate::tests::session_stop_idle_wait::seeded_delegation_wait(
                "cold-boot-ooo-a",
                &target,
            );
            let wait_b = crate::tests::session_stop_idle_wait::seeded_delegation_wait(
                "cold-boot-ooo-b",
                &target,
            );
            let _ = crate::delegations::queue_native_wait_resume_in_batch_locked(
                &mut inner,
                &target,
                "Cold boot wait A".to_owned(),
                crate::prompt_queue::wait_delivery::Source::Delegation(&wait_a),
                &mut rows,
                &mut same_batch,
                true,
            );
            let _ = crate::delegations::queue_native_wait_resume_in_batch_locked(
                &mut inner,
                &target,
                "Cold boot wait B".to_owned(),
                crate::prompt_queue::wait_delivery::Source::Delegation(&wait_b),
                &mut rows,
                &mut same_batch,
                true,
            );
            same_batch.finish(&mut inner);
            boot.state.commit_locked(&mut inner).unwrap();
            let wait_a_id = rows[0].1.clone();
            let wait_b_id = rows[1].1.clone();
            let record = &inner.sessions[inner.find_session_index(&target).unwrap()];
            let nonce_b = record
                .queued_prompt_durability_holds
                .get(&wait_b_id)
                .expect("wait B durability hold")
                .nonce
                .clone();
            assert!(
                inner.wait_behind_predecessor_wakes.contains_key(&wait_b_id),
                "cold-boot sibling wait B must retain a parked fallback target"
            );
            (wait_a_id, wait_b_id, nonce_b)
        };

        // B's row ACK settles first; orphan pass reaches held A and returns.
        boot.state
            .settle_queued_prompt_durability(&target, &wait_b_prompt_id, &nonce_b, Ok(()));
        boot.state.dispatch_orphaned_workflow_prompts();
        assert!(prompts.try_recv().is_err());

        // Cancel held A -> parked B releases and delivers once!
        boot.state
            .cancel_queued_prompt(&target, &wait_a_prompt_id)
            .expect("cancel cold-boot wait A");
        let AcpRuntimeCommand::Prompt(wait_b_turn) = phase_sync::receive(
            &prompts,
            "cancelling cold-boot wait A must release parked sibling wait B",
        ) else {
            panic!("expected wait B turn");
        };
        assert!(wait_b_turn.prompt.contains("Cold boot wait B"));
        finish_active_session_turn(&boot.state, &target);
        assert!(prompts.try_recv().is_err());
        boot.state.shutdown_persist_blocking();
    }
}

#[test]
fn boot_deferred_human_send_preserves_confirmed_carrier_for_explicit_wake_native_wait() {
    let temp = TestTempRoot::create("boot-human-send-explicit-wake");
    let boot = boot_before_listen(temp.path());
    boot.state
        .load_delegation_inventory_observed(|_| {})
        .expect("load inventory");
    let session_id = create_cursor_session(&boot.state, "boot-human-send-explicit-wake");
    let (runtime, prompts) =
        test_acp_runtime_handle(AcpAgent::Cursor, "boot-human-send-explicit-wake");

    let (wait_prompt_id, revoked_human_id) = {
        let mut inner = boot.state.inner.lock().unwrap();
        inner.boot_queue_predecessors_ready = false;
        let wait = crate::tests::session_stop_idle_wait::seeded_delegation_wait(
            "revoked-carrier-wait",
            &session_id,
        );
        let index = inner.find_session_index(&session_id).unwrap();
        let wait_prompt_id = crate::prompt_queue::wait_delivery::queue(
            &mut inner,
            index,
            crate::prompt_queue::wait_delivery::Source::Delegation(&wait),
            "Pending native wait requiring explicit wake".to_owned(),
        )
        .expect("queue pending native wait");
        let revoked_human_id = inner.next_message_id();
        let record = inner.session_mut_by_index(index).unwrap();
        record.runtime = SessionRuntime::Acp(runtime);
        record.session.status = SessionStatus::Idle;
        record.orchestrator_auto_dispatch_blocked = false;
        queue_prompt_on_record_with_source(
            record,
            PendingPrompt {
                engram_interrupted: false,
                is_engram_retained: false,
                attachments: Vec::new(),
                id: revoked_human_id.clone(),
                timestamp: stamp_now(),
                text: "Original Human carrier to be revoked".to_owned(),
                expanded_text: None,
                source: None,
            },
            Vec::new(),
            QueuedPromptSource::Human,
        );
        let mut owner = QueuedTurnOwner::capture(record).expect("capture held wait head");
        owner.required_carriers.insert(
            revoked_human_id.clone(),
            receipted_prompt_intent(record.queued_prompts.back().unwrap()),
        );
        assert!(
            crate::prompt_queue::wait_delivery::activate_held_head(record, &owner),
            "attach initial confirmed Human carrier to held native wait"
        );
        boot.state.commit_locked(&mut inner).unwrap();
        (wait_prompt_id, revoked_human_id)
    };
    // Cancel the only Human carrier through the real cancellation path ->
    // production `revoke_last_wait_carrier` sets `requires_explicit_wake = true`!
    boot.state
        .cancel_queued_prompt(&session_id, &revoked_human_id)
        .expect("cancel initial carrier to mark wait requires_explicit_wake");
    {
        let mut inner = boot.state.inner.lock().unwrap();
        let index = inner.find_session_index(&session_id).unwrap();
        let record = inner.session_mut_by_index(index).unwrap();
        record
            .queued_prompt_durability_holds
            .get_mut(&wait_prompt_id)
            .unwrap()
            .acknowledged = true;
        let mut delivery = record
            .prompt_deliveries
            .get(&wait_prompt_id)
            .unwrap()
            .clone();
        delivery.wait_resume.as_mut().unwrap().awaiting_row = false;
        record
            .prompt_deliveries
            .insert_mut(wait_prompt_id.clone(), delivery);
        boot.state.commit_locked(&mut inner).unwrap();
    }

    // Confirm a new Human Send before boot readiness -> deferred for boot replay.
    let result = boot
        .state
        .dispatch_human_turn(
            &session_id,
            SendMessageRequest {
                text: "Confirming Human Send for revoked-carrier wait".to_owned(),
                expanded_text: None,
                attachments: Vec::new(),
                source_session_id: None,
                source_mailbox: None,
            },
        )
        .expect("HumanSend accepted before boot readiness");
    assert!(matches!(result, DispatchTurnResult::Queued));
    assert!(prompts.try_recv().is_err());

    // Release boot readiness -> boot replay reconstructs the confirmed Human
    // carrier in `required_carriers`, passes the write-ahead gate, and starts
    // the pending native wait followed by the Human Send!
    let deferred = boot
        .state
        .release_boot_queue_predecessors_and_wake_continuations();
    boot.state
        .dispatch_boot_deferred_ordinary_wakes(deferred, &HashSet::new());

    let AcpRuntimeCommand::Prompt(wait_turn) = phase_sync::receive(
        &prompts,
        "confirmed pre-boot HumanSend must unlock explicit-wake native wait on boot replay",
    ) else {
        panic!("expected native wait prompt first");
    };
    assert!(
        wait_turn
            .prompt
            .contains("Pending native wait requiring explicit wake")
    );
    finish_active_session_turn(&boot.state, &session_id);

    let AcpRuntimeCommand::Prompt(human_turn) =
        phase_sync::receive(&prompts, "confirming HumanSend runs second")
    else {
        panic!("expected HumanSend prompt second");
    };
    assert!(
        human_turn
            .prompt
            .contains("Confirming Human Send for revoked-carrier wait")
    );
    finish_active_session_turn(&boot.state, &session_id);
    {
        let inner = boot.state.inner.lock().unwrap();
        let record = &inner.sessions[inner.find_session_index(&session_id).unwrap()];
        assert!(record.queued_prompts.is_empty());
        assert_eq!(
            record
                .prompt_deliveries
                .get(&wait_prompt_id)
                .map(|d| d.disposition),
            Some(PromptDeliveryDisposition::Accepted)
        );
    }
    boot.state.shutdown_persist_blocking();
}

#[test]
fn cancelled_boot_deferred_human_send_cannot_release_older_paused_human_head() {
    let temp = TestTempRoot::create("cancelled-h1-paused-h0");
    let boot = boot_before_listen(temp.path());
    boot.state
        .load_delegation_inventory_observed(|_| {})
        .expect("load inventory");
    let session_id = create_cursor_session(&boot.state, "cancelled-h1-paused-h0");
    let (runtime, prompts) = test_acp_runtime_handle(AcpAgent::Cursor, "cancelled-h1-paused-h0");

    let (mail_id, h0_id) = {
        let mut inner = boot.state.inner.lock().unwrap();
        inner.boot_queue_predecessors_ready = false;
        let mail_id = inner.next_message_id();
        let h0_id = inner.next_message_id();
        let index = inner.find_session_index(&session_id).unwrap();
        let record = inner.session_mut_by_index(index).unwrap();
        record.runtime = SessionRuntime::Acp(runtime);
        record.session.status = SessionStatus::Idle;
        record.orchestrator_auto_dispatch_blocked = true;
        queue_prompt_on_record_with_source(
            record,
            PendingPrompt {
                engram_interrupted: false,
                is_engram_retained: false,
                attachments: Vec::new(),
                id: mail_id.clone(),
                timestamp: stamp_now(),
                text: "Paused leading mailbox M".to_owned(),
                expanded_text: None,
                source: None,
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
                id: h0_id.clone(),
                timestamp: stamp_now(),
                text: "Older paused Human H0".to_owned(),
                expanded_text: None,
                source: None,
            },
            Vec::new(),
            QueuedPromptSource::Human,
        );
        boot.state.commit_locked(&mut inner).unwrap();
        (mail_id, h0_id)
    };

    let result = boot
        .state
        .dispatch_human_turn(
            &session_id,
            SendMessageRequest {
                text: "Newer HumanSend H1".to_owned(),
                expanded_text: None,
                attachments: Vec::new(),
                source_session_id: None,
                source_mailbox: None,
            },
        )
        .expect("H1 accepted before boot readiness");
    assert!(matches!(result, DispatchTurnResult::Queued));

    let h1_id = {
        let inner = boot.state.inner.lock().unwrap();
        let record = &inner.sessions[inner.find_session_index(&session_id).unwrap()];
        assert_eq!(record.queued_prompts.len(), 3);
        record.queued_prompts[2].pending_prompt.id.clone()
    };

    // Cancel H1 AFTER replay's `still_current` check and BEFORE dedicated
    // runtime-reset owner validation (`TEST_HUMAN_BEFORE_RUNTIME_RESET`) so
    // `require_human_runtime_reset_owner` rejects before claiming any reset.
    struct HookGuard;
    impl Drop for HookGuard {
        fn drop(&mut self) {
            crate::prompt_queue::TEST_HUMAN_BEFORE_RUNTIME_RESET
                .with(|slot| *slot.borrow_mut() = None);
            crate::prompt_queue::TEST_HUMAN_BEFORE_PROMOTION.with(|slot| *slot.borrow_mut() = None);
        }
    }
    let _guard = HookGuard;
    let state_for_hook = boot.state.clone();
    let session_for_hook = session_id.clone();
    let h1_for_hook = h1_id.clone();
    crate::prompt_queue::TEST_HUMAN_BEFORE_RUNTIME_RESET.with(|slot| {
        *slot.borrow_mut() = Some(Box::new(move || {
            state_for_hook
                .cancel_queued_prompt(&session_for_hook, &h1_for_hook)
                .expect("cancel H1 before runtime-reset owner validation");
        }));
    });

    let deferred = boot
        .state
        .release_boot_queue_predecessors_and_wake_continuations();
    boot.state
        .dispatch_boot_deferred_ordinary_wakes(deferred, &HashSet::new());

    assert!(
        prompts.try_recv().is_err(),
        "cancelled H1 wake must never release older paused H0 or M"
    );
    {
        let inner = boot.state.inner.lock().unwrap();
        let record = &inner.sessions[inner.find_session_index(&session_id).unwrap()];
        assert!(record.orchestrator_auto_dispatch_blocked);
        assert_eq!(record.queued_prompts.len(), 2);
        assert_eq!(record.queued_prompts[0].pending_prompt.id, mail_id);
        assert_eq!(record.queued_prompts[1].pending_prompt.id, h0_id);
    }
    boot.state.shutdown_persist_blocking();
}

#[test]
fn carrier_bound_wake_rebinds_once_after_completed_dedicated_reset_but_rejects_operator_stop() {
    // Part A: A dedicated runtime reset advances `runtime_stop_generation`
    // without advancing `operator_stop_generation` while a mailbox ACK rewrites
    // leading mail M in place -> single bounded rebind succeeds and starts M.
    {
        let state = test_app_state();
        let session_id = create_cursor_session(&state, "reset-rebind-dedicated");
        let (runtime, prompts) =
            test_acp_runtime_handle(AcpAgent::Cursor, "reset-rebind-dedicated");
        let (mail_id, target) = {
            let mut inner = state.inner.lock().unwrap();
            let mail_id = inner.next_message_id();
            let wait_id = inner.next_message_id();
            let index = inner.find_session_index(&session_id).unwrap();
            let record = inner.session_mut_by_index(index).unwrap();
            record.runtime = SessionRuntime::Acp(runtime);
            record.session.status = SessionStatus::Idle;
            queue_prompt_on_record_with_source(
                record,
                PendingPrompt {
                    engram_interrupted: false,
                    is_engram_retained: false,
                    attachments: Vec::new(),
                    id: mail_id.clone(),
                    timestamp: stamp_now(),
                    text: "Original mailbox wake".to_owned(),
                    expanded_text: None,
                    source: None,
                },
                Vec::new(),
                QueuedPromptSource::Mailbox,
            );
            queue_orchestrator_prompt_on_record(
                record,
                PendingPrompt {
                    engram_interrupted: false,
                    is_engram_retained: false,
                    attachments: Vec::new(),
                    id: wait_id.clone(),
                    timestamp: stamp_now(),
                    text: "Settled wait behind mailbox".to_owned(),
                    expanded_text: None,
                    source: None,
                },
                Vec::new(),
            );
            let target = WaitResumeDispatchTarget {
                session_id: session_id.clone(),
                prompt_id: wait_id,
                required_intent: receipted_prompt_intent(record.queued_prompts.back().unwrap()),
                active_turn_generation: record.active_turn_generation,
                stop_generation: record.runtime_stop_generation,
                operator_stop_generation: record.operator_stop_generation,
                pause_epoch: record.auto_dispatch_pause_epoch,
                same_batch_predecessors: crate::delegations::WaitPredecessorList::default(),
                boot_recovery_leading_mailboxes: Arc::from([]),
                expected_runtime_config: None,
                awaiting_predecessor_reset_retirement: false,
            };
            (mail_id, target)
        };

        struct HookGuard;
        impl Drop for HookGuard {
            fn drop(&mut self) {
                crate::runtime::process_tree::TEST_AFTER_ORDINARY_RESET_RETRY
                    .with(|slot| *slot.borrow_mut() = None);
            }
        }
        let _guard = HookGuard;
        let state_for_hook = state.clone();
        let session_for_hook = session_id.clone();
        let mail_for_hook = mail_id.clone();
        crate::runtime::process_tree::TEST_AFTER_ORDINARY_RESET_RETRY.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move || {
                let mut inner = state_for_hook.inner.lock().unwrap();
                let index = inner.find_session_index(&session_for_hook).unwrap();
                let record = inner.session_mut_by_index(index).unwrap();
                record.runtime_stop_generation =
                    record.runtime_stop_generation.wrapping_add(1).max(1);
                let new_gen = record.runtime_stop_generation;
                let mail = record
                    .queued_prompts
                    .iter_mut()
                    .find(|q| q.pending_prompt.id == mail_for_hook)
                    .unwrap();
                mail.pending_prompt.text = "Rewritten mailbox wake after ACK".to_owned();
                Err(anyhow!(
                    crate::runtime::process_tree::OrdinaryQueueOwnerChanged::after_completed_reset(
                        "ordinary queue owner changed during runtime reset",
                        Some(new_gen),
                    )
                ))
            }));
        });

        let request = crate::turn::CarrierBoundWakeRequest::for_wait_resume(target);
        let started = state
            .dispatch_carrier_bound_wake_with_prompt(&session_id, &request)
            .expect("dedicated reset rebind should succeed")
            .expect("rewritten leading mailbox wake should start");
        let _ = deliver_turn_dispatch(&state, started.dispatch);
        let AcpRuntimeCommand::Prompt(turn) =
            phase_sync::receive(&prompts, "rewritten leading mailbox wake starts")
        else {
            panic!("expected mailbox prompt");
        };
        assert!(turn.prompt.contains("Rewritten mailbox wake after ACK"));
    }

    // Part B: An operator Stop advances `operator_stop_generation` too ->
    // recapture MUST still reject even when a reset stop generation is carried.
    {
        let state = test_app_state();
        let session_id = create_cursor_session(&state, "reset-rebind-operator-stop");
        let (runtime, prompts) =
            test_acp_runtime_handle(AcpAgent::Cursor, "reset-rebind-operator-stop");
        let (mail_id, target) = {
            let mut inner = state.inner.lock().unwrap();
            let mail_id = inner.next_message_id();
            let wait_id = inner.next_message_id();
            let index = inner.find_session_index(&session_id).unwrap();
            let record = inner.session_mut_by_index(index).unwrap();
            record.runtime = SessionRuntime::Acp(runtime);
            record.session.status = SessionStatus::Idle;
            queue_prompt_on_record_with_source(
                record,
                PendingPrompt {
                    engram_interrupted: false,
                    is_engram_retained: false,
                    attachments: Vec::new(),
                    id: mail_id.clone(),
                    timestamp: stamp_now(),
                    text: "Original mailbox wake".to_owned(),
                    expanded_text: None,
                    source: None,
                },
                Vec::new(),
                QueuedPromptSource::Mailbox,
            );
            queue_orchestrator_prompt_on_record(
                record,
                PendingPrompt {
                    engram_interrupted: false,
                    is_engram_retained: false,
                    attachments: Vec::new(),
                    id: wait_id.clone(),
                    timestamp: stamp_now(),
                    text: "Settled wait behind mailbox".to_owned(),
                    expanded_text: None,
                    source: None,
                },
                Vec::new(),
            );
            let target = WaitResumeDispatchTarget {
                session_id: session_id.clone(),
                prompt_id: wait_id,
                required_intent: receipted_prompt_intent(record.queued_prompts.back().unwrap()),
                active_turn_generation: record.active_turn_generation,
                stop_generation: record.runtime_stop_generation,
                operator_stop_generation: record.operator_stop_generation,
                pause_epoch: record.auto_dispatch_pause_epoch,
                same_batch_predecessors: crate::delegations::WaitPredecessorList::default(),
                boot_recovery_leading_mailboxes: Arc::from([]),
                expected_runtime_config: None,
                awaiting_predecessor_reset_retirement: false,
            };
            (mail_id, target)
        };

        struct HookGuard;
        impl Drop for HookGuard {
            fn drop(&mut self) {
                crate::runtime::process_tree::TEST_AFTER_ORDINARY_RESET_RETRY
                    .with(|slot| *slot.borrow_mut() = None);
            }
        }
        let _guard = HookGuard;
        let state_for_hook = state.clone();
        let session_for_hook = session_id.clone();
        let mail_for_hook = mail_id.clone();
        crate::runtime::process_tree::TEST_AFTER_ORDINARY_RESET_RETRY.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move || {
                let mut inner = state_for_hook.inner.lock().unwrap();
                let index = inner.find_session_index(&session_for_hook).unwrap();
                let record = inner.session_mut_by_index(index).unwrap();
                record.runtime_stop_generation =
                    record.runtime_stop_generation.wrapping_add(1).max(1);
                record.operator_stop_generation =
                    record.operator_stop_generation.wrapping_add(1).max(1);
                let new_gen = record.runtime_stop_generation;
                let mail = record
                    .queued_prompts
                    .iter_mut()
                    .find(|q| q.pending_prompt.id == mail_for_hook)
                    .unwrap();
                mail.pending_prompt.text = "Rewritten mailbox wake after operator Stop".to_owned();
                Err(anyhow!(
                    crate::runtime::process_tree::OrdinaryQueueOwnerChanged::after_completed_reset(
                        "ordinary queue owner changed during runtime reset",
                        Some(new_gen),
                    )
                ))
            }));
        });

        let request = crate::turn::CarrierBoundWakeRequest::for_wait_resume(target);
        let started = state
            .dispatch_carrier_bound_wake_with_prompt(&session_id, &request)
            .expect("operator Stop should return Ok(None), not error");
        assert!(
            started.is_none(),
            "operator Stop must still prevent carrier-bound recapture"
        );
        assert!(prompts.try_recv().is_err());
    }
}

#[test]
fn scheduled_codex_fast_rejection_of_leading_mailbox_retries_once_and_delivers_wait() {
    let (temp, _project_root, target, mailbox_id, wait_id, run_id) =
        seed_persisted_boot_wait("boot-mail-codex-fast-retry", true, false, false);
    let mailbox_id = mailbox_id.expect("unread mailbox seeded");
    let boot = boot_before_listen(temp.path());

    // Attach a live shared Codex runtime in unresolved Fast mode so boot replay
    // promotes leading mailbox M ahead of settled wait W, returns `Scheduled`,
    // and fails model discovery asynchronously on the Fast worker.
    let (runtime, input_rx, process) = test_shared_codex_runtime("boot-mail-codex-fast");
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

    let _ = seed_pre_boot_queued_workflow_prompt(&boot.state, &target, &wait_id, &run_id, true);

    // Post-listen boot replays [mailbox M, wait W] through
    // `deliver_boot_workflow_turn_dispatch`, registering `LeadingMailbox` and
    // scheduling Fast discovery for M.
    boot.state
        .run_post_listen_boot()
        .expect("post-listen boot completes");

    let CodexRuntimeCommand::RefreshModelList { response_tx } =
        phase_sync::receive(&input_rx, "first Fast worker queries model/list for M")
    else {
        panic!("expected RefreshModelList for leading mailbox M");
    };
    // Switch back to Standard before rejecting discovery so the single bounded
    // `retry_orphaned_workflow_after_rejected_mailbox_wake` retry delivers M
    // directly on the Codex runtime, proving the scheduled refusal triggered
    // the one-shot mailbox retry rather than leaving [M, W] stranded in Error.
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
        "scheduled Fast refusal settles LeadingMailbox and triggers bounded retry",
    );
    assert_eq!(settled_session, target);

    let CodexRuntimeCommand::Prompt { command, .. } = phase_sync::receive(
        &input_rx,
        "one-shot retry delivers leading mailbox M after scheduled Fast refusal",
    ) else {
        panic!("expected retried mailbox prompt");
    };
    assert!(command.prompt.contains(&mailbox_id));

    finish_active_session_turn(&boot.state, &target);
    let CodexRuntimeCommand::Prompt { command, .. } = phase_sync::receive(
        &input_rx,
        "settled wait W runs immediately after retried mailbox M finishes",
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
}

#[test]
fn cross_refresh_wait_b_survives_cancellation_of_in_flight_wait_a_after_durability_ack() {
    let fixture = seed_idle_acp_session_with_dormant_mailbox("cross-refresh-inflight-a");
    let (wait_a_id, nonce_a) = refresh_single_delegation_wait_for_session(
        &fixture.state,
        &fixture.target,
        "wait-inflight-a",
    );

    let (a_paused_tx, a_paused_rx) = mpsc::channel();
    let (a_release_tx, a_release_rx) = mpsc::channel();
    let state_a = fixture.state.clone();
    let target_a = fixture.target.clone();
    let wait_a_for_thread = wait_a_id.clone();
    let nonce_a_for_thread = nonce_a.clone();
    let handle_a = std::thread::spawn(move || {
        let a_release_rx = Mutex::new(Some(a_release_rx));
        TEST_QUEUED_PROMPT_SETTLEMENT.with(|slot| {
            *slot.borrow_mut() = Some(Arc::new(move |phase| {
                if phase == "acknowledged" {
                    let _ = a_paused_tx.send(());
                    if let Some(rx) = a_release_rx.lock().unwrap().take() {
                        phase_sync::receive(&rx, "release wait A after B refreshes and A cancels");
                    }
                }
            }));
        });
        state_a.settle_queued_prompt_durability(
            &target_a,
            &wait_a_for_thread,
            &nonce_a_for_thread,
            Ok(()),
        );
        TEST_QUEUED_PROMPT_SETTLEMENT.with(|slot| *slot.borrow_mut() = None);
    });

    // Wait A has now removed itself from `wait_behind_predecessor_wakes` and
    // dropped `StateInner`, paused strictly before its off-lock carrier drain.
    phase_sync::receive(&a_paused_rx, "wait A paused after pop before dispatch");

    // In a separate refresh while A is still in-flight, B settles and ACKs.
    let (wait_b_id, nonce_b) = refresh_single_delegation_wait_for_session(
        &fixture.state,
        &fixture.target,
        "wait-inflight-b",
    );
    fixture
        .state
        .settle_queued_prompt_durability(&fixture.target, &wait_b_id, &nonce_b, Ok(()));
    assert!(
        fixture.prompts.try_recv().is_err(),
        "B must remain parked behind live A without starting a second owner"
    );

    // Cancel A before A's off-lock carrier drain promotes M.
    fixture
        .state
        .cancel_queued_prompt(&fixture.target, &wait_a_id)
        .expect("cancel wait A");

    // Release A's thread; its carrier check must see A gone and clean up its token.
    a_release_tx.send(()).expect("release wait A");
    handle_a.join().expect("wait A settlement thread joins");

    // Leading mailbox M must preserve FIFO precedence, followed by B once.
    let AcpRuntimeCommand::Prompt(mail_turn) = phase_sync::receive(
        &fixture.prompts,
        "cancelling in-flight A must promote M via B's fallback",
    ) else {
        panic!("expected leading mailbox prompt first");
    };
    assert!(mail_turn.prompt.contains(&fixture.mailbox_id));

    finish_active_session_turn(&fixture.state, &fixture.target);
    let AcpRuntimeCommand::Prompt(wait_b_turn) = phase_sync::receive(
        &fixture.prompts,
        "wait B delivers once after leading mailbox turn completes",
    ) else {
        panic!("expected wait B prompt second");
    };
    assert!(wait_b_turn.prompt.contains("wait-inflight-b"));

    finish_active_session_turn(&fixture.state, &fixture.target);
    assert!(fixture.prompts.try_recv().is_err());
    {
        let inner = fixture.state.inner.lock().unwrap();
        assert!(
            inner.in_flight_wait_behind_predecessor_wakes.is_empty(),
            "in-flight wait activation tokens must be cleaned up on every exit"
        );
    }
    fixture.state.shutdown_persist_blocking();
}

#[test]
fn windows_reset_loss_of_wait_a_transfers_single_linked_b_early_and_late_ack_and_respects_fences() {
    struct HookGuard;
    impl Drop for HookGuard {
        fn drop(&mut self) {
            crate::runtime::process_tree::TEST_AFTER_ORDINARY_RESET_RETRY
                .with(|slot| *slot.borrow_mut() = None);
        }
    }

    // Helper: seed `[M, A, B]` where A and B settle in the same refresh batch.
    let seed_m_a_b = |label: &str| {
        let fixture = seed_idle_acp_session_with_dormant_mailbox(label);
        let (wait_a_id, wait_b_id, nonce_b, target_a) = {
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
            let target_a = inner
                .wait_behind_predecessor_wakes
                .remove(&wait_a_id)
                .expect("wait A target");
            (wait_a_id, wait_b_id, nonce_b, target_a)
        };
        (fixture, wait_a_id, wait_b_id, nonce_b, target_a)
    };

    // Part A: Early ACK B + cancel A during dedicated reset with installed Engram MCP
    // cleared by `clear_runtime()` -> transfers to B once and delivers M then B.
    {
        let (fixture, wait_a_id, wait_b_id, nonce_b, target_a) = seed_m_a_b("reset-loss-early-b");
        let (post_runtime, post_prompts) =
            test_acp_runtime_handle(AcpAgent::Cursor, "reset-loss-early-b-post");
        fixture
            .state
            .install_test_acp_runtime_override(AcpAgent::Cursor, post_runtime);
        {
            let mut inner = fixture.state.inner.lock().unwrap();
            let index = inner.find_session_index(&fixture.target).unwrap();
            inner.sessions[index].engram_mcp_installed =
                Some(crate::state::EngramMcpInstalledDescriptor {
                    binary_path: "/opt/engram".to_owned(),
                    home: "/tmp/engram-home".to_owned(),
                    actor_id: "dev/coder".to_owned(),
                    actor_context: None,
                    store_key: None,
                });
        }
        fixture.state.settle_queued_prompt_durability(
            &fixture.target,
            &wait_b_id,
            &nonce_b,
            Ok(()),
        );
        assert!(fixture.prompts.try_recv().is_err());

        let _guard = HookGuard;
        let state_hook = fixture.state.clone();
        let session_hook = fixture.target.clone();
        let wait_a_hook = wait_a_id.clone();
        crate::runtime::process_tree::TEST_AFTER_ORDINARY_RESET_RETRY.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move || {
                let mut inner = state_hook.inner.lock().unwrap();
                let index = inner.find_session_index(&session_hook).unwrap();
                let active_reset = {
                    let record = inner.session_mut_by_index(index).unwrap();
                    let pre_config =
                        crate::runtime::process_tree::dedicated_reset_runtime_config_snapshot(
                            record,
                        );
                    let old_gen = record.runtime_stop_generation;
                    let new_gen = old_gen.wrapping_add(1).max(1);
                    let active_reset =
                        crate::runtime::process_tree::ActiveWaitCarrierDedicatedReset {
                            carrier_prompt_id: wait_a_hook.clone(),
                            active_turn_generation: record.active_turn_generation,
                            old_stop_generation: old_gen,
                            reset_stop_generation: new_gen,
                            operator_stop_generation: record.operator_stop_generation,
                            pause_epoch: record.auto_dispatch_pause_epoch,
                            expected_post_reset_config: pre_config.after_runtime_retirement(),
                            pre_reset_config: pre_config,
                        };
                    record.runtime_stop_generation = new_gen;
                    record.clear_runtime();
                    record.runtime_reset_required = false;
                    record
                        .queued_prompts
                        .retain(|q| q.pending_prompt.id != wait_a_hook);
                    record.sync_removed_queue([wait_a_hook.clone()]);
                    active_reset
                };
                crate::runtime::process_tree::promote_single_linked_wait_sibling_after_completed_reset_locked(
                    &mut inner,
                    index,
                    &active_reset,
                );
                Err(anyhow!(
                    crate::runtime::process_tree::OrdinaryQueueOwnerChanged::after_completed_reset(
                        "ordinary queue owner changed during runtime reset",
                        Some(active_reset.reset_stop_generation),
                    )
                ))
            }));
        });

        fixture.state.dispatch_wait_behind_predecessor_target(
            &fixture.target,
            target_a,
            Some(crate::session_waits::SessionWaitKind::Delegations),
        );

        let AcpRuntimeCommand::Prompt(mail_turn) = phase_sync::receive(
            &post_prompts,
            "transferred B must promote leading mailbox M after A's reset loss (with installed MCP retired)",
        ) else {
            panic!("expected mailbox prompt first");
        };
        assert!(mail_turn.prompt.contains(&fixture.mailbox_id));
        finish_active_session_turn(&fixture.state, &fixture.target);

        let AcpRuntimeCommand::Prompt(wait_b_turn) = phase_sync::receive(
            &post_prompts,
            "early-ACK B must deliver once after M completes",
        ) else {
            panic!("expected wait B prompt second");
        };
        assert!(wait_b_turn.prompt.contains("reset-loss-early-b-b"));
        finish_active_session_turn(&fixture.state, &fixture.target);
        assert!(post_prompts.try_recv().is_err());
        fixture.state.shutdown_persist_blocking();
    }

    // Part B: Late ACK B + cancel A during dedicated reset -> never starts before B's ACK,
    // and starts M then B once when B's durability ACK arrives later (even when old worker
    // had Engram MCP installed prior to `clear_runtime()`).
    {
        let (fixture, wait_a_id, wait_b_id, nonce_b, target_a) = seed_m_a_b("reset-loss-late-b");
        let (post_runtime, post_prompts) =
            test_acp_runtime_handle(AcpAgent::Cursor, "reset-loss-late-b-post");
        fixture
            .state
            .install_test_acp_runtime_override(AcpAgent::Cursor, post_runtime);
        {
            let mut inner = fixture.state.inner.lock().unwrap();
            let index = inner.find_session_index(&fixture.target).unwrap();
            inner.sessions[index].engram_mcp_installed =
                Some(crate::state::EngramMcpInstalledDescriptor {
                    binary_path: "/opt/engram".to_owned(),
                    home: "/tmp/engram-home".to_owned(),
                    actor_id: "dev/coder".to_owned(),
                    actor_context: None,
                    store_key: None,
                });
        }
        let _guard = HookGuard;
        let state_hook = fixture.state.clone();
        let session_hook = fixture.target.clone();
        let wait_a_hook = wait_a_id.clone();
        crate::runtime::process_tree::TEST_AFTER_ORDINARY_RESET_RETRY.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move || {
                let mut inner = state_hook.inner.lock().unwrap();
                let index = inner.find_session_index(&session_hook).unwrap();
                let active_reset = {
                    let record = inner.session_mut_by_index(index).unwrap();
                    let pre_config =
                        crate::runtime::process_tree::dedicated_reset_runtime_config_snapshot(
                            record,
                        );
                    let old_gen = record.runtime_stop_generation;
                    let new_gen = old_gen.wrapping_add(1).max(1);
                    let active_reset =
                        crate::runtime::process_tree::ActiveWaitCarrierDedicatedReset {
                            carrier_prompt_id: wait_a_hook.clone(),
                            active_turn_generation: record.active_turn_generation,
                            old_stop_generation: old_gen,
                            reset_stop_generation: new_gen,
                            operator_stop_generation: record.operator_stop_generation,
                            pause_epoch: record.auto_dispatch_pause_epoch,
                            expected_post_reset_config: pre_config.after_runtime_retirement(),
                            pre_reset_config: pre_config,
                        };
                    record.runtime_stop_generation = new_gen;
                    record.clear_runtime();
                    record.runtime_reset_required = false;
                    record
                        .queued_prompts
                        .retain(|q| q.pending_prompt.id != wait_a_hook);
                    record.sync_removed_queue([wait_a_hook.clone()]);
                    active_reset
                };
                crate::runtime::process_tree::promote_single_linked_wait_sibling_after_completed_reset_locked(
                    &mut inner,
                    index,
                    &active_reset,
                );
                Err(anyhow!(
                    crate::runtime::process_tree::OrdinaryQueueOwnerChanged::after_completed_reset(
                        "ordinary queue owner changed during runtime reset",
                        Some(active_reset.reset_stop_generation),
                    )
                ))
            }));
        });

        fixture.state.dispatch_wait_behind_predecessor_target(
            &fixture.target,
            target_a,
            Some(crate::session_waits::SessionWaitKind::Delegations),
        );
        assert!(
            post_prompts.try_recv().is_err(),
            "unacknowledged late-ACK B must not start before its durability ACK"
        );

        fixture.state.settle_queued_prompt_durability(
            &fixture.target,
            &wait_b_id,
            &nonce_b,
            Ok(()),
        );
        let AcpRuntimeCommand::Prompt(mail_turn) = phase_sync::receive(
            &post_prompts,
            "late-ACK B must promote leading mailbox M after its durability ACK",
        ) else {
            panic!("expected mailbox prompt first");
        };
        assert!(mail_turn.prompt.contains(&fixture.mailbox_id));
        finish_active_session_turn(&fixture.state, &fixture.target);

        let AcpRuntimeCommand::Prompt(wait_b_turn) =
            phase_sync::receive(&post_prompts, "late-ACK B delivers once after M completes")
        else {
            panic!("expected wait B prompt second");
        };
        assert!(wait_b_turn.prompt.contains("reset-loss-late-b-b"));
        finish_active_session_turn(&fixture.state, &fixture.target);
        assert!(post_prompts.try_recv().is_err());
        fixture.state.shutdown_persist_blocking();
    }

    // Part C: Operator Stop, pause, and runtime config change all block transfer
    // for BOTH early-ACK B and late-ACK B (including config change AFTER capture_owner).
    for (ack_timing, fence) in [
        ("early", "operator-stop"),
        ("early", "pause"),
        ("early", "config-change"),
        ("late", "operator-stop"),
        ("late", "pause"),
        ("late", "config-change"),
        ("late-post-capture", "config-change"),
    ] {
        let (fixture, wait_a_id, wait_b_id, nonce_b, target_a) =
            seed_m_a_b(&format!("reset-loss-fence-{ack_timing}-{fence}"));
        let (post_runtime, post_prompts) = test_acp_runtime_handle(
            AcpAgent::Cursor,
            &format!("reset-loss-fence-post-{ack_timing}-{fence}"),
        );
        fixture
            .state
            .install_test_acp_runtime_override(AcpAgent::Cursor, post_runtime);
        if ack_timing == "early" {
            fixture.state.settle_queued_prompt_durability(
                &fixture.target,
                &wait_b_id,
                &nonce_b,
                Ok(()),
            );
        }
        let _guard = HookGuard;
        let state_hook = fixture.state.clone();
        let session_hook = fixture.target.clone();
        let wait_a_hook = wait_a_id.clone();
        let apply_during_reset = ack_timing == "early";
        let fence_kind = fence;
        crate::runtime::process_tree::TEST_AFTER_ORDINARY_RESET_RETRY.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move || {
                let mut inner = state_hook.inner.lock().unwrap();
                let index = inner.find_session_index(&session_hook).unwrap();
                let active_reset = {
                    let record = inner.session_mut_by_index(index).unwrap();
                    let pre_config =
                        crate::runtime::process_tree::dedicated_reset_runtime_config_snapshot(
                            record,
                        );
                    let old_gen = record.runtime_stop_generation;
                    let new_gen = old_gen.wrapping_add(1).max(1);
                    let active_reset =
                        crate::runtime::process_tree::ActiveWaitCarrierDedicatedReset {
                            carrier_prompt_id: wait_a_hook.clone(),
                            active_turn_generation: record.active_turn_generation,
                            old_stop_generation: old_gen,
                            reset_stop_generation: new_gen,
                            operator_stop_generation: record.operator_stop_generation,
                            pause_epoch: record.auto_dispatch_pause_epoch,
                            expected_post_reset_config: pre_config.after_runtime_retirement(),
                            pre_reset_config: pre_config,
                        };
                    record.runtime_stop_generation = new_gen;
                    record.clear_runtime();
                    record.runtime_reset_required = false;
                    if apply_during_reset {
                        match fence_kind {
                            "operator-stop" => {
                                record.operator_stop_generation =
                                    record.operator_stop_generation.wrapping_add(1).max(1);
                            }
                            "pause" => {
                                record.pause_auto_dispatch(QueuePauseReason::now(
                                    QueuePauseCause::RuntimeResetFailed,
                                ));
                            }
                            "config-change" => {
                                record.session.model = "changed-model-after-reset".to_owned();
                            }
                            _ => unreachable!(),
                        }
                    }
                    record
                        .queued_prompts
                        .retain(|q| q.pending_prompt.id != wait_a_hook);
                    record.sync_removed_queue([wait_a_hook.clone()]);
                    active_reset
                };
                crate::runtime::process_tree::promote_single_linked_wait_sibling_after_completed_reset_locked(
                    &mut inner,
                    index,
                    &active_reset,
                );
                Err(anyhow!(
                    crate::runtime::process_tree::OrdinaryQueueOwnerChanged::after_completed_reset(
                        "ordinary queue owner changed during runtime reset",
                        Some(active_reset.reset_stop_generation),
                    )
                ))
            }));
        });

        fixture.state.dispatch_wait_behind_predecessor_target(
            &fixture.target,
            target_a,
            Some(crate::session_waits::SessionWaitKind::Delegations),
        );
        if ack_timing == "late" {
            let mut inner = fixture.state.inner.lock().unwrap();
            let index = inner.find_session_index(&fixture.target).unwrap();
            let record = inner.session_mut_by_index(index).unwrap();
            match fence {
                "operator-stop" => {
                    record.operator_stop_generation =
                        record.operator_stop_generation.wrapping_add(1).max(1);
                    record.runtime_stop_generation =
                        record.runtime_stop_generation.wrapping_add(1).max(1);
                }
                "pause" => {
                    record.pause_auto_dispatch(QueuePauseReason::now(
                        QueuePauseCause::RuntimeResetFailed,
                    ));
                }
                "config-change" => {
                    record.session.cursor_mode = Some(CursorMode::Ask);
                }
                _ => unreachable!(),
            }
            drop(inner);
            fixture.state.settle_queued_prompt_durability(
                &fixture.target,
                &wait_b_id,
                &nonce_b,
                Ok(()),
            );
        } else if ack_timing == "late-post-capture" {
            // Mutate Cursor mode AFTER `capture_owner` succeeds on late-ACK B
            // and BEFORE locked promotion.
            let state_after = fixture.state.clone();
            let session_after = fixture.target.clone();
            crate::turn::TEST_CARRIER_BOUND_WAKE_AFTER_CAPTURE.with(|slot| {
                *slot.borrow_mut() = Some(Arc::new(move || {
                    let mut inner = state_after.inner.lock().unwrap();
                    let index = inner.find_session_index(&session_after).unwrap();
                    inner.sessions[index].session.cursor_mode = Some(CursorMode::Ask);
                }));
            });
            fixture.state.settle_queued_prompt_durability(
                &fixture.target,
                &wait_b_id,
                &nonce_b,
                Ok(()),
            );
            crate::turn::TEST_CARRIER_BOUND_WAKE_AFTER_CAPTURE
                .with(|slot| *slot.borrow_mut() = None);
        }
        assert!(
            post_prompts.try_recv().is_err(),
            "fence `{ack_timing}/{fence}` must block sibling transfer after reset"
        );
        fixture.state.shutdown_persist_blocking();
    }

    // Part D: Mid-reset ACK of linked B (after A is cancelled while A's
    // DedicatedReset is in flight) keeps B parked for transfer upon reset
    // completion, while an unrelated wait U (not linked to A) is NOT parked.
    {
        let (fixture, wait_a_id, wait_b_id, nonce_b, target_a) =
            seed_m_a_b("reset-loss-mid-reset-ack-b");
        let (post_runtime, post_prompts) =
            test_acp_runtime_handle(AcpAgent::Cursor, "reset-loss-mid-reset-ack-post");
        fixture
            .state
            .install_test_acp_runtime_override(AcpAgent::Cursor, post_runtime);
        {
            let mut inner = fixture.state.inner.lock().unwrap();
            let index = inner.find_session_index(&fixture.target).unwrap();
            inner.sessions[index].engram_mcp_installed =
                Some(crate::state::EngramMcpInstalledDescriptor {
                    binary_path: "/opt/engram".to_owned(),
                    home: "/tmp/engram-home".to_owned(),
                    actor_id: "dev/coder".to_owned(),
                    actor_context: None,
                    store_key: None,
                });
            fixture.state.commit_locked(&mut inner).unwrap();
        }

        let _guard = HookGuard;
        let state_hook = fixture.state.clone();
        let session_hook = fixture.target.clone();
        let wait_a_hook = wait_a_id.clone();
        let wait_b_hook = wait_b_id.clone();
        let nonce_b_hook = nonce_b.clone();
        crate::runtime::process_tree::TEST_AFTER_ORDINARY_RESET_RETRY.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move || {
                let active_reset = {
                    let mut inner = state_hook.inner.lock().unwrap();
                    let index = inner.find_session_index(&session_hook).unwrap();
                    let record = inner.session_mut_by_index(index).unwrap();
                    let pre_config =
                        crate::runtime::process_tree::dedicated_reset_runtime_config_snapshot(
                            record,
                        );
                    let old_gen = record.runtime_stop_generation;
                    let op_gen = record.operator_stop_generation;
                    let turn_gen = record.active_turn_generation;
                    let pause_epoch = record.auto_dispatch_pause_epoch;
                    #[cfg(windows)]
                    let new_gen = record.claim_missing_runtime_stop(
                        crate::state::RuntimeStopOwnerKind::DedicatedReset,
                    );
                    #[cfg(not(windows))]
                    let new_gen = {
                        let next = old_gen.wrapping_add(1).max(1);
                        record.runtime_stop_generation = next;
                        record.runtime_stop_in_progress = true;
                        next
                    };
                    let active_reset =
                        crate::runtime::process_tree::ActiveWaitCarrierDedicatedReset {
                            carrier_prompt_id: wait_a_hook.clone(),
                            active_turn_generation: turn_gen,
                            old_stop_generation: old_gen,
                            reset_stop_generation: new_gen,
                            operator_stop_generation: op_gen,
                            pause_epoch,
                            expected_post_reset_config: pre_config.after_runtime_retirement(),
                            pre_reset_config: pre_config,
                        };
                    record.active_wait_carrier_dedicated_reset = Some(active_reset.clone());
                    // Cancel A while A's DedicatedReset is in flight.
                    record
                        .queued_prompts
                        .retain(|q| q.pending_prompt.id != wait_a_hook);
                    record.sync_removed_queue([wait_a_hook.clone()]);
                    active_reset
                };

                // B's durability ACK arrives WHILE A's DedicatedReset is still in
                // flight -> B must stay parked in `wait_behind_predecessor_wakes`
                // instead of discarding its only wake.
                state_hook.settle_queued_prompt_durability(
                    &session_hook,
                    &wait_b_hook,
                    &nonce_b_hook,
                    Ok(()),
                );
                {
                    let mut inner = state_hook.inner.lock().unwrap();
                    assert!(
                        inner.wait_behind_predecessor_wakes.contains_key(&wait_b_hook),
                        "linked B must stay parked during exact predecessor A's active DedicatedReset"
                    );
                    let index = inner.find_session_index(&session_hook).unwrap();
                    let record = inner.session_mut_by_index(index).unwrap();
                    record.clear_runtime();
                    record.clear_runtime_stop();
                    record.runtime_reset_required = false;
                    crate::runtime::process_tree::promote_single_linked_wait_sibling_after_completed_reset_locked(
                        &mut inner,
                        index,
                        &active_reset,
                    );
                }
                Err(anyhow!(
                    crate::runtime::process_tree::OrdinaryQueueOwnerChanged::after_completed_reset(
                        "ordinary queue owner changed during runtime reset",
                        Some(active_reset.reset_stop_generation),
                    )
                ))
            }));
        });

        fixture.state.dispatch_wait_behind_predecessor_target(
            &fixture.target,
            target_a,
            Some(crate::session_waits::SessionWaitKind::Delegations),
        );

        let AcpRuntimeCommand::Prompt(mail_turn) = phase_sync::receive(
            &post_prompts,
            "mid-reset ACKed B transfers after A's DedicatedReset completes and promotes M",
        ) else {
            panic!("expected mailbox prompt first");
        };
        assert!(mail_turn.prompt.contains(&fixture.mailbox_id));
        finish_active_session_turn(&fixture.state, &fixture.target);

        let AcpRuntimeCommand::Prompt(wait_b_turn) = phase_sync::receive(
            &post_prompts,
            "mid-reset ACKed B delivers once after M completes",
        ) else {
            panic!("expected wait B prompt second");
        };
        assert!(wait_b_turn.prompt.contains("reset-loss-mid-reset-ack-b-b"));
        finish_active_session_turn(&fixture.state, &fixture.target);
        assert!(post_prompts.try_recv().is_err());
        fixture.state.shutdown_persist_blocking();

        // Negative check: an unrelated wait U (not referencing the active
        // DedicatedReset carrier in `same_batch_predecessors`) is NOT parked
        // when its durability ACK arrives during an unrelated DedicatedReset.
        let neg_fixture = seed_idle_acp_session_with_dormant_mailbox("reset-loss-unrelated-u");
        let (wait_u_id, nonce_u) = refresh_single_delegation_wait_for_session(
            &neg_fixture.state,
            &neg_fixture.target,
            "reset-loss-unrelated-u-wait",
        );
        {
            let mut inner = neg_fixture.state.inner.lock().unwrap();
            let index = inner.find_session_index(&neg_fixture.target).unwrap();
            let record = inner.session_mut_by_index(index).unwrap();
            let pre_config =
                crate::runtime::process_tree::dedicated_reset_runtime_config_snapshot(record);
            let old_gen = record.runtime_stop_generation;
            let op_gen = record.operator_stop_generation;
            let turn_gen = record.active_turn_generation;
            let pause_epoch = record.auto_dispatch_pause_epoch;
            #[cfg(windows)]
            let new_gen = record
                .claim_missing_runtime_stop(crate::state::RuntimeStopOwnerKind::DedicatedReset);
            #[cfg(not(windows))]
            let new_gen = {
                let next = old_gen.wrapping_add(1).max(1);
                record.runtime_stop_generation = next;
                record.runtime_stop_in_progress = true;
                next
            };
            record.active_wait_carrier_dedicated_reset = Some(
                crate::runtime::process_tree::ActiveWaitCarrierDedicatedReset {
                    carrier_prompt_id: "unrelated-other-carrier".to_owned(),
                    active_turn_generation: turn_gen,
                    old_stop_generation: old_gen,
                    reset_stop_generation: new_gen,
                    operator_stop_generation: op_gen,
                    pause_epoch,
                    expected_post_reset_config: pre_config.after_runtime_retirement(),
                    pre_reset_config: pre_config,
                },
            );
        }
        neg_fixture.state.settle_queued_prompt_durability(
            &neg_fixture.target,
            &wait_u_id,
            &nonce_u,
            Ok(()),
        );
        {
            let inner = neg_fixture.state.inner.lock().unwrap();
            assert!(
                !inner.wait_behind_predecessor_wakes.contains_key(&wait_u_id),
                "unrelated wait U must not be parked by a different carrier's DedicatedReset"
            );
        }
        assert!(neg_fixture.prompts.try_recv().is_err());
        neg_fixture.state.shutdown_persist_blocking();
    }

    // Part E: B's durability ACK lands in the exact window AFTER
    // retirement atomically promotes B's target and unlocks `StateInner`, and
    // BEFORE `boot_deferral.rs` reacquires `StateInner` -> B's ACK delivers M
    // then B once, and the carrier loop does not duplicate.
    {
        let (fixture, wait_a_id, wait_b_id, nonce_b, target_a) =
            seed_m_a_b("reset-loss-ack-between-retire-and-relock");
        let (post_runtime, post_prompts) =
            test_acp_runtime_handle(AcpAgent::Cursor, "reset-loss-between-post");
        fixture
            .state
            .install_test_acp_runtime_override(AcpAgent::Cursor, post_runtime);
        let _guard = HookGuard;
        let state_hook = fixture.state.clone();
        let session_hook = fixture.target.clone();
        let wait_a_hook = wait_a_id.clone();
        let wait_b_hook = wait_b_id.clone();
        let nonce_b_hook = nonce_b.clone();
        crate::runtime::process_tree::TEST_AFTER_ORDINARY_RESET_RETRY.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move || {
                let new_gen = {
                    let mut inner = state_hook.inner.lock().unwrap();
                    let index = inner.find_session_index(&session_hook).unwrap();
                    let active_reset = {
                        let record = inner.session_mut_by_index(index).unwrap();
                        let pre_config =
                            crate::runtime::process_tree::dedicated_reset_runtime_config_snapshot(
                                record,
                            );
                        let old_gen = record.runtime_stop_generation;
                        let new_gen = old_gen.wrapping_add(1).max(1);
                        let active_reset =
                            crate::runtime::process_tree::ActiveWaitCarrierDedicatedReset {
                                carrier_prompt_id: wait_a_hook.clone(),
                                active_turn_generation: record.active_turn_generation,
                                old_stop_generation: old_gen,
                                reset_stop_generation: new_gen,
                                operator_stop_generation: record.operator_stop_generation,
                                pause_epoch: record.auto_dispatch_pause_epoch,
                                expected_post_reset_config: pre_config.after_runtime_retirement(),
                                pre_reset_config: pre_config,
                            };
                        record.runtime_stop_generation = new_gen;
                        record.clear_runtime();
                        record.runtime_reset_required = false;
                        record
                            .queued_prompts
                            .retain(|q| q.pending_prompt.id != wait_a_hook);
                        record.sync_removed_queue([wait_a_hook.clone()]);
                        active_reset
                    };
                    assert!(
                        crate::runtime::process_tree::promote_single_linked_wait_sibling_after_completed_reset_locked(
                            &mut inner,
                            index,
                            &active_reset,
                        ),
                        "retirement must atomically promote linked B before unlocking StateInner"
                    );
                    active_reset.reset_stop_generation
                };
                // Immediately after retirement unlocks `StateInner` and BEFORE
                // `boot_deferral.rs` reacquires it, B's durability ACK runs.
                state_hook.settle_queued_prompt_durability(
                    &session_hook,
                    &wait_b_hook,
                    &nonce_b_hook,
                    Ok(()),
                );
                Err(anyhow!(
                    crate::runtime::process_tree::OrdinaryQueueOwnerChanged::after_completed_reset(
                        "ordinary queue owner changed during runtime reset",
                        Some(new_gen),
                    )
                ))
            }));
        });

        fixture.state.dispatch_wait_behind_predecessor_target(
            &fixture.target,
            target_a,
            Some(crate::session_waits::SessionWaitKind::Delegations),
        );

        let AcpRuntimeCommand::Prompt(mail_turn) = phase_sync::receive(
            &post_prompts,
            "B's ACK between retirement unlock and relock must promote M once",
        ) else {
            panic!("expected mailbox prompt first");
        };
        assert!(mail_turn.prompt.contains(&fixture.mailbox_id));
        finish_active_session_turn(&fixture.state, &fixture.target);
        let AcpRuntimeCommand::Prompt(wait_b_turn) =
            phase_sync::receive(&post_prompts, "B delivers once after M completes")
        else {
            panic!("expected wait B prompt second");
        };
        assert!(
            wait_b_turn
                .prompt
                .contains("reset-loss-ack-between-retire-and-relock-b")
        );
        finish_active_session_turn(&fixture.state, &fixture.target);
        assert!(post_prompts.try_recv().is_err());
        fixture.state.shutdown_persist_blocking();
    }

    // Part F: A's dedicated reset succeeds (`continuation.is_ok()`),
    // retirement atomically promotes linked B while A is still queued, and then
    // A is cancelled off-lock before promotion -> B delivers M then B once.
    {
        let (fixture, wait_a_id, wait_b_id, nonce_b, target_a) =
            seed_m_a_b("reset-success-then-cancel-a");
        let (post_runtime, post_prompts) =
            test_acp_runtime_handle(AcpAgent::Cursor, "reset-success-then-cancel-post");
        fixture
            .state
            .install_test_acp_runtime_override(AcpAgent::Cursor, post_runtime);
        // B already ACKed before A's reset ran.
        fixture.state.settle_queued_prompt_durability(
            &fixture.target,
            &wait_b_id,
            &nonce_b,
            Ok(()),
        );
        let _guard = HookGuard;
        let state_hook = fixture.state.clone();
        let session_hook = fixture.target.clone();
        let wait_a_hook = wait_a_id.clone();
        crate::runtime::process_tree::TEST_AFTER_ORDINARY_RESET_RETRY.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move || {
                {
                    let mut inner = state_hook.inner.lock().unwrap();
                    let index = inner.find_session_index(&session_hook).unwrap();
                    let active_reset = {
                        let record = inner.session_mut_by_index(index).unwrap();
                        let pre_config =
                            crate::runtime::process_tree::dedicated_reset_runtime_config_snapshot(
                                record,
                            );
                        let old_gen = record.runtime_stop_generation;
                        let new_gen = old_gen.wrapping_add(1).max(1);
                        let active_reset =
                            crate::runtime::process_tree::ActiveWaitCarrierDedicatedReset {
                                carrier_prompt_id: wait_a_hook.clone(),
                                active_turn_generation: record.active_turn_generation,
                                old_stop_generation: old_gen,
                                reset_stop_generation: new_gen,
                                operator_stop_generation: record.operator_stop_generation,
                                pause_epoch: record.auto_dispatch_pause_epoch,
                                expected_post_reset_config: pre_config.after_runtime_retirement(),
                                pre_reset_config: pre_config,
                            };
                        record.runtime_stop_generation = new_gen;
                        record.clear_runtime();
                        record.runtime_reset_required = false;
                        active_reset
                    };
                    // A is STILL queued (`continuation.is_ok()`): retirement
                    // atomically promotes linked B to `new_gen`.
                    assert!(
                        crate::runtime::process_tree::promote_single_linked_wait_sibling_after_completed_reset_locked(
                            &mut inner,
                            index,
                            &active_reset,
                        ),
                        "successful reset must promote linked B while A is still queued"
                    );
                }
                // Now A is cancelled off-lock before promotion runs.
                state_hook
                    .cancel_queued_prompt(&session_hook, &wait_a_hook)
                    .expect("cancel A off-lock after successful reset");
                Ok(())
            }));
        });

        fixture.state.dispatch_wait_behind_predecessor_target(
            &fixture.target,
            target_a,
            Some(crate::session_waits::SessionWaitKind::Delegations),
        );

        let AcpRuntimeCommand::Prompt(mail_turn) = phase_sync::receive(
            &post_prompts,
            "cancelling A after successful reset must deliver M via promoted B",
        ) else {
            panic!("expected mailbox prompt first");
        };
        assert!(mail_turn.prompt.contains(&fixture.mailbox_id));
        finish_active_session_turn(&fixture.state, &fixture.target);
        let AcpRuntimeCommand::Prompt(wait_b_turn) =
            phase_sync::receive(&post_prompts, "B delivers once after M completes")
        else {
            panic!("expected wait B prompt second");
        };
        assert!(wait_b_turn.prompt.contains("reset-success-then-cancel-a-b"));
        finish_active_session_turn(&fixture.state, &fixture.target);
        assert!(post_prompts.try_recv().is_err());
        fixture.state.shutdown_persist_blocking();
    }

    // Part G: Standalone empty-queue wait A (row-owner `wake_receipted_owner`
    // path) with linked sibling B behind it: cancelling A during A's completed
    // dedicated reset transfers B to `new_gen` under the retirement lock and
    // delivers B exactly once without pausing `RuntimeResetFailed`.
    {
        let temp = TestTempRoot::create("reset-loss-standalone-row-owner-a-b");
        let boot = boot_before_listen(temp.path());
        boot.state
            .run_post_listen_boot()
            .expect("post-listen boot completes");
        let target = create_cursor_session(&boot.state, "standalone-row-owner-parent");
        let (initial_runtime, _initial_prompts) =
            test_acp_runtime_handle(AcpAgent::Cursor, "standalone-row-owner-old");
        let (post_runtime, post_prompts) =
            test_acp_runtime_handle(AcpAgent::Cursor, "standalone-row-owner-new");
        boot.state
            .install_test_acp_runtime_override(AcpAgent::Cursor, post_runtime);
        let (wait_a_id, nonce_a, wait_b_id, nonce_b) = {
            let mut inner = boot.state.inner.lock().unwrap();
            let index = inner.find_session_index(&target).unwrap();
            inner.sessions[index].runtime = SessionRuntime::Acp(initial_runtime);
            inner.delegation_waits.push(
                crate::tests::session_stop_idle_wait::seeded_delegation_wait(
                    "standalone-row-owner-a",
                    &target,
                ),
            );
            inner.delegation_waits.push(
                crate::tests::session_stop_idle_wait::seeded_delegation_wait(
                    "standalone-row-owner-b",
                    &target,
                ),
            );
            let refresh = crate::delegations::refresh_delegation_waits_locked(&mut inner);
            assert_eq!(refresh.dispatch_parents.len(), 2);
            let wait_a_id = refresh.dispatch_parents[0].1.clone();
            let wait_b_id = refresh.dispatch_parents[1].1.clone();
            assert!(crate::prompt_queue::wait_delivery::has_row_activation(
                &inner.sessions[index],
                &wait_a_id
            ));
            assert!(inner.wait_behind_predecessor_wakes.contains_key(&wait_b_id));
            let nonce_a = inner.sessions[index]
                .queued_prompt_durability_holds
                .get(&wait_a_id)
                .unwrap()
                .nonce
                .clone();
            let nonce_b = inner.sessions[index]
                .queued_prompt_durability_holds
                .get(&wait_b_id)
                .unwrap()
                .nonce
                .clone();
            boot.state.commit_locked(&mut inner).unwrap();
            (wait_a_id, nonce_a, wait_b_id, nonce_b)
        };
        boot.state
            .settle_queued_prompt_durability(&target, &wait_b_id, &nonce_b, Ok(()));
        let _guard = HookGuard;
        let state_hook = boot.state.clone();
        let target_hook = target.clone();
        let wait_a_hook = wait_a_id.clone();
        crate::runtime::process_tree::TEST_AFTER_ORDINARY_RESET_RETRY.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move || {
                let mut inner = state_hook.inner.lock().unwrap();
                let index = inner.find_session_index(&target_hook).unwrap();
                let active_reset = {
                    let record = inner.session_mut_by_index(index).unwrap();
                    let pre_config =
                        crate::runtime::process_tree::dedicated_reset_runtime_config_snapshot(
                            record,
                        );
                    let old_gen = record.runtime_stop_generation;
                    let new_gen = old_gen.wrapping_add(1).max(1);
                    let active_reset =
                        crate::runtime::process_tree::ActiveWaitCarrierDedicatedReset {
                            carrier_prompt_id: wait_a_hook.clone(),
                            active_turn_generation: record.active_turn_generation,
                            old_stop_generation: old_gen,
                            reset_stop_generation: new_gen,
                            operator_stop_generation: record.operator_stop_generation,
                            pause_epoch: record.auto_dispatch_pause_epoch,
                            expected_post_reset_config: pre_config.after_runtime_retirement(),
                            pre_reset_config: pre_config,
                        };
                    record.runtime_stop_generation = new_gen;
                    record
                        .queued_prompts
                        .retain(|q| q.pending_prompt.id != wait_a_hook);
                    record.sync_removed_queue([wait_a_hook.clone()]);
                    record.clear_runtime();
                    record.runtime_reset_required = false;
                    active_reset
                };
                assert!(
                    crate::runtime::process_tree::promote_single_linked_wait_sibling_after_completed_reset_locked(
                        &mut inner,
                        index,
                        &active_reset,
                    ),
                    "completed standalone wait reset must promote linked B under retirement lock"
                );
                Err(anyhow!(
                    crate::runtime::process_tree::OrdinaryQueueOwnerChanged::after_completed_reset(
                        "ordinary queue owner changed during runtime reset",
                        Some(active_reset.reset_stop_generation),
                    )
                ))
            }));
        });

        boot.state
            .settle_queued_prompt_durability(&target, &wait_a_id, &nonce_a, Ok(()));
        let AcpRuntimeCommand::Prompt(wait_b_turn) = phase_sync::receive(
            &post_prompts,
            "standalone row owner A reset rebind delivers linked B once",
        ) else {
            panic!("expected wait B prompt");
        };
        assert!(wait_b_turn.prompt.contains("standalone-row-owner-b"));
        finish_active_session_turn(&boot.state, &target);
        assert!(post_prompts.try_recv().is_err());
        {
            let inner = boot.state.inner.lock().unwrap();
            let record = &inner.sessions[inner.find_session_index(&target).unwrap()];
            assert!(!record.orchestrator_auto_dispatch_blocked);
        }
        boot.state.shutdown_persist_blocking();
    }
}
