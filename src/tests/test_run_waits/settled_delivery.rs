//! Shared harness and Windows-focused dedicated-reset tests for settled wait
//! resume delivery. Thematic non-Windows test groups live in child modules under
//! `settled_delivery/`.

use super::*;

mod boot_ordering;
mod boot_recovery_proofs;
mod dispatch_and_relay;
mod human_send_and_pause;
mod withdrawal_and_reset;

struct BootWaitHarness {
    state: AppState,
}

impl Drop for BootWaitHarness {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            self.state.shutdown_persist_blocking();
        }
    }
}

fn boot_before_listen(root: &FsPath) -> BootWaitHarness {
    let mut state = AppState::new_before_listen_with_paths(
        root.to_string_lossy().into_owned(),
        root.join("termal.sqlite"),
        root.join("orchestrators.json"),
    )
    .expect("boot state before listen");
    state.select_test_scripted_engram_budget_clock();
    state.agent_runtime_spawning_enabled = false;
    BootWaitHarness { state }
}

fn write_settled_run(project_root: &FsPath, run_id: &str) {
    let run_dir = project_root.join(".git").join("review-runs").join(run_id);
    fs::create_dir_all(&run_dir).expect("create run dir");
    let request = json!({
        "runId": run_id,
        "root": project_root.to_string_lossy(),
        "full": true,
        "started": "2026-12-17T14:00:00.000Z"
    });
    fs::write(run_dir.join("request.json"), request.to_string()).expect("write request.json");
    let results = json!({
        "runId": run_id,
        "state": "passed",
        "exitCode": 0,
        "ended": "2026-12-17T14:07:37.549Z",
        "stages": [{ "name": "rust-tests", "state": "passed", "code": 0 }]
    });
    fs::write(run_dir.join("results.json"), results.to_string()).expect("write results.json");
}

/// Seeds a persisted/recovered pre-boot workflow prompt directly into
/// `record.queued_prompts` while `!boot_queue_predecessors_ready` (representing
/// a workflow prompt already persisted before restart, since fresh
/// `refresh_test_run_waits()` defers consumption until boot readiness).
fn seed_pre_boot_queued_workflow_prompt(
    state: &AppState,
    session_id: &str,
    wait_id: &str,
    run_id: &str,
    record_owned_wake: bool,
) -> String {
    let mut inner = state.inner.lock().unwrap();
    assert!(!inner.boot_queue_predecessors_ready);
    inner.test_run_waits.clear();
    let index = inner.find_session_index(session_id).unwrap();
    let message_id = inner.next_message_id();
    let record = inner.session_mut_by_index(index).unwrap();
    queue_orchestrator_prompt_on_record(
        record,
        PendingPrompt {
            engram_interrupted: false,
            is_engram_retained: false,
            attachments: Vec::new(),
            id: message_id.clone(),
            timestamp: stamp_now(),
            text: format!(
                "Test run wait completed\n\nWait id: `{wait_id}`\nMode: `all`\nSession: `{session_id}`\n\nRuns:\n- `{run_id}`: PASS"
            ),
            expanded_text: None,
            source: None,
        },
        Vec::new(),
    );
    if record_owned_wake {
        crate::turn::record_boot_deferred_owned_wake_locked(
            &mut inner,
            index,
            &message_id,
            None,
            false,
            None,
            true,
        );
    }
    state.commit_locked(&mut inner).unwrap();
    message_id
}

fn persisted_wait_record(
    wait_id: &str,
    session_id: &str,
    project_root: &FsPath,
    run_id: &str,
) -> TestRunWaitRecord {
    let run_dir = project_root.join(".git").join("review-runs").join(run_id);
    TestRunWaitRecord {
        id: wait_id.to_owned(),
        session_id: session_id.to_owned(),
        run_ids: vec![run_id.to_owned()],
        mode: DelegationWaitMode::All,
        created_at: "2026-12-17T14:01:00.000Z".to_owned(),
        title: Some("Settled FULL".to_owned()),
        runs: vec![TestRunWaitRunLabel {
            remote: None,
            observation: None,
            run_id: run_id.to_owned(),
            run_dir: run_dir.to_string_lossy().into_owned(),
            preset: TestRunPreset::Full,
            worktree: project_root.to_string_lossy().into_owned(),
            owner_session_id: Some(session_id.to_owned()),
            started_at: Some("2026-12-17T14:00:00.000Z".to_owned()),
            request_identity: None,
            locator_identity: None,
            registration_backed: false,
            registration_progress: TestRunWaitRegistrationProgress::default(),
        }],
    }
}

fn seed_persisted_boot_wait(
    label: &str,
    with_unread_mail: bool,
    paused: bool,
    with_user_barrier: bool,
) -> (
    TestTempRoot,
    PathBuf,
    String,
    Option<String>,
    String,
    String,
) {
    let temp = TestTempRoot::create(label);
    let project_root = temp.path().join("repo");
    fs::create_dir_all(&project_root).expect("create project root");
    materialize_wait_fixture_git_repo(&project_root);
    let run_id = "test-boot-settled-run".to_owned();
    let wait_id = "test-run-wait-boot-settled".to_owned();
    write_settled_run(&project_root, &run_id);

    let mut inner = StateInner::new();
    let project_id = inner
        .create_project(
            Some("Waits".to_owned()),
            project_root.to_string_lossy().into_owned(),
            LOCAL_REMOTE_ID.to_owned(),
        )
        .id;
    let target = inner
        .create_session(
            Agent::Cursor,
            Some("Target".to_owned()),
            project_root.to_string_lossy().into_owned(),
            None,
            Some(project_id.clone()),
        )
        .session
        .id;
    let sender = inner
        .create_session(
            Agent::Cursor,
            Some("Sender".to_owned()),
            project_root.to_string_lossy().into_owned(),
            None,
            Some(project_id),
        )
        .session
        .id;
    {
        let index = inner.find_session_index(&target).unwrap();
        let record = inner.session_mut_by_index(index).unwrap();
        if paused {
            record.set_auto_dispatch_blocked(true);
        }
        if with_user_barrier {
            queue_prompt_on_record(
                record,
                PendingPrompt {
                    id: "user-barrier-prompt".to_owned(),
                    timestamp: stamp_now(),
                    text: "Protected user barrier".to_owned(),
                    expanded_text: None,
                    source: None,
                    attachments: Vec::new(),
                    engram_interrupted: false,
                    is_engram_retained: false,
                },
                Vec::new(),
            );
        }
    }
    inner.test_run_waits.push(persisted_wait_record(
        &wait_id,
        &target,
        &project_root,
        &run_id,
    ));

    let state_path = temp.path().join("termal.sqlite");
    persist_state(&state_path, &inner).expect("persist state");
    drop(inner);

    let mailbox_id = if with_unread_mail {
        let store = MailboxStore::open(&resolve_coordination_persistence_path(&state_path))
            .expect("open mailbox store");
        let appended = store
            .append(&MailboxAppendInput {
                sender_session_id: sender,
                sender_name: "Sender".to_owned(),
                target_session_id: target.clone(),
                target_name: "Target".to_owned(),
                body: "Owed unread mailbox predecessor".to_owned(),
                idempotency_key: format!("boot-mail-{label}"),
                topic: Some("Boot predecessor".to_owned()),
                state_stamp: None,
            })
            .expect("append unread mailbox message");
        // Mark the pre-crash wake as already delivered so only post-listen
        // AllUnreadAfterBoot recovery can restore it ahead of queued work.
        store
            .set_notification_state(&appended.message_id, "deliveredToIdleSession")
            .expect("mark pre-crash wake delivered");
        Some(appended.mailbox_id.clone())
    } else {
        None
    };

    (temp, project_root, target, mailbox_id, wait_id, run_id)
}

fn finish_active_session_turn(state: &AppState, session_id: &str) {
    let token = {
        let inner = state.inner.lock().unwrap();
        inner.sessions[inner.find_session_index(session_id).unwrap()]
            .runtime
            .runtime_token()
            .expect("active session runtime token")
    };
    state
        .finish_turn_ok_if_runtime_matches(session_id, &token)
        .expect("finish active turn");
}

fn human_send_request(text: &str) -> SendMessageRequest {
    SendMessageRequest {
        text: text.to_owned(),
        expanded_text: None,
        attachments: Vec::new(),
        source_session_id: None,
        source_mailbox: None,
    }
}

fn create_cursor_session(state: &AppState, name: &str) -> String {
    let mut inner = state.inner.lock().unwrap();
    let created = inner
        .create_session(
            Agent::Cursor,
            Some(name.to_owned()),
            state.default_workdir.clone(),
            None,
            None,
        )
        .session
        .id;
    state.commit_locked(&mut inner).unwrap();
    created
}

struct DeferResetBootMailboxFaultHook;

impl Drop for DeferResetBootMailboxFaultHook {
    fn drop(&mut self) {
        AppState::set_test_boot_mailbox_recovery_fault_hook(None);
        AppState::set_test_wake_queue_commit_fault_hook(None);
        AppState::set_test_wake_queue_mark_fault_hook(None);
    }
}

struct IdleMailboxAcpFixture {
    _temp: TestTempRoot,
    _boot: BootWaitHarness,
    state: AppState,
    target: String,
    #[cfg_attr(not(windows), allow(dead_code))]
    sender: String,
    mailbox_id: String,
    prompts: mpsc::Receiver<AcpRuntimeCommand>,
}

fn seed_idle_acp_session_with_dormant_mailbox(label: &str) -> IdleMailboxAcpFixture {
    let temp = TestTempRoot::create(label);
    let boot = boot_before_listen(temp.path());
    boot.state
        .run_post_listen_boot()
        .expect("post-listen boot completes");
    let target = create_cursor_session(&boot.state, &format!("{label}-target"));
    let sender = create_cursor_session(&boot.state, &format!("{label}-sender"));
    let (runtime, prompts) = test_acp_runtime_handle(AcpAgent::Cursor, label);
    let appended = boot
        .state
        .mailbox_store
        .append(&MailboxAppendInput {
            sender_session_id: sender.clone(),
            sender_name: "Sender".to_owned(),
            target_session_id: target.clone(),
            target_name: "Target".to_owned(),
            body: format!("{label} unread mail"),
            idempotency_key: format!("{label}-mail-1"),
            topic: Some("Topic".to_owned()),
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
                    sender_session_id: sender.clone(),
                    sender_name: "Sender".to_owned(),
                    topic: Some("Topic".to_owned()),
                    typed_test_request: false,
                }],
                MailboxWakeupRecovery::NeverWoken,
            )
            .expect("queue dormant mailbox wake")
    );
    let state = boot.state.clone();
    IdleMailboxAcpFixture {
        _temp: temp,
        _boot: boot,
        state,
        target,
        sender,
        mailbox_id: appended.mailbox_id.clone(),
        prompts,
    }
}

fn refresh_single_delegation_wait_for_session(
    state: &AppState,
    session_id: &str,
    wait_id: &str,
) -> (String, String) {
    let mut inner = state.inner.lock().unwrap();
    inner
        .delegation_waits
        .push(crate::tests::session_stop_idle_wait::seeded_delegation_wait(wait_id, session_id));
    let refresh = crate::delegations::refresh_delegation_waits_locked(&mut inner);
    assert_eq!(refresh.dispatch_parents.len(), 1);
    state.commit_locked(&mut inner).unwrap();
    let prompt_id = refresh.dispatch_parents[0].1.clone();
    let record = &inner.sessions[inner.find_session_index(session_id).unwrap()];
    let nonce = record
        .queued_prompt_durability_holds
        .get(&prompt_id)
        .expect("wait durability hold")
        .nonce
        .clone();
    (prompt_id, nonce)
}

/// Starts a synthetic in-flight `DedicatedReset` for a wait carrier in tests.
/// Captures `old_stop_generation` and `pre_reset_config` before claiming the
/// stop generation once (`claim_missing_runtime_stop(DedicatedReset)` on
/// Windows so `runtime_stop_owner` matches production), then records
/// `active_wait_carrier_dedicated_reset` after the claim clears it.
fn start_simulated_dedicated_reset(
    record: &mut SessionRecord,
    carrier_prompt_id: String,
) -> crate::runtime::process_tree::ActiveWaitCarrierDedicatedReset {
    let old_stop = record.runtime_stop_generation;
    let active_turn_generation = record.active_turn_generation;
    let operator_stop_generation = record.operator_stop_generation;
    let pause_epoch = record.auto_dispatch_pause_epoch;
    let pre_cfg = crate::runtime::process_tree::dedicated_reset_runtime_config_snapshot(record);
    #[cfg(windows)]
    let reset_stop =
        record.claim_missing_runtime_stop(crate::state::RuntimeStopOwnerKind::DedicatedReset);
    #[cfg(not(windows))]
    let reset_stop = {
        let next = old_stop.wrapping_add(1).max(1);
        record.runtime_stop_generation = next;
        record.runtime_stop_in_progress = true;
        next
    };
    let active_reset = crate::runtime::process_tree::ActiveWaitCarrierDedicatedReset {
        carrier_prompt_id,
        active_turn_generation,
        old_stop_generation: old_stop,
        reset_stop_generation: reset_stop,
        operator_stop_generation,
        pause_epoch,
        expected_post_reset_config: pre_cfg.after_runtime_retirement(),
        pre_reset_config: pre_cfg,
    };
    record.active_wait_carrier_dedicated_reset = Some(active_reset.clone());
    active_reset
}

#[test]
fn pre_boot_displaced_wait_revocation_and_mid_reset_sibling_refresh_preserve_authority() {
    // Part A: Cold-boot orphan pass and mail-completion drain must honor
    // revocation when a leading recovered mailbox displaces a carrier-bound
    // pre-boot receipted wait and the sole confirmed Human Send is cancelled,
    // while explicit operator Resume remains available and a second valid
    // confirmed Human Send keeps the wait authorized.
    {
        let (temp, _project_root, target, _mailbox_id, _wait_id, _run_id) =
            seed_persisted_boot_wait("displaced-wait-sole-send-revoke", true, false, false);
        let boot = boot_before_listen(temp.path());
        boot.state
            .load_delegation_inventory_observed(|_| {})
            .expect("load inventory");
        let (runtime, prompts) =
            test_acp_runtime_handle(AcpAgent::Cursor, "displaced-wait-sole-send-live");
        boot.state
            .install_test_acp_runtime_override(AcpAgent::Cursor, runtime);

        // 1. Pre-boot receipted wait at head bound to sole confirmed Human Send.
        let (wait_id, wait_nonce, send_id) = {
            let mut inner = boot.state.inner.lock().unwrap();
            assert!(!inner.boot_queue_predecessors_ready);
            let index = inner.find_session_index(&target).unwrap();
            let wait_record = crate::tests::session_stop_idle_wait::seeded_delegation_wait(
                "displaced-revoke-wait",
                &target,
            );
            let wait_id = crate::prompt_queue::wait_delivery::queue(
                &mut inner,
                index,
                crate::prompt_queue::wait_delivery::Source::Delegation(&wait_record),
                "Displaced receipted wait bound to sole Human Send".to_owned(),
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
                    text: "Sole Human Send behind displaced wait".to_owned(),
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
        // 2. Insert a recovered dormant mailbox wake ahead of the wait.
        boot.state.reconcile_unread_mailbox_wakeups_after_boot();
        {
            let mut inner = boot.state.inner.lock().unwrap();
            let index = inner.find_session_index(&target).unwrap();
            let record = inner.session_mut_by_index(index).unwrap();
            let mail_pos = record
                .queued_prompts
                .iter()
                .position(|q| q.source.is_mailbox())
                .expect("recovered mailbox wake queued");
            let mail = record.queued_prompts.remove(mail_pos).unwrap();
            record.queued_prompts.push_front(mail);
            sync_pending_prompts(record);
            boot.state.commit_locked(&mut inner).unwrap();
        }
        // 3. Cancel the sole confirmed Human Send while the mailbox is FIFO head.
        boot.state
            .cancel_queued_prompt(&target, &send_id)
            .expect("cancel sole Human Send behind mailbox");
        // 4. Orphan pass MUST NOT treat the revoked wait as authority to start
        //    the leading dormant mailbox.
        {
            let inner = boot.state.inner.lock().unwrap();
            let record = &inner.sessions[inner.find_session_index(&target).unwrap()];
            assert!(
                !crate::turn::queue_has_orphaned_workflow_locked(&inner, record),
                "cold-boot orphan pass must not start a leading mailbox for a wait whose sole Human Send was cancelled"
            );
        }
        let deferred = boot
            .state
            .release_boot_queue_predecessors_and_wake_continuations();
        boot.state
            .dispatch_boot_deferred_ordinary_wakes(deferred, &HashSet::new());
        assert!(
            prompts.try_recv().is_err(),
            "neither dormant mailbox nor revoked wait may start automatically"
        );
        // 5. Even after the leading mailbox runs and finishes, ordinary turn
        //    completion must STILL honor the wait's revocation.
        let started_mail = boot
            .state
            .dispatch_next_queued_turn_with_prompt(&target, true)
            .expect("explicit start of leading mailbox succeeds")
            .expect("leading mailbox started");
        let _ = deliver_turn_dispatch(&boot.state, started_mail.dispatch);
        let AcpRuntimeCommand::Prompt(_) =
            phase_sync::receive(&prompts, "explicitly started leading mailbox runs")
        else {
            panic!("expected mailbox prompt");
        };
        finish_active_session_turn(&boot.state, &target);
        // Join any async settlement task that a regression might have spawned
        // during mailbox turn completion (without stopping admission during the
        // transition itself), verify the exact preserved Pending receipt and
        // explicit-wake block, then reopen before explicit Resume.
        boot.state.persist_settlement_lifetime.stop_and_join();
        {
            let inner = boot.state.inner.lock().unwrap();
            let record = &inner.sessions[inner.find_session_index(&target).unwrap()];
            let delivery = record
                .prompt_deliveries
                .get(&wait_id)
                .expect("revoked wait receipt preserved");
            assert_eq!(
                delivery.disposition,
                crate::prompt_queue::PromptDeliveryDisposition::Pending,
                "revoked wait must remain Pending after mailbox turn completion"
            );
            assert!(
                delivery.turn_generation.is_none(),
                "revoked wait must have no turn generation after mailbox turn completion"
            );
            assert!(
                delivery.reason.is_none(),
                "revoked wait should have no failure reason"
            );
            assert!(
                crate::prompt_queue::wait_delivery::resumable_unpaused_head(record, true)
                    && !crate::prompt_queue::wait_delivery::native_wait_allows_orphan_workflow_recovery(
                        record, &wait_id
                    ),
                "revoked wait must keep requires_explicit_wake after mailbox turn completion"
            );
        }
        assert!(
            prompts.try_recv().is_err(),
            "mail turn-completion drain must still refuse the revoked wait"
        );
        boot.state.persist_settlement_lifetime.reopen();
        // 6. Explicit operator Resume (`resume_session_queue`) can still
        //    deliver the preserved revoked wait once via its write-ahead handoff.
        boot.state
            .resume_session_queue(&target)
            .expect("explicit Resume succeeds for revoked wait");
        let AcpRuntimeCommand::Prompt(wait_turn) =
            phase_sync::receive(&prompts, "explicit Resume delivers revoked wait once")
        else {
            panic!("expected wait prompt");
        };
        assert!(
            wait_turn
                .prompt
                .contains("Displaced receipted wait bound to sole Human Send")
        );
        finish_active_session_turn(&boot.state, &target);
        boot.state.shutdown_persist_blocking();
    }

    // Part B (Control): When a second valid confirmed Human Send remains
    // queued behind a displaced wait, cancelling the first Human Send does NOT
    // revoke the wait.
    {
        let (temp, _project_root, target, _mailbox_id, _wait_id, _run_id) =
            seed_persisted_boot_wait("displaced-wait-two-sends-control", true, false, false);
        let boot = boot_before_listen(temp.path());
        boot.state
            .load_delegation_inventory_observed(|_| {})
            .expect("load inventory");
        let (wait_id, wait_nonce, send_1_id) = {
            let mut inner = boot.state.inner.lock().unwrap();
            let index = inner.find_session_index(&target).unwrap();
            let wait_record = crate::tests::session_stop_idle_wait::seeded_delegation_wait(
                "displaced-two-sends-wait",
                &target,
            );
            let wait_id = crate::prompt_queue::wait_delivery::queue(
                &mut inner,
                index,
                crate::prompt_queue::wait_delivery::Source::Delegation(&wait_record),
                "Displaced receipted wait with two Human Sends".to_owned(),
            )
            .expect("wait queued");
            let send_1_id = inner.next_message_id();
            let send_2_id = inner.next_message_id();
            let record = inner.session_mut_by_index(index).unwrap();
            queue_prompt_on_record_with_source(
                record,
                PendingPrompt {
                    engram_interrupted: false,
                    is_engram_retained: false,
                    attachments: Vec::new(),
                    id: send_1_id.clone(),
                    timestamp: stamp_now(),
                    text: "First confirmed Human Send".to_owned(),
                    expanded_text: None,
                    source: None,
                },
                Vec::new(),
                QueuedPromptSource::Human,
            );
            let send_1_intent =
                crate::prompt_queue::receipted_prompt_intent(record.queued_prompts.back().unwrap());
            queue_prompt_on_record_with_source(
                record,
                PendingPrompt {
                    engram_interrupted: false,
                    is_engram_retained: false,
                    attachments: Vec::new(),
                    id: send_2_id.clone(),
                    timestamp: stamp_now(),
                    text: "Second confirmed Human Send".to_owned(),
                    expanded_text: None,
                    source: None,
                },
                Vec::new(),
                QueuedPromptSource::Human,
            );
            let send_2_intent =
                crate::prompt_queue::receipted_prompt_intent(record.queued_prompts.back().unwrap());
            let mut owner = crate::prompt_queue::QueuedTurnOwner::capture(record).unwrap();
            owner
                .required_carriers
                .insert(send_1_id.clone(), send_1_intent);
            owner
                .required_carriers
                .insert(send_2_id.clone(), send_2_intent);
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
            (wait_id, wait_nonce, send_1_id)
        };
        boot.state
            .settle_queued_prompt_durability(&target, &wait_id, &wait_nonce, Ok(()));
        boot.state.reconcile_unread_mailbox_wakeups_after_boot();
        {
            let mut inner = boot.state.inner.lock().unwrap();
            let index = inner.find_session_index(&target).unwrap();
            let record = inner.session_mut_by_index(index).unwrap();
            let mail_pos = record
                .queued_prompts
                .iter()
                .position(|q| q.source.is_mailbox())
                .expect("recovered mailbox wake queued");
            let mail = record.queued_prompts.remove(mail_pos).unwrap();
            record.queued_prompts.push_front(mail);
            sync_pending_prompts(record);
            boot.state.commit_locked(&mut inner).unwrap();
        }
        boot.state
            .cancel_queued_prompt(&target, &send_1_id)
            .expect("cancel first of two Human Sends");
        {
            let inner = boot.state.inner.lock().unwrap();
            let record = &inner.sessions[inner.find_session_index(&target).unwrap()];
            assert!(
                crate::turn::queue_has_orphaned_workflow_locked(&inner, record),
                "wait with a surviving second confirmed Human Send must stay authorized"
            );
        }
        boot.state.shutdown_persist_blocking();
    }

    // Part C: A separate refresh discovering B while A's exact active reset is
    // in flight binds B to A's reset generation and config; after A is
    // cancelled and B ACKs mid-reset, B stays parked without dropping its
    // target, and retirement promotes B once.
    {
        let temp = TestTempRoot::create("mid-reset-separate-refresh-b-park");
        let boot = boot_before_listen(temp.path());
        boot.state
            .run_post_listen_boot()
            .expect("post-listen boot completes");
        let target = create_cursor_session(&boot.state, "mid-reset-b-parent");
        let (wait_a_id, wait_b_id, nonce_b, active_reset, a_token) = {
            let mut inner = boot.state.inner.lock().unwrap();
            let index = inner.find_session_index(&target).unwrap();
            let wait_a_rec = crate::tests::session_stop_idle_wait::seeded_delegation_wait(
                "mid-reset-a",
                &target,
            );
            let wait_a_id = crate::prompt_queue::wait_delivery::queue(
                &mut inner,
                index,
                crate::prompt_queue::wait_delivery::Source::Delegation(&wait_a_rec),
                "Predecessor wait A resetting".to_owned(),
            )
            .expect("wait A queued");
            let a_token = inner.claim_in_flight_wait_behind_predecessor_wake(&wait_a_id);
            let active_reset = {
                let record = inner.session_mut_by_index(index).unwrap();
                start_simulated_dedicated_reset(record, wait_a_id.clone())
            };
            // Separate refresh discovers B while A's reset is already in flight.
            let wait_b_rec = crate::tests::session_stop_idle_wait::seeded_delegation_wait(
                "mid-reset-b",
                &target,
            );
            let mut batch = crate::delegations::WaitRefreshBatchState::new();
            let mut rows = Vec::new();
            let queued_b = crate::delegations::queue_native_wait_resume_in_batch_locked(
                &mut inner,
                &target,
                "Mid-reset sibling wait B".to_owned(),
                crate::prompt_queue::wait_delivery::Source::Delegation(&wait_b_rec),
                &mut rows,
                &mut batch,
                false,
            );
            batch.finish(&mut inner);
            assert!(queued_b.prompt_queued);
            let wait_b_id = rows.pop().unwrap().1;
            let nonce_b = inner.sessions[index]
                .queued_prompt_durability_holds
                .get(&wait_b_id)
                .unwrap()
                .nonce
                .clone();
            boot.state.commit_locked(&mut inner).unwrap();
            (wait_a_id, wait_b_id, nonce_b, active_reset, a_token)
        };
        let _a_guard = boot
            .state
            .in_flight_wait_behind_predecessor_guard(&wait_a_id, a_token);
        // Cancel A while reset is still in flight, then ACK B before cleanup ends.
        boot.state
            .cancel_queued_prompt(&target, &wait_a_id)
            .expect("cancel A mid-reset");
        boot.state
            .settle_queued_prompt_durability(&target, &wait_b_id, &nonce_b, Ok(()));
        {
            let mut inner = boot.state.inner.lock().unwrap();
            assert!(
                inner.wait_behind_predecessor_wakes.contains_key(&wait_b_id),
                "mid-reset discovered B must stay parked across ACK while A's exact reset is in flight"
            );
            let index = inner.find_session_index(&target).unwrap();
            let record = inner.session_mut_by_index(index).unwrap();
            record.clear_runtime_stop();
            assert!(
                crate::runtime::process_tree::promote_single_linked_wait_sibling_after_completed_reset_locked(
                    &mut inner,
                    index,
                    &active_reset,
                ),
                "retirement must promote mid-reset discovered B once"
            );
            let claimed =
                crate::prompt_queue::take_ready_wait_behind_predecessor_target_after_removal_locked(
                    &mut inner, &target, &wait_a_id,
                );
            assert!(
                claimed
                    .as_ref()
                    .is_some_and(|(t, _, _)| t.prompt_id == wait_b_id),
                "after retirement, single eligible B must be claimed once"
            );
            if let Some((t, _, tok)) = claimed {
                inner.release_in_flight_wait_behind_predecessor_wake(&t.prompt_id, tok);
            }
        }
        boot.state.shutdown_persist_blocking();
    }

    // Part D (Controls for mid-reset sibling B):
    // 1. If runtime config changes mid-reset BEFORE B registers, B must NOT
    //    synthesize a matching config proof or promote at retirement.
    // 2. If B is discovered mid-reset under matching config, A is cancelled,
    //    and B's durability ACK arrives LATE (after A's retirement already ran),
    //    B still delivers ONCE.
    {
        let temp = TestTempRoot::create("mid-reset-b-config-change-refused");
        let boot = boot_before_listen(temp.path());
        boot.state
            .run_post_listen_boot()
            .expect("post-listen boot completes");
        let target = create_cursor_session(&boot.state, "mid-reset-b-cfg-parent");
        let (wait_a_id, wait_b_id, nonce_b, active_reset, a_token) = {
            let mut inner = boot.state.inner.lock().unwrap();
            let index = inner.find_session_index(&target).unwrap();
            let wait_a_rec = crate::tests::session_stop_idle_wait::seeded_delegation_wait(
                "mid-reset-cfg-a",
                &target,
            );
            let wait_a_id = crate::prompt_queue::wait_delivery::queue(
                &mut inner,
                index,
                crate::prompt_queue::wait_delivery::Source::Delegation(&wait_a_rec),
                "Predecessor wait A before config change".to_owned(),
            )
            .expect("wait A queued");
            let a_token = inner.claim_in_flight_wait_behind_predecessor_wake(&wait_a_id);
            let active_reset = {
                let record = inner.session_mut_by_index(index).unwrap();
                let active_reset = start_simulated_dedicated_reset(record, wait_a_id.clone());
                // Mutate dispatch-controlling config BEFORE B registers.
                record.session.kimi_mode = Some(crate::wire::KimiMode::Plan);
                active_reset
            };
            let wait_b_rec = crate::tests::session_stop_idle_wait::seeded_delegation_wait(
                "mid-reset-cfg-b",
                &target,
            );
            let mut batch = crate::delegations::WaitRefreshBatchState::new();
            let mut rows = Vec::new();
            let queued_b = crate::delegations::queue_native_wait_resume_in_batch_locked(
                &mut inner,
                &target,
                "Mid-reset sibling B after config change".to_owned(),
                crate::prompt_queue::wait_delivery::Source::Delegation(&wait_b_rec),
                &mut rows,
                &mut batch,
                false,
            );
            batch.finish(&mut inner);
            assert!(queued_b.prompt_queued);
            let wait_b_id = rows.pop().unwrap().1;
            let nonce_b = inner.sessions[index]
                .queued_prompt_durability_holds
                .get(&wait_b_id)
                .unwrap()
                .nonce
                .clone();
            boot.state.commit_locked(&mut inner).unwrap();
            (wait_a_id, wait_b_id, nonce_b, active_reset, a_token)
        };
        let _a_guard = boot
            .state
            .in_flight_wait_behind_predecessor_guard(&wait_a_id, a_token);
        boot.state
            .cancel_queued_prompt(&target, &wait_a_id)
            .expect("cancel A");
        boot.state
            .settle_queued_prompt_durability(&target, &wait_b_id, &nonce_b, Ok(()));
        {
            let mut inner = boot.state.inner.lock().unwrap();
            let index = inner.find_session_index(&target).unwrap();
            let record = inner.session_mut_by_index(index).unwrap();
            record.clear_runtime_stop();
            assert!(
                !crate::runtime::process_tree::promote_single_linked_wait_sibling_after_completed_reset_locked(
                    &mut inner,
                    index,
                    &active_reset,
                ),
                "mid-reset config change must prevent sibling B promotion at retirement"
            );
            assert!(
                !inner.wait_behind_predecessor_wakes.contains_key(&wait_b_id),
                "diverged mid-reset sibling must not retain a runnable wake target"
            );
        }
        boot.state.shutdown_persist_blocking();
    }

    {
        let temp = TestTempRoot::create("mid-reset-b-late-ack-once");
        let boot = boot_before_listen(temp.path());
        boot.state
            .run_post_listen_boot()
            .expect("post-listen boot completes");
        let target = create_cursor_session(&boot.state, "mid-reset-b-late-parent");
        let (runtime, prompts) = test_acp_runtime_handle(AcpAgent::Cursor, "mid-reset-b-late-next");
        boot.state
            .install_test_acp_runtime_override(AcpAgent::Cursor, runtime);
        let (wait_a_id, wait_b_id, nonce_b, active_reset, a_token) = {
            let mut inner = boot.state.inner.lock().unwrap();
            let index = inner.find_session_index(&target).unwrap();
            let wait_a_rec = crate::tests::session_stop_idle_wait::seeded_delegation_wait(
                "mid-reset-late-a",
                &target,
            );
            let wait_a_id = crate::prompt_queue::wait_delivery::queue(
                &mut inner,
                index,
                crate::prompt_queue::wait_delivery::Source::Delegation(&wait_a_rec),
                "Predecessor wait A before late ACK".to_owned(),
            )
            .expect("wait A queued");
            let a_token = inner.claim_in_flight_wait_behind_predecessor_wake(&wait_a_id);
            let active_reset = {
                let record = inner.session_mut_by_index(index).unwrap();
                start_simulated_dedicated_reset(record, wait_a_id.clone())
            };
            let wait_b_rec = crate::tests::session_stop_idle_wait::seeded_delegation_wait(
                "mid-reset-late-b",
                &target,
            );
            let mut batch = crate::delegations::WaitRefreshBatchState::new();
            let mut rows = Vec::new();
            let queued_b = crate::delegations::queue_native_wait_resume_in_batch_locked(
                &mut inner,
                &target,
                "Mid-reset sibling wait B late ACK".to_owned(),
                crate::prompt_queue::wait_delivery::Source::Delegation(&wait_b_rec),
                &mut rows,
                &mut batch,
                false,
            );
            batch.finish(&mut inner);
            assert!(queued_b.prompt_queued);
            let wait_b_id = rows.pop().unwrap().1;
            let nonce_b = inner.sessions[index]
                .queued_prompt_durability_holds
                .get(&wait_b_id)
                .unwrap()
                .nonce
                .clone();
            boot.state.commit_locked(&mut inner).unwrap();
            (wait_a_id, wait_b_id, nonce_b, active_reset, a_token)
        };
        let _a_guard = boot
            .state
            .in_flight_wait_behind_predecessor_guard(&wait_a_id, a_token);
        boot.state
            .cancel_queued_prompt(&target, &wait_a_id)
            .expect("cancel A before retirement");
        // Retire A's reset BEFORE B's durability ACK arrives.
        {
            let mut inner = boot.state.inner.lock().unwrap();
            let index = inner.find_session_index(&target).unwrap();
            let record = inner.session_mut_by_index(index).unwrap();
            record.clear_runtime_stop();
            assert!(
                crate::runtime::process_tree::promote_single_linked_wait_sibling_after_completed_reset_locked(
                    &mut inner,
                    index,
                    &active_reset,
                ),
                "retirement promotes unacked mid-reset sibling B for late ACK"
            );
        }
        assert!(
            prompts.try_recv().is_err(),
            "unacked B must not start before its durability ACK"
        );
        // Late ACK of B arrives after retirement -> B starts ONCE.
        boot.state
            .settle_queued_prompt_durability(&target, &wait_b_id, &nonce_b, Ok(()));
        let AcpRuntimeCommand::Prompt(wait_b_turn) = phase_sync::receive(
            &prompts,
            "late ACK of mid-reset sibling B delivers once after retirement",
        ) else {
            panic!("expected wait B prompt");
        };
        assert!(
            wait_b_turn
                .prompt
                .contains("Mid-reset sibling wait B late ACK")
        );
        finish_active_session_turn(&boot.state, &target);
        assert!(prompts.try_recv().is_err());
        boot.state.shutdown_persist_blocking();
    }
}

#[test]
fn restored_promoted_revocation_displaced_alt_send_and_pending_withdrawal_reset_retirement() {
    // Part A (restored promoted wait head sole-carrier cancel): A shutdown-restored
    // promoted wait head (`promoted_message_index: Some(0)`, proven unsent via
    // `Pending` + `turn_generation: None` + `!federation_handoff_started` +
    // `Untracked` + acknowledged hold matching content) holds a carrier-bound
    // Human Send grant. Cancelling that sole Send MUST persist
    // `requires_explicit_wake = true` in Cancel's write, refuse automatic/empty-
    // carrier activation, and never touch a sent/unknown promoted row.
    {
        let temp = TestTempRoot::create("restored-promoted-sole-carrier-revoke");
        let boot = boot_before_listen(temp.path());
        boot.state
            .run_post_listen_boot()
            .expect("post-listen boot completes");
        let target = create_cursor_session(&boot.state, "restored-promoted-parent");
        let (wait_id, send_id, restored_owner) = {
            let mut inner = boot.state.inner.lock().unwrap();
            let index = inner.find_session_index(&target).unwrap();
            let wait_rec = crate::tests::session_stop_idle_wait::seeded_delegation_wait(
                "restored-promoted-wait",
                &target,
            );
            let wait_id = crate::prompt_queue::wait_delivery::queue(
                &mut inner,
                index,
                crate::prompt_queue::wait_delivery::Source::Delegation(&wait_rec),
                "Restored promoted wait head".to_owned(),
            )
            .expect("wait queued");
            let send_id = inner.next_message_id();
            let record = inner.session_mut_by_index(index).unwrap();
            // Simulate host shutdown restoring an already-promoted, proven-unsent
            // wait head (`selection.rs::promoted_entry_is_proven_unsent`), plus a
            // confirmed Human Send queued behind it.
            let wait_pos = record
                .queued_prompts
                .iter()
                .position(|q| q.pending_prompt.id == wait_id)
                .unwrap();
            record.queued_prompts[wait_pos].promoted_message_index = Some(0);
            let restored_content = crate::prompt_queue::queued_prompt_durability_content(
                &record.queued_prompts[wait_pos],
            );
            if let Some(hold) = record.queued_prompt_durability_holds.get_mut(&wait_id) {
                hold.content = restored_content;
                hold.acknowledged = true;
                hold.failure = None;
            }
            if let Some(delivery) = record.prompt_deliveries.get_mut(&wait_id) {
                delivery.disposition = crate::prompt_queue::PromptDeliveryDisposition::Pending;
                delivery.turn_generation = None;
                delivery.federation_handoff_started = false;
                delivery.runtime_write = crate::prompt_queue::PromptRuntimeWrite::Untracked;
            }
            queue_prompt_on_record_with_source(
                record,
                PendingPrompt {
                    engram_interrupted: false,
                    is_engram_retained: false,
                    attachments: Vec::new(),
                    id: send_id.clone(),
                    timestamp: stamp_now(),
                    text: "Sole Human Send on restored promoted wait".to_owned(),
                    expanded_text: None,
                    source: None,
                },
                Vec::new(),
                QueuedPromptSource::Human,
            );
            let send_intent = crate::prompt_queue::receipted_prompt_intent(
                record
                    .queued_prompts
                    .iter()
                    .find(|q| q.pending_prompt.id == send_id)
                    .unwrap(),
            );
            let mut restored_owner = crate::prompt_queue::QueuedTurnOwner::capture(record)
                .expect("capture restored promoted wait head");
            assert_eq!(restored_owner.prompt_id, wait_id);
            assert_eq!(restored_owner.promoted_message_index, Some(0));
            restored_owner
                .required_carriers
                .insert(send_id.clone(), send_intent);
            sync_pending_prompts(record);
            boot.state.commit_locked(&mut inner).unwrap();
            (wait_id, send_id, restored_owner)
        };
        // Begin the real write-ahead handoff owned by the sole Human Send H on
        // the shutdown-restored promoted wait head (stays HandingOff with
        // `turn_generation: None` until write-ahead settles).
        let started = boot
            .state
            .start_next_queued_turn_off_lock_for_owner(
                &target,
                false,
                false,
                Some(crate::turn::QueuedDrainOwner::Activation(restored_owner)),
            )
            .expect("begin write-ahead on restored promoted wait head");
        assert!(
            started.is_none(),
            "write-ahead gate must hold until write-ahead persistence acknowledges"
        );
        {
            let inner = boot.state.inner.lock().unwrap();
            let record = &inner.sessions[inner.find_session_index(&target).unwrap()];
            let delivery = record.prompt_deliveries.get(&wait_id).unwrap();
            assert_eq!(
                delivery.disposition,
                crate::prompt_queue::PromptDeliveryDisposition::HandingOff
            );
            assert!(delivery.turn_generation.is_none());
            assert!(
                crate::prompt_queue::wait_delivery::native_wait_allows_orphan_workflow_recovery(
                    record, &wait_id
                ),
                "before cancelling H, requires_explicit_wake must be false"
            );
        }

        boot.state
            .cancel_queued_prompt(&target, &send_id)
            .expect("cancel sole Human Send on restored promoted wait");
        {
            let inner = boot.state.inner.lock().unwrap();
            let record = &inner.sessions[inner.find_session_index(&target).unwrap()];
            let delivery = record.prompt_deliveries.get(&wait_id).unwrap();
            let serialized = serde_json::to_value(delivery).unwrap();
            assert_eq!(
                serialized["waitResume"]["requiresExplicitWake"],
                serde_json::json!(true),
                "cancelling sole Send on a restored promoted wait head must persist requires_explicit_wake"
            );
            assert!(
                !crate::prompt_queue::wait_delivery::native_wait_allows_orphan_workflow_recovery(
                    record, &wait_id
                ),
                "revoked restored promoted wait head must refuse orphan workflow recovery"
            );
        }

        // Control: a bound promoted wait row marked Ambiguous must never be
        // revoked, mutated, or retried when its sole confirmed Send is cancelled.
        let (unknown_wait_id, ctrl_send_id, ctrl_owner) = {
            let mut inner = boot.state.inner.lock().unwrap();
            let index = inner.find_session_index(&target).unwrap();
            // Clear the earlier wait so the ambiguous control starts as the sole
            // bound promoted head with its own real open attempt and carrier.
            let record = inner.session_mut_by_index(index).unwrap();
            record.queued_prompts.clear();
            sync_pending_prompts(record);
            let wait_rec = crate::tests::session_stop_idle_wait::seeded_delegation_wait(
                "unknown-promoted-wait",
                &target,
            );
            let unknown_wait_id = crate::prompt_queue::wait_delivery::queue(
                &mut inner,
                index,
                crate::prompt_queue::wait_delivery::Source::Delegation(&wait_rec),
                "Unknown promoted wait".to_owned(),
            )
            .expect("wait queued");
            let ctrl_send_id = inner.next_message_id();
            let record = inner.session_mut_by_index(index).unwrap();
            let pos = record
                .queued_prompts
                .iter()
                .position(|q| q.pending_prompt.id == unknown_wait_id)
                .unwrap();
            record.queued_prompts[pos].promoted_message_index = Some(1);
            let restored_content =
                crate::prompt_queue::queued_prompt_durability_content(&record.queued_prompts[pos]);
            if let Some(hold) = record
                .queued_prompt_durability_holds
                .get_mut(&unknown_wait_id)
            {
                hold.content = restored_content;
                hold.acknowledged = true;
                hold.failure = None;
            }
            if let Some(delivery) = record.prompt_deliveries.get_mut(&unknown_wait_id) {
                delivery.disposition = crate::prompt_queue::PromptDeliveryDisposition::Pending;
                delivery.turn_generation = None;
                delivery.federation_handoff_started = false;
                delivery.runtime_write = crate::prompt_queue::PromptRuntimeWrite::Untracked;
            }
            queue_prompt_on_record_with_source(
                record,
                PendingPrompt {
                    engram_interrupted: false,
                    is_engram_retained: false,
                    attachments: Vec::new(),
                    id: ctrl_send_id.clone(),
                    timestamp: stamp_now(),
                    text: "Control send for unknown promoted row".to_owned(),
                    expanded_text: None,
                    source: None,
                },
                Vec::new(),
                QueuedPromptSource::Human,
            );
            let ctrl_send_intent = crate::prompt_queue::receipted_prompt_intent(
                record
                    .queued_prompts
                    .iter()
                    .find(|q| q.pending_prompt.id == ctrl_send_id)
                    .unwrap(),
            );
            let mut ctrl_owner = crate::prompt_queue::QueuedTurnOwner::capture(record)
                .expect("capture promoted control wait head");
            assert_eq!(ctrl_owner.prompt_id, unknown_wait_id);
            ctrl_owner
                .required_carriers
                .insert(ctrl_send_id.clone(), ctrl_send_intent);
            sync_pending_prompts(record);
            boot.state.commit_locked(&mut inner).unwrap();
            (unknown_wait_id, ctrl_send_id, ctrl_owner)
        };
        // Bind `ctrl_send_id` as the real sole carrier of the open write-ahead
        // attempt BEFORE marking the receipt Ambiguous.
        let ctrl_started = boot
            .state
            .start_next_queued_turn_off_lock_for_owner(
                &target,
                false,
                false,
                Some(crate::turn::QueuedDrainOwner::Activation(ctrl_owner)),
            )
            .expect("bind real sole carrier on promoted control wait");
        assert!(ctrl_started.is_none());
        let (attempt_before_ambiguous, release_before_ambiguous) = {
            let mut inner = boot.state.inner.lock().unwrap();
            let index = inner.find_session_index(&target).unwrap();
            let record = inner.session_mut_by_index(index).unwrap();
            assert!(
                crate::prompt_queue::wait_delivery::has_live_unsent_attempt_activation(
                    record,
                    &unknown_wait_id
                ),
                "before Ambiguous, ctrl_send_id must back a real open attempt"
            );
            let (release_before, carriers_before, _stop_gen, requires_explicit_before) =
                crate::prompt_queue::wait_delivery::test_wait_attempt_state(
                    record,
                    &unknown_wait_id,
                )
                .expect("bound promoted control wait must have live attempt");
            assert_eq!(
                carriers_before,
                vec![ctrl_send_id.clone()],
                "ctrl_send_id must be the sole confirmed carrier of the open attempt before Ambiguous"
            );
            assert!(!requires_explicit_before);
            let delivery = record.prompt_deliveries.get_mut(&unknown_wait_id).unwrap();
            let attempt = delivery.attempt;
            delivery.disposition = crate::prompt_queue::PromptDeliveryDisposition::Ambiguous;
            boot.state.commit_locked(&mut inner).unwrap();
            (attempt, release_before)
        };
        boot.state
            .cancel_queued_prompt(&target, &ctrl_send_id)
            .expect("cancel control send");
        {
            let inner = boot.state.inner.lock().unwrap();
            let record = &inner.sessions[inner.find_session_index(&target).unwrap()];
            let delivery = record.prompt_deliveries.get(&unknown_wait_id).unwrap();
            assert_eq!(
                delivery.disposition,
                crate::prompt_queue::PromptDeliveryDisposition::Ambiguous
            );
            assert_eq!(
                delivery.attempt, attempt_before_ambiguous,
                "cancelling sole Send on an Ambiguous promoted row must not retry it"
            );
            let (release_after, carriers_after, _stop_gen, requires_explicit_after) =
                crate::prompt_queue::wait_delivery::test_wait_attempt_state(
                    record,
                    &unknown_wait_id,
                )
                .expect("Ambiguous promoted control wait must keep its live attempt untouched");
            assert_eq!(
                release_after, release_before_ambiguous,
                "cancelling sole Send on an Ambiguous promoted row must leave release state unchanged"
            );
            assert_eq!(
                carriers_after,
                vec![ctrl_send_id.clone()],
                "cancelling sole Send on an Ambiguous promoted row must not revoke the attempt grant"
            );
            assert!(
                !requires_explicit_after,
                "cancelling sole Send on an Ambiguous promoted row must not set requires_explicit_wake"
            );
        }
        boot.state.shutdown_persist_blocking();
    }

    // Part B (attached idle displaced ReceiptedWait + alternate Send 2): Send 1
    // owns wait W's row ACK (deferred across boot), Send 2 joins the live open
    // release via `bind_fresh_send`, recovered mailbox M sits ahead of W, and
    // Send 1 is cancelled -> boot replay resolves live Send 2 from the exact
    // open attempt/grant and delivers M once, then W once, then Send 2 once.
    // Control: cancelling Send 2 after capture invalidates the attempt and starts nothing.
    for cancel_send_2_after_capture in [false, true] {
        let label = if cancel_send_2_after_capture {
            "displaced-alt-send-cancel-both"
        } else {
            "displaced-alt-send-survives"
        };
        let (temp, _project_root, target, mailbox_id, _wait_id, _run_id) =
            seed_persisted_boot_wait(label, true, false, false);
        let mailbox_id = mailbox_id.expect("unread mailbox seeded");
        let boot = boot_before_listen(temp.path());
        let (runtime, prompts) = test_acp_runtime_handle(AcpAgent::Cursor, label);
        boot.state
            .install_test_acp_runtime_override(AcpAgent::Cursor, runtime.clone());
        boot.state
            .load_delegation_inventory_observed(|_| {})
            .expect("load inventory");

        let (wait_id, wait_nonce, send_1_id, send_2_id) = {
            let mut inner = boot.state.inner.lock().unwrap();
            let index = inner.find_session_index(&target).unwrap();
            inner.sessions[index].runtime = SessionRuntime::Acp(runtime);
            inner.sessions[index].session.status = SessionStatus::Idle;
            let wait_record =
                crate::tests::session_stop_idle_wait::seeded_delegation_wait(label, &target);
            let wait_id = crate::prompt_queue::wait_delivery::queue(
                &mut inner,
                index,
                crate::prompt_queue::wait_delivery::Source::Delegation(&wait_record),
                format!("Displaced receipted wait {label}"),
            )
            .expect("wait queued");
            let send_1_id = inner.next_message_id();
            let send_2_id = inner.next_message_id();
            let record = inner.session_mut_by_index(index).unwrap();
            let wait_nonce = record
                .queued_prompt_durability_holds
                .get(&wait_id)
                .unwrap()
                .nonce
                .clone();
            queue_prompt_on_record_with_source(
                record,
                PendingPrompt {
                    engram_interrupted: false,
                    is_engram_retained: false,
                    attachments: Vec::new(),
                    id: send_1_id.clone(),
                    timestamp: stamp_now(),
                    text: "First confirmed Human Send".to_owned(),
                    expanded_text: None,
                    source: None,
                },
                Vec::new(),
                QueuedPromptSource::Human,
            );
            let send_1_intent = crate::prompt_queue::receipted_prompt_intent(
                record
                    .queued_prompts
                    .iter()
                    .find(|q| q.pending_prompt.id == send_1_id)
                    .unwrap(),
            );
            let mut send_1_owner =
                crate::prompt_queue::QueuedTurnOwner::capture(record).expect("capture wait head");
            send_1_owner
                .required_carriers
                .insert(send_1_id.clone(), send_1_intent);
            assert!(
                crate::prompt_queue::wait_delivery::activate_held_head(record, &send_1_owner),
                "Send 1 activates held wait head"
            );
            sync_pending_prompts(record);
            boot.state.commit_locked(&mut inner).unwrap();
            (wait_id, wait_nonce, send_1_id, send_2_id)
        };

        boot.state
            .settle_queued_prompt_durability(&target, &wait_id, &wait_nonce, Ok(()));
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
                    id: send_2_id.clone(),
                    timestamp: stamp_now(),
                    text: "Second confirmed Human Send".to_owned(),
                    expanded_text: None,
                    source: None,
                },
                Vec::new(),
                QueuedPromptSource::Human,
            );
            let send_2_intent = crate::prompt_queue::receipted_prompt_intent(
                record
                    .queued_prompts
                    .iter()
                    .find(|q| q.pending_prompt.id == send_2_id)
                    .unwrap(),
            );
            let mut send_2_owner =
                crate::prompt_queue::QueuedTurnOwner::capture(record).expect("capture wait head");
            send_2_owner
                .required_carriers
                .insert(send_2_id.clone(), send_2_intent);
            assert!(
                crate::prompt_queue::wait_delivery::bind_fresh_send(record, &send_2_owner),
                "Send 2 joins live open release via bind_fresh_send"
            );
            let mail_id = inner.next_message_id();
            let record = inner.session_mut_by_index(index).unwrap();
            queue_prompt_on_record_with_source(
                record,
                PendingPrompt {
                    engram_interrupted: false,
                    is_engram_retained: false,
                    attachments: Vec::new(),
                    id: mail_id.clone(),
                    timestamp: stamp_now(),
                    text: format!("Recovered leading mailbox `{mailbox_id}`"),
                    expanded_text: None,
                    source: None,
                },
                Vec::new(),
                QueuedPromptSource::Mailbox,
            );
            let mail = record.queued_prompts.pop_back().unwrap();
            record.queued_prompts.push_front(mail);
            sync_pending_prompts(record);
            boot.state.commit_locked(&mut inner).unwrap();
        }
        boot.state
            .cancel_queued_prompt(&target, &send_1_id)
            .expect("cancel Send 1");

        if cancel_send_2_after_capture {
            let state_hook = boot.state.clone();
            let target_hook = target.clone();
            let send_2_hook = send_2_id.clone();
            crate::turn::TEST_CARRIER_BOUND_WAKE_AFTER_CAPTURE.with(|slot| {
                *slot.borrow_mut() = Some(Arc::new(move || {
                    state_hook
                        .cancel_queued_prompt(&target_hook, &send_2_hook)
                        .expect("cancel Send 2 after capture");
                }));
            });
        }
        let deferred = boot
            .state
            .release_boot_queue_predecessors_and_wake_continuations();
        boot.state
            .dispatch_boot_deferred_ordinary_wakes(deferred, &HashSet::new());
        if cancel_send_2_after_capture {
            boot.state.persist_settlement_lifetime.stop_and_join();
            assert!(
                prompts.try_recv().is_err(),
                "cancelling last surviving carrier Send 2 after capture must invalidate displaced replay"
            );
            boot.state.persist_settlement_lifetime.reopen();
            boot.state.shutdown_persist_blocking();
            continue;
        }

        let AcpRuntimeCommand::Prompt(mail_turn) = phase_sync::receive(
            &prompts,
            "displaced ReceiptedWait with live alternate Send 2 must start leading mailbox M once",
        ) else {
            panic!("expected leading mailbox prompt");
        };
        assert!(mail_turn.prompt.contains(&mailbox_id));
        finish_active_session_turn(&boot.state, &target);

        let AcpRuntimeCommand::Prompt(wait_turn) =
            phase_sync::receive(&prompts, "after M completes, wait W must start once")
        else {
            panic!("expected wait prompt second");
        };
        assert!(wait_turn.prompt.contains(label));
        finish_active_session_turn(&boot.state, &target);

        let AcpRuntimeCommand::Prompt(send_2_turn) =
            phase_sync::receive(&prompts, "after W completes, surviving Send 2 starts once")
        else {
            panic!("expected Send 2 prompt third");
        };
        assert!(send_2_turn.prompt.contains("Second confirmed Human Send"));
        finish_active_session_turn(&boot.state, &target);
        assert!(prompts.try_recv().is_err());
        boot.state.shutdown_persist_blocking();
    }

    // Part C (retirement before A's withdrawal confirmation settles):
    // Tested for BOTH ACK-before-retire AND ACK-last orders, plus failed-withdrawal
    // control and repeat late-ACK control.
    for (ack_last, fail_withdrawal) in [(false, false), (true, false), (false, true)] {
        let mode = match (ack_last, fail_withdrawal) {
            (false, false) => "ack-before-retire-ok",
            (true, false) => "ack-last-ok",
            (false, true) => "ack-before-retire-failed",
            (true, true) => unreachable!(),
        };
        let temp = TestTempRoot::create(&format!("mid-reset-pending-withdrawal-{mode}"));
        let boot = boot_before_listen(temp.path());
        boot.state
            .run_post_listen_boot()
            .expect("post-listen boot completes");
        let target = create_cursor_session(&boot.state, &format!("mid-reset-pw-parent-{mode}"));
        let (runtime, prompts) =
            test_acp_runtime_handle(AcpAgent::Cursor, &format!("mid-reset-pw-rt-{mode}"));
        boot.state
            .install_test_acp_runtime_override(AcpAgent::Cursor, runtime);

        let (wait_a_id, wait_b_id, nonce_b, active_reset, a_token) = {
            let mut inner = boot.state.inner.lock().unwrap();
            let index = inner.find_session_index(&target).unwrap();
            let wait_a_rec = crate::tests::session_stop_idle_wait::seeded_delegation_wait(
                &format!("mid-reset-pw-a-{mode}"),
                &target,
            );
            let wait_a_id = crate::prompt_queue::wait_delivery::queue(
                &mut inner,
                index,
                crate::prompt_queue::wait_delivery::Source::Delegation(&wait_a_rec),
                format!("Predecessor wait A ({mode})"),
            )
            .expect("wait A queued");
            let a_token = inner.claim_in_flight_wait_behind_predecessor_wake(&wait_a_id);
            let active_reset = {
                let record = inner.session_mut_by_index(index).unwrap();
                start_simulated_dedicated_reset(record, wait_a_id.clone())
            };
            let wait_b_rec = crate::tests::session_stop_idle_wait::seeded_delegation_wait(
                &format!("mid-reset-pw-b-{mode}"),
                &target,
            );
            let mut batch = crate::delegations::WaitRefreshBatchState::new();
            let mut rows = Vec::new();
            let queued_b = crate::delegations::queue_native_wait_resume_in_batch_locked(
                &mut inner,
                &target,
                format!("Mid-reset sibling B ({mode})"),
                crate::prompt_queue::wait_delivery::Source::Delegation(&wait_b_rec),
                &mut rows,
                &mut batch,
                false,
            );
            batch.finish(&mut inner);
            assert!(queued_b.prompt_queued);
            let wait_b_id = rows.pop().unwrap().1;
            let nonce_b = inner.sessions[index]
                .queued_prompt_durability_holds
                .get(&wait_b_id)
                .unwrap()
                .nonce
                .clone();
            boot.state.commit_locked(&mut inner).unwrap();
            (wait_a_id, wait_b_id, nonce_b, active_reset, a_token)
        };
        let _a_guard = boot
            .state
            .in_flight_wait_behind_predecessor_guard(&wait_a_id, a_token);

        let state_hook = boot.state.clone();
        let target_hook = target.clone();
        let wait_b_hook = wait_b_id.clone();
        let nonce_b_hook = nonce_b.clone();
        let active_reset_hook = active_reset.clone();
        let (hook_ran_tx, hook_ran_rx) = mpsc::channel();
        crate::prompt_queue::wait_delivery::TEST_CONFIRM_WAIT_WITHDRAWAL_HOOK.with(|slot| {
            *slot.borrow_mut() = Some(Arc::new(move || {
                if !ack_last {
                    state_hook.settle_queued_prompt_durability(
                        &target_hook,
                        &wait_b_hook,
                        &nonce_b_hook,
                        Ok(()),
                    );
                }
                let (promoted, still_parked, still_idle) = {
                    let mut inner = state_hook.inner.lock().unwrap();
                    let index = inner.find_session_index(&target_hook).unwrap();
                    let record = inner.session_mut_by_index(index).unwrap();
                    record.clear_runtime_stop();
                    let promoted = crate::runtime::process_tree::promote_single_linked_wait_sibling_after_completed_reset_locked(
                        &mut inner,
                        index,
                        &active_reset_hook,
                    );
                    let still_parked = inner
                        .wait_behind_predecessor_wakes
                        .get(&wait_b_hook)
                        .is_some_and(|t| !t.awaiting_predecessor_reset_retirement);
                    let still_idle =
                        inner.sessions[index].session.status == SessionStatus::Idle;
                    (promoted, still_parked, still_idle)
                };
                let _ = hook_ran_tx.send((promoted, still_parked, still_idle));
                if fail_withdrawal {
                    Some(ApiError::internal("simulated withdrawal failure"))
                } else {
                    None
                }
            }));
        });

        let cancel_result = boot.state.cancel_queued_prompt(&target, &wait_a_id);
        let (promoted, still_parked, still_idle) =
            phase_sync::receive(&hook_ran_rx, "withdrawal confirmation hook ran");
        assert!(
            promoted && still_parked && still_idle,
            "retirement must transfer reset proof to B while keeping B parked behind pending withdrawal ({mode})"
        );
        if fail_withdrawal {
            assert!(cancel_result.is_err());
            assert!(
                prompts.try_recv().is_err(),
                "failed withdrawal must prevent B from starting even after retirement proof transfer"
            );
            let inner = boot.state.inner.lock().unwrap();
            assert!(!inner.wait_behind_predecessor_wakes.contains_key(&wait_b_id));
            drop(inner);
            boot.state.shutdown_persist_blocking();
            continue;
        }
        cancel_result.expect("cancel A with confirmed withdrawal succeeds");
        if ack_last {
            assert!(
                prompts.try_recv().is_err(),
                "unacked B must not start before its durability ACK"
            );
            boot.state
                .settle_queued_prompt_durability(&target, &wait_b_id, &nonce_b, Ok(()));
        }

        let AcpRuntimeCommand::Prompt(wait_b_turn) = phase_sync::receive(
            &prompts,
            "final prerequisite must deliver mid-reset sibling B once",
        ) else {
            panic!("expected wait B prompt");
        };
        assert!(
            wait_b_turn
                .prompt
                .contains(&format!("Mid-reset sibling B ({mode})"))
        );
        finish_active_session_turn(&boot.state, &target);
        // Repeat late ACK must not recreate target or duplicate start.
        boot.state
            .settle_queued_prompt_durability(&target, &wait_b_id, &nonce_b, Ok(()));
        assert!(prompts.try_recv().is_err());
        boot.state.shutdown_persist_blocking();
    }

    // Part D (MCP-only mid-reset divergence & failed non-same-batch dependency without bypass):
    {
        let temp = TestTempRoot::create("mid-reset-mcp-diverge-and-failed-dep-no-bypass");
        let boot = boot_before_listen(temp.path());
        boot.state
            .run_post_listen_boot()
            .expect("post-listen boot completes");
        let target = create_cursor_session(&boot.state, "mid-reset-note1-parent");
        let (wait_a_id, wait_b_id, wait_c_id, active_reset, a_token) = {
            let mut inner = boot.state.inner.lock().unwrap();
            let index = inner.find_session_index(&target).unwrap();
            let wait_a_rec = crate::tests::session_stop_idle_wait::seeded_delegation_wait(
                "mid-reset-note1-a",
                &target,
            );
            let wait_a_id = crate::prompt_queue::wait_delivery::queue(
                &mut inner,
                index,
                crate::prompt_queue::wait_delivery::Source::Delegation(&wait_a_rec),
                "Wait A for MCP divergence".to_owned(),
            )
            .expect("wait A queued");
            let a_token = inner.claim_in_flight_wait_behind_predecessor_wake(&wait_a_id);
            let active_reset = {
                let record = inner.session_mut_by_index(index).unwrap();
                let active_reset = start_simulated_dedicated_reset(record, wait_a_id.clone());
                // Diverge ONLY `engram_mcp_installed` (serialized settings stay identical).
                record.engram_mcp_installed = Some(crate::state::EngramMcpInstalledDescriptor {
                    binary_path: "/tmp/diverged-engram-bin".to_owned(),
                    home: "/tmp/diverged-engram-home".to_owned(),
                    actor_id: "diverged/actor".to_owned(),
                    actor_context: None,
                    store_key: None,
                });
                active_reset
            };
            let wait_b_rec = crate::tests::session_stop_idle_wait::seeded_delegation_wait(
                "mid-reset-note1-b",
                &target,
            );
            let mut rows = Vec::new();
            {
                let mut batch = crate::delegations::WaitRefreshBatchState::new();
                crate::delegations::queue_native_wait_resume_in_batch_locked(
                    &mut inner,
                    &target,
                    "Wait B after MCP-only divergence".to_owned(),
                    crate::prompt_queue::wait_delivery::Source::Delegation(&wait_b_rec),
                    &mut rows,
                    &mut batch,
                    false,
                );
                batch.finish(&mut inner);
            }
            let wait_b_id = rows.pop().unwrap().1;
            inner.sessions[index].engram_mcp_installed = None;
            let wait_c_rec = crate::tests::session_stop_idle_wait::seeded_delegation_wait(
                "mid-reset-note1-c",
                &target,
            );
            {
                let mut batch = crate::delegations::WaitRefreshBatchState::new();
                crate::delegations::queue_native_wait_resume_in_batch_locked(
                    &mut inner,
                    &target,
                    "Wait C behind B".to_owned(),
                    crate::prompt_queue::wait_delivery::Source::Delegation(&wait_c_rec),
                    &mut rows,
                    &mut batch,
                    false,
                );
                batch.finish(&mut inner);
            }
            let wait_c_id = rows.pop().unwrap().1;
            boot.state.commit_locked(&mut inner).unwrap();
            (wait_a_id, wait_b_id, wait_c_id, active_reset, a_token)
        };
        let _a_guard = boot
            .state
            .in_flight_wait_behind_predecessor_guard(&wait_a_id, a_token);
        {
            let mut inner = boot.state.inner.lock().unwrap();
            let index = inner.find_session_index(&target).unwrap();
            let record = inner.session_mut_by_index(index).unwrap();
            record.clear_runtime_stop();
            record.engram_mcp_installed = None;
            assert!(
                !crate::runtime::process_tree::promote_single_linked_wait_sibling_after_completed_reset_locked(
                    &mut inner,
                    index,
                    &active_reset,
                ),
                "MCP-only mid-reset divergence must exclude B from reset promotion and must not bypass B via C"
            );
            assert!(
                !inner.wait_behind_predecessor_wakes.contains_key(&wait_b_id),
                "MCP-diverged B must not retain an independent or matching wake target"
            );
            let record = &inner.sessions[index];
            for id in [&wait_a_id, &wait_b_id, &wait_c_id] {
                assert!(
                    record
                        .queued_prompts
                        .iter()
                        .any(|q| q.pending_prompt.id == *id)
                );
            }
        }
        boot.state.shutdown_persist_blocking();
    }

    // Failed dependency outside `same_batch_predecessors` excludes B and does NOT bypass B via C.
    {
        let temp = TestTempRoot::create("mid-reset-failed-external-dep-no-bypass");
        let boot = boot_before_listen(temp.path());
        boot.state
            .run_post_listen_boot()
            .expect("post-listen boot completes");
        let target = create_cursor_session(&boot.state, "mid-reset-extdep-parent");
        let (wait_a_id, wait_b_id, wait_c_id, active_reset, a_token) = {
            let mut inner = boot.state.inner.lock().unwrap();
            let index = inner.find_session_index(&target).unwrap();
            let wait_a_rec = crate::tests::session_stop_idle_wait::seeded_delegation_wait(
                "mid-reset-extdep-a",
                &target,
            );
            let wait_a_id = crate::prompt_queue::wait_delivery::queue(
                &mut inner,
                index,
                crate::prompt_queue::wait_delivery::Source::Delegation(&wait_a_rec),
                "Wait A for external failed dep".to_owned(),
            )
            .expect("wait A queued");
            let a_token = inner.claim_in_flight_wait_behind_predecessor_wake(&wait_a_id);
            let active_reset = {
                let record = inner.session_mut_by_index(index).unwrap();
                start_simulated_dedicated_reset(record, wait_a_id.clone())
            };
            let mut batch = crate::delegations::WaitRefreshBatchState::new();
            let mut rows = Vec::new();
            let wait_b_rec = crate::tests::session_stop_idle_wait::seeded_delegation_wait(
                "mid-reset-extdep-b",
                &target,
            );
            crate::delegations::queue_native_wait_resume_in_batch_locked(
                &mut inner,
                &target,
                "Wait B with external failed dep".to_owned(),
                crate::prompt_queue::wait_delivery::Source::Delegation(&wait_b_rec),
                &mut rows,
                &mut batch,
                false,
            );
            let wait_b_id = rows.pop().unwrap().1;
            let wait_c_rec = crate::tests::session_stop_idle_wait::seeded_delegation_wait(
                "mid-reset-extdep-c",
                &target,
            );
            crate::delegations::queue_native_wait_resume_in_batch_locked(
                &mut inner,
                &target,
                "Wait C behind blocked B".to_owned(),
                crate::prompt_queue::wait_delivery::Source::Delegation(&wait_c_rec),
                &mut rows,
                &mut batch,
                false,
            );
            batch.finish(&mut inner);
            let wait_c_id = rows.pop().unwrap().1;
            // Record an external failed withdrawal dependency on B outside `same_batch_predecessors`.
            inner.record_wait_predecessor_dependencies(
                &target,
                &wait_b_id,
                vec![wait_a_id.clone(), "external-failed-pred".to_owned()],
            );
            inner
                .failed_wait_withdrawal_predecessors
                .entry(target.clone())
                .or_default()
                .insert("external-failed-pred".to_owned());
            assert!(
                inner
                    .wait_behind_predecessor_wakes
                    .get(&wait_b_id)
                    .is_some_and(|t| t.awaiting_predecessor_reset_retirement),
                "B must be registered as mid-reset sibling before retirement"
            );
            assert!(
                inner
                    .wait_behind_predecessor_wakes
                    .get(&wait_c_id)
                    .is_some_and(|t| t.awaiting_predecessor_reset_retirement),
                "C must be registered as mid-reset sibling behind B before retirement"
            );
            boot.state.commit_locked(&mut inner).unwrap();
            (wait_a_id, wait_b_id, wait_c_id, active_reset, a_token)
        };
        let _a_guard = boot
            .state
            .in_flight_wait_behind_predecessor_guard(&wait_a_id, a_token);
        {
            let mut inner = boot.state.inner.lock().unwrap();
            let index = inner.find_session_index(&target).unwrap();
            let record = inner.session_mut_by_index(index).unwrap();
            record.clear_runtime_stop();
            assert!(
                !crate::runtime::process_tree::promote_single_linked_wait_sibling_after_completed_reset_locked(
                    &mut inner,
                    index,
                    &active_reset,
                ),
                "failed dependency on B must exclude B and must not bypass B to promote C"
            );
            assert!(
                inner
                    .wait_behind_predecessor_wakes
                    .get(&wait_c_id)
                    .is_some_and(|t| t.awaiting_predecessor_reset_retirement),
                "C must remain unpromoted behind blocked B"
            );
            assert!(
                inner.sessions[index]
                    .queued_prompts
                    .iter()
                    .any(|q| q.pending_prompt.id == wait_b_id)
            );
        }
        boot.state.shutdown_persist_blocking();
    }
}

#[test]
fn displaced_receipted_wait_dedicated_reset_sibling_takeover_delivers_mail_then_b_once() {
    // Part A (unchanged [mail, A, Send] dedicated reset transfer & rollback controls):
    // 1. Direct `transfer_dedicated_reset_queue_owners` transfers nested displaced A
    //    and its live `attempt_activation` alongside outer mail owner under a
    //    confirmed reset (including pre-reset MCP retired via `clear_runtime()` and
    //    updated post-reset config), delivering mail once then A once then Send once
    //    with zero Resume and zero `RuntimeResetFailed`.
    // 2. Rollback control: if outer mail fails validation after A's live attempt
    //    was provisionally transferred (e.g. mail changed in-place), A's live
    //    `attempt_activation.stop_generation` is rolled back by A's actual ID (not
    //    mail's ID), Stop generation is NOT rolled back, and nothing starts.
    // 3. Config/MCP divergence or lost carrier refuses transfer cleanly.
    {
        let (temp, _project_root, target, mailbox_id, _wait_id, _run_id) =
            seed_persisted_boot_wait("displaced-reset-unchanged-transfer", true, false, false);
        let mailbox_id = mailbox_id.expect("unread mailbox seeded");
        let boot = boot_before_listen(temp.path());
        let (old_runtime, _old_prompts) =
            test_acp_runtime_handle(AcpAgent::Cursor, "displaced-reset-unchanged-old");
        let (new_runtime, new_prompts) =
            test_acp_runtime_handle(AcpAgent::Cursor, "displaced-reset-unchanged-new");
        boot.state
            .install_test_acp_runtime_override(AcpAgent::Cursor, new_runtime);
        boot.state
            .load_delegation_inventory_observed(|_| {})
            .expect("load inventory");

        let (wait_a_id, nonce_a, send_id) = {
            let mut inner = boot.state.inner.lock().unwrap();
            let index = inner.find_session_index(&target).unwrap();
            inner.sessions[index].runtime = SessionRuntime::Acp(old_runtime);
            inner.sessions[index].session.status = SessionStatus::Idle;
            inner.sessions[index].engram_mcp_installed =
                Some(crate::state::EngramMcpInstalledDescriptor {
                    binary_path: "/tmp/pre-reset-engram".to_owned(),
                    home: "/tmp/pre-reset-home".to_owned(),
                    actor_id: "test/actor".to_owned(),
                    actor_context: None,
                    store_key: None,
                });
            let wait_a_rec = crate::tests::session_stop_idle_wait::seeded_delegation_wait(
                "displaced-reset-unchanged-a",
                &target,
            );
            let wait_a_id = crate::prompt_queue::wait_delivery::queue(
                &mut inner,
                index,
                crate::prompt_queue::wait_delivery::Source::Delegation(&wait_a_rec),
                "Unchanged displaced receipted wait A".to_owned(),
            )
            .expect("wait A queued");
            let send_id = inner.next_message_id();
            let record = inner.session_mut_by_index(index).unwrap();
            let nonce_a = record.queued_prompt_durability_holds[&wait_a_id]
                .nonce
                .clone();
            queue_prompt_on_record_with_source(
                record,
                PendingPrompt {
                    engram_interrupted: false,
                    is_engram_retained: false,
                    attachments: Vec::new(),
                    id: send_id.clone(),
                    timestamp: stamp_now(),
                    text: "Confirmed Human Send for unchanged displaced A".to_owned(),
                    expanded_text: None,
                    source: None,
                },
                Vec::new(),
                QueuedPromptSource::Human,
            );
            let send_intent = crate::prompt_queue::receipted_prompt_intent(
                record
                    .queued_prompts
                    .iter()
                    .find(|q| q.pending_prompt.id == send_id)
                    .unwrap(),
            );
            let mut owner =
                crate::prompt_queue::QueuedTurnOwner::capture(record).expect("capture wait A");
            owner.required_carriers.insert(send_id.clone(), send_intent);
            assert!(crate::prompt_queue::wait_delivery::activate_held_head(
                record, &owner
            ));
            sync_pending_prompts(record);
            boot.state.commit_locked(&mut inner).unwrap();
            (wait_a_id, nonce_a, send_id)
        };
        boot.state
            .settle_queued_prompt_durability(&target, &wait_a_id, &nonce_a, Ok(()));
        let mail_id = {
            let mut inner = boot.state.inner.lock().unwrap();
            let index = inner.find_session_index(&target).unwrap();
            let mail_id = inner.next_message_id();
            let record = inner.session_mut_by_index(index).unwrap();
            queue_prompt_on_record_with_source(
                record,
                PendingPrompt {
                    engram_interrupted: false,
                    is_engram_retained: false,
                    attachments: Vec::new(),
                    id: mail_id.clone(),
                    timestamp: stamp_now(),
                    text: format!("Recovered leading mailbox `{mailbox_id}`"),
                    expanded_text: None,
                    source: None,
                },
                Vec::new(),
                QueuedPromptSource::Mailbox,
            );
            let mail = record.queued_prompts.pop_back().unwrap();
            record.queued_prompts.push_front(mail);
            sync_pending_prompts(record);
            boot.state.commit_locked(&mut inner).unwrap();
            mail_id
        };

        // Extract the exact BootDeferred::ReceiptedWait owner to exercise both
        // rollback-on-bad-proof and valid transfer under `transfer_dedicated_reset_queue_owners`.
        let deferred = boot
            .state
            .release_boot_queue_predecessors_and_wake_continuations();
        let wait_a_owner = deferred
            .get(&target)
            .and_then(|wakes| {
                wakes.iter().find_map(|w| match w {
                    crate::turn::BootDeferredOrdinaryWake::ReceiptedWait { owner, .. }
                        if owner.prompt_id == wait_a_id =>
                    {
                        Some((**owner).clone())
                    }
                    _ => None,
                })
            })
            .expect("boot-deferred ReceiptedWait owner for A");

        let transferred_mail_owner = {
            let mut inner = boot.state.inner.lock().unwrap();
            let index = inner.find_session_index(&target).unwrap();
            let pre_cfg = crate::runtime::process_tree::dedicated_reset_runtime_config_snapshot(
                &inner.sessions[index],
            );
            let post_cfg = pre_cfg.after_runtime_retirement();
            let old_gen = inner.sessions[index].runtime_stop_generation;
            let new_gen = old_gen.wrapping_add(1).max(1);
            let mut bad_mail_owner =
                crate::prompt_queue::QueuedTurnOwner::capture(&inner.sessions[index])
                    .expect("capture leading mail");
            assert_eq!(bad_mail_owner.prompt_id, mail_id);
            bad_mail_owner.required_queued_prompt =
                Some((wait_a_owner.prompt_id.clone(), wait_a_owner.intent.clone()));
            bad_mail_owner.displaced_receipted_wait_owner = Some(Box::new(wait_a_owner.clone()));

            // Simulate confirmed DedicatedReset Stop increment + row transfer.
            {
                let record = inner.session_mut_by_index(index).unwrap();
                record.runtime_stop_generation = new_gen;
                record.runtime_stop_in_progress = false;
                if let Some(wait) = record
                    .prompt_deliveries
                    .get_mut(&wait_a_id)
                    .and_then(|d| d.wait_resume.as_mut())
                {
                    crate::prompt_queue::wait_delivery::transfer_row_generation(wait, new_gen);
                }
            }

            // 1) Rollback control: mutate mail's expected intent so `probe` fails
            //    AFTER nested A's `attempt_activation` was provisionally transferred.
            let mut mismatched_mail = bad_mail_owner.clone();
            mismatched_mail.intent = "mismatched-mail-intent".to_owned();
            assert!(
                crate::runtime::process_tree::transfer_dedicated_reset_queue_owners(
                    &mut inner,
                    index,
                    true,
                    new_gen,
                    None,
                    Some(&mut mismatched_mail),
                )
                .is_err(),
                "mismatched outer mail must fail transfer"
            );
            // Stop generation MUST NOT be rolled back; nested A's live attempt
            // MUST be rolled back to `old_gen` using A's actual ID (not mail's ID).
            assert_eq!(inner.sessions[index].runtime_stop_generation, new_gen);
            let (_, _, rolled_back_gen, _) =
                crate::prompt_queue::wait_delivery::test_wait_attempt_state(
                    &inner.sessions[index],
                    &wait_a_id,
                )
                .expect("wait A attempt state after rollback");
            assert_eq!(
                rolled_back_gen, old_gen,
                "rollback must restore A's attempt_activation.stop_generation by A's ID"
            );

            // 1b) Counter-checks: `same_runtime = false`, pre-retirement config/MCP
            //     divergence, and mismatched `required_queued_prompt` must all refuse
            //     transfer and leave A's live attempt at `old_gen`.
            let mut wrong_runtime_mail = bad_mail_owner.clone();
            assert!(
                crate::runtime::process_tree::transfer_dedicated_reset_queue_owners(
                    &mut inner,
                    index,
                    false,
                    new_gen,
                    None,
                    Some(&mut wrong_runtime_mail),
                )
                .is_err(),
                "same_runtime=false must refuse nested displaced wait transfer"
            );
            let mut wrong_cfg_mail = bad_mail_owner.clone();
            wrong_cfg_mail
                .displaced_receipted_wait_owner
                .as_deref_mut()
                .unwrap()
                .expected_runtime_config = Some(post_cfg.clone());
            assert!(
                crate::runtime::process_tree::transfer_dedicated_reset_queue_owners(
                    &mut inner,
                    index,
                    true,
                    new_gen,
                    None,
                    Some(&mut wrong_cfg_mail),
                )
                .is_err(),
                "pre-retirement config/MCP divergence must refuse nested displaced wait transfer"
            );
            let mut wrong_req_mail = bad_mail_owner.clone();
            wrong_req_mail.required_queued_prompt = Some((
                "unrelated-prompt-id".to_owned(),
                wait_a_owner.intent.clone(),
            ));
            assert!(
                crate::runtime::process_tree::transfer_dedicated_reset_queue_owners(
                    &mut inner,
                    index,
                    true,
                    new_gen,
                    None,
                    Some(&mut wrong_req_mail),
                )
                .is_err(),
                "mismatched required_queued_prompt must refuse nested displaced wait transfer"
            );
            let (_, _, refused_gen, _) =
                crate::prompt_queue::wait_delivery::test_wait_attempt_state(
                    &inner.sessions[index],
                    &wait_a_id,
                )
                .expect("wait A attempt state after refusals");
            assert_eq!(
                refused_gen, old_gen,
                "refused transfers must leave A's live attempt_activation at old_gen"
            );

            // 2) Valid transfer on unchanged `[mail, A, Send]` with same_runtime=true:
            //    succeeds ONLY if the rollback above restored A's attempt_activation
            //    back to `old_gen` using A's actual ID (not mail's ID).
            let mut valid_mail_owner = bad_mail_owner;
            crate::runtime::process_tree::transfer_dedicated_reset_queue_owners(
                &mut inner,
                index,
                true,
                new_gen,
                None,
                Some(&mut valid_mail_owner),
            )
            .expect("unchanged [mail, A, Send] must transfer nested displaced wait cleanly");
            let (_, _, transferred_gen, _) =
                crate::prompt_queue::wait_delivery::test_wait_attempt_state(
                    &inner.sessions[index],
                    &wait_a_id,
                )
                .expect("wait A attempt state after valid transfer");
            assert_eq!(
                transferred_gen, new_gen,
                "valid transfer must advance A's live attempt_activation to new_gen"
            );
            // Retire runtime (clears `engram_mcp_installed`) and apply `:1794` post-reset config.
            {
                let record = inner.session_mut_by_index(index).unwrap();
                record.clear_runtime();
                record.runtime_reset_required = false;
            }
            valid_mail_owner.expected_runtime_config = Some(post_cfg.clone());
            valid_mail_owner
                .displaced_receipted_wait_owner
                .as_deref_mut()
                .unwrap()
                .expected_runtime_config = Some(post_cfg);
            assert!(
                valid_mail_owner.matches_with_withdrawal_barriers(&inner, &inner.sessions[index]),
                "post-retirement outer mail and nested displaced wait must match confirmed post-reset config"
            );
            valid_mail_owner
        };

        let started_mail = boot
            .state
            .start_next_queued_turn_off_lock_for_owner(
                &target,
                false,
                false,
                Some(crate::turn::QueuedDrainOwner::Activation(
                    transferred_mail_owner,
                )),
            )
            .expect("start leading mail after transferred reset")
            .expect("mail started once");
        let _ = deliver_turn_dispatch(&boot.state, started_mail.dispatch);
        let AcpRuntimeCommand::Prompt(mail_turn) = phase_sync::receive(
            &new_prompts,
            "unchanged displaced reset delivers mail once without Resume",
        ) else {
            panic!("expected mail prompt first");
        };
        assert!(mail_turn.prompt.contains(&mailbox_id));
        finish_active_session_turn(&boot.state, &target);

        let AcpRuntimeCommand::Prompt(wait_a_turn) = phase_sync::receive(
            &new_prompts,
            "after mail completes, displaced wait A delivers once without extra wake",
        ) else {
            panic!("expected wait A prompt second");
        };
        assert!(
            wait_a_turn
                .prompt
                .contains("Unchanged displaced receipted wait A")
        );
        finish_active_session_turn(&boot.state, &target);

        let AcpRuntimeCommand::Prompt(send_turn) =
            phase_sync::receive(&new_prompts, "confirmed Send delivers after A")
        else {
            panic!("expected Send prompt third");
        };
        assert!(
            send_turn
                .prompt
                .contains("Confirmed Human Send for unchanged displaced A")
        );
        finish_active_session_turn(&boot.state, &target);
        assert!(new_prompts.try_recv().is_err());
        {
            let inner = boot.state.inner.lock().unwrap();
            let record = &inner.sessions[inner.find_session_index(&target).unwrap()];
            assert!(!record.orchestrator_auto_dispatch_blocked);
            assert!(record.queued_prompts.is_empty());
            let _ = send_id;
        }
        boot.state.shutdown_persist_blocking();
    }

    // Part B (displaced sibling takeover on [mail, A, B]):
    // FIFO [mail, A, B] where boot-deferred displaced receipted wait A owns the
    // reset, B links mid-reset, B ACKs and A's cancellation confirms BEFORE
    // retirement -> retirement promotes B -> replay claims B, detaches A's
    // displaced proof, and delivers mail once then B once (A zero, zero pause).
    let (temp, _project_root, target, mailbox_id, _wait_id, _run_id) =
        seed_persisted_boot_wait("displaced-reset-sibling-takeover", true, false, false);
    let mailbox_id = mailbox_id.expect("unread mailbox seeded");
    let boot = boot_before_listen(temp.path());
    let (old_runtime, _old_prompts) =
        test_acp_runtime_handle(AcpAgent::Cursor, "displaced-reset-sibling-old");
    let (new_runtime, new_prompts) =
        test_acp_runtime_handle(AcpAgent::Cursor, "displaced-reset-sibling-new");
    boot.state
        .install_test_acp_runtime_override(AcpAgent::Cursor, new_runtime);
    boot.state
        .load_delegation_inventory_observed(|_| {})
        .expect("load inventory");

    let (wait_a_id, nonce_a) = {
        let mut inner = boot.state.inner.lock().unwrap();
        let index = inner.find_session_index(&target).unwrap();
        inner.sessions[index].runtime = SessionRuntime::Acp(old_runtime);
        inner.sessions[index].session.status = SessionStatus::Idle;
        let wait_a_rec = crate::tests::session_stop_idle_wait::seeded_delegation_wait(
            "displaced-reset-sibling-a",
            &target,
        );
        let wait_a_id = crate::prompt_queue::wait_delivery::queue(
            &mut inner,
            index,
            crate::prompt_queue::wait_delivery::Source::Delegation(&wait_a_rec),
            "Displaced receipted wait A".to_owned(),
        )
        .expect("wait A queued");
        let record = inner.session_mut_by_index(index).unwrap();
        crate::prompt_queue::wait_delivery::grant_producer_wake(record, &wait_a_id);
        let nonce_a = record.queued_prompt_durability_holds[&wait_a_id]
            .nonce
            .clone();
        sync_pending_prompts(record);
        boot.state.commit_locked(&mut inner).unwrap();
        (wait_a_id, nonce_a)
    };
    boot.state
        .settle_queued_prompt_durability(&target, &wait_a_id, &nonce_a, Ok(()));
    {
        let mut inner = boot.state.inner.lock().unwrap();
        let index = inner.find_session_index(&target).unwrap();
        let mail_id = inner.next_message_id();
        let record = inner.session_mut_by_index(index).unwrap();
        queue_prompt_on_record_with_source(
            record,
            PendingPrompt {
                engram_interrupted: false,
                is_engram_retained: false,
                attachments: Vec::new(),
                id: mail_id,
                timestamp: stamp_now(),
                text: format!("Recovered leading mailbox `{mailbox_id}`"),
                expanded_text: None,
                source: None,
            },
            Vec::new(),
            QueuedPromptSource::Mailbox,
        );
        let mail = record.queued_prompts.pop_back().unwrap();
        record.queued_prompts.push_front(mail);
        sync_pending_prompts(record);
        boot.state.commit_locked(&mut inner).unwrap();
    }

    struct ResetRetryHookGuard;
    impl Drop for ResetRetryHookGuard {
        fn drop(&mut self) {
            crate::runtime::process_tree::TEST_AFTER_ORDINARY_RESET_RETRY
                .with(|slot| *slot.borrow_mut() = None);
        }
    }
    let _guard = ResetRetryHookGuard;
    let state_hook = boot.state.clone();
    let target_hook = target.clone();
    let wait_a_hook = wait_a_id.clone();
    crate::runtime::process_tree::TEST_AFTER_ORDINARY_RESET_RETRY.with(|slot| {
        *slot.borrow_mut() = Some(Box::new(move || {
            let (wait_b_id, nonce_b, active_reset, a_token) = {
                let mut inner = state_hook.inner.lock().unwrap();
                let index = inner.find_session_index(&target_hook).unwrap();
                let a_token = inner.claim_in_flight_wait_behind_predecessor_wake(&wait_a_hook);
                let active_reset = {
                    let record = inner.session_mut_by_index(index).unwrap();
                    start_simulated_dedicated_reset(record, wait_a_hook.clone())
                };
                let wait_b_rec = crate::tests::session_stop_idle_wait::seeded_delegation_wait(
                    "displaced-reset-sibling-b",
                    &target_hook,
                );
                let mut batch = crate::delegations::WaitRefreshBatchState::new();
                let mut rows = Vec::new();
                let queued_b = crate::delegations::queue_native_wait_resume_in_batch_locked(
                    &mut inner,
                    &target_hook,
                    "Displaced reset sibling B".to_owned(),
                    crate::prompt_queue::wait_delivery::Source::Delegation(&wait_b_rec),
                    &mut rows,
                    &mut batch,
                    false,
                );
                batch.finish(&mut inner);
                assert!(queued_b.prompt_queued);
                let wait_b_id = rows.pop().unwrap().1;
                let record = inner.session_mut_by_index(index).unwrap();
                let nonce_b = record.queued_prompt_durability_holds[&wait_b_id]
                    .nonce
                    .clone();
                state_hook.commit_locked(&mut inner).unwrap();
                (wait_b_id, nonce_b, active_reset, a_token)
            };
            let _a_guard = state_hook
                .in_flight_wait_behind_predecessor_guard(&wait_a_hook, a_token);
            state_hook
                .cancel_queued_prompt(&target_hook, &wait_a_hook)
                .expect("cancel A mid-reset");
            state_hook.settle_queued_prompt_durability(&target_hook, &wait_b_id, &nonce_b, Ok(()));
            {
                let mut inner = state_hook.inner.lock().unwrap();
                let index = inner.find_session_index(&target_hook).unwrap();
                let record = inner.session_mut_by_index(index).unwrap();
                record.clear_runtime_stop();
                record.clear_runtime();
                record.runtime_reset_required = false;
                assert!(
                    crate::runtime::process_tree::promote_single_linked_wait_sibling_after_completed_reset_locked(
                        &mut inner,
                        index,
                        &active_reset,
                    ),
                    "retirement must promote linked B after displaced A cancellation"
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

    let deferred = boot
        .state
        .release_boot_queue_predecessors_and_wake_continuations();
    boot.state
        .dispatch_boot_deferred_ordinary_wakes(deferred, &HashSet::new());

    let AcpRuntimeCommand::Prompt(mail_turn) = phase_sync::receive(
        &new_prompts,
        "displaced sibling takeover must deliver leading mailbox M once without RuntimeResetFailed",
    ) else {
        panic!("expected mailbox prompt first");
    };
    assert!(mail_turn.prompt.contains(&mailbox_id));
    finish_active_session_turn(&boot.state, &target);

    let AcpRuntimeCommand::Prompt(wait_b_turn) = phase_sync::receive(
        &new_prompts,
        "after M completes, sibling B delivers once without additional wake",
    ) else {
        panic!("expected wait B prompt second");
    };
    assert!(wait_b_turn.prompt.contains("Displaced reset sibling B"));
    assert!(!wait_b_turn.prompt.contains("Displaced receipted wait A"));
    finish_active_session_turn(&boot.state, &target);
    assert!(new_prompts.try_recv().is_err());
    {
        let inner = boot.state.inner.lock().unwrap();
        let record = &inner.sessions[inner.find_session_index(&target).unwrap()];
        assert!(!record.orchestrator_auto_dispatch_blocked);
        assert!(record.queued_prompts.is_empty());
    }
    boot.state.shutdown_persist_blocking();

    // Part C (in-place leading-mailbox ACK rewrite during confirmed reset of [mail, A, Send]):
    // Without in-place ACK rewrite handling, `transfer_dedicated_reset_queue_owners`
    // fails the stale mail probe, rolls back A, and returns bare `OwnerChanged` so
    // replay pauses with `RuntimeResetFailed` instead of delivering rewritten
    // mail -> A -> Send.
    {
        let (temp, _project_root, target, mailbox_id, _wait_id, _run_id) =
            seed_persisted_boot_wait("displaced-reset-mail-ack-rewrite", true, false, false);
        let mailbox_id = mailbox_id.expect("unread mailbox seeded");
        let boot = boot_before_listen(temp.path());
        let (old_runtime, _old_prompts) =
            test_acp_runtime_handle(AcpAgent::Cursor, "displaced-reset-mail-ack-old");
        let (new_runtime, new_prompts) =
            test_acp_runtime_handle(AcpAgent::Cursor, "displaced-reset-mail-ack-new");
        boot.state
            .install_test_acp_runtime_override(AcpAgent::Cursor, new_runtime);
        boot.state
            .load_delegation_inventory_observed(|_| {})
            .expect("load inventory");

        let (wait_a_id, nonce_a) = {
            let mut inner = boot.state.inner.lock().unwrap();
            let index = inner.find_session_index(&target).unwrap();
            inner.sessions[index].runtime = SessionRuntime::Acp(old_runtime);
            inner.sessions[index].session.status = SessionStatus::Idle;
            inner.sessions[index].engram_mcp_installed =
                Some(crate::state::EngramMcpInstalledDescriptor {
                    binary_path: "/tmp/pre-reset-engram".to_owned(),
                    home: "/tmp/pre-reset-home".to_owned(),
                    actor_id: "test/actor".to_owned(),
                    actor_context: None,
                    store_key: None,
                });
            let wait_a_rec = crate::tests::session_stop_idle_wait::seeded_delegation_wait(
                "displaced-reset-mail-ack-a",
                &target,
            );
            let wait_a_id = crate::prompt_queue::wait_delivery::queue(
                &mut inner,
                index,
                crate::prompt_queue::wait_delivery::Source::Delegation(&wait_a_rec),
                "Displaced receipted wait A after mail rewrite".to_owned(),
            )
            .expect("wait A queued");
            let send_id = inner.next_message_id();
            let record = inner.session_mut_by_index(index).unwrap();
            let nonce_a = record.queued_prompt_durability_holds[&wait_a_id]
                .nonce
                .clone();
            queue_prompt_on_record_with_source(
                record,
                PendingPrompt {
                    engram_interrupted: false,
                    is_engram_retained: false,
                    attachments: Vec::new(),
                    id: send_id.clone(),
                    timestamp: stamp_now(),
                    text: "Confirmed Human Send for mail-rewrite displaced A".to_owned(),
                    expanded_text: None,
                    source: None,
                },
                Vec::new(),
                QueuedPromptSource::Human,
            );
            let send_intent = crate::prompt_queue::receipted_prompt_intent(
                record
                    .queued_prompts
                    .iter()
                    .find(|q| q.pending_prompt.id == send_id)
                    .unwrap(),
            );
            let mut owner =
                crate::prompt_queue::QueuedTurnOwner::capture(record).expect("capture wait A");
            owner.required_carriers.insert(send_id, send_intent);
            assert!(crate::prompt_queue::wait_delivery::activate_held_head(
                record, &owner
            ));
            sync_pending_prompts(record);
            boot.state.commit_locked(&mut inner).unwrap();
            (wait_a_id, nonce_a)
        };
        boot.state
            .settle_queued_prompt_durability(&target, &wait_a_id, &nonce_a, Ok(()));
        let mail_id = {
            let mut inner = boot.state.inner.lock().unwrap();
            let index = inner.find_session_index(&target).unwrap();
            let mail_id = inner.next_message_id();
            let record = inner.session_mut_by_index(index).unwrap();
            queue_prompt_on_record_with_source(
                record,
                PendingPrompt {
                    engram_interrupted: false,
                    is_engram_retained: false,
                    attachments: Vec::new(),
                    id: mail_id.clone(),
                    timestamp: stamp_now(),
                    text: format!("Recovered leading mailbox `{mailbox_id}`"),
                    expanded_text: None,
                    source: None,
                },
                Vec::new(),
                QueuedPromptSource::Mailbox,
            );
            let mail = record.queued_prompts.pop_back().unwrap();
            record.queued_prompts.push_front(mail);
            sync_pending_prompts(record);
            boot.state.commit_locked(&mut inner).unwrap();
            mail_id
        };

        let deferred = boot
            .state
            .release_boot_queue_predecessors_and_wake_continuations();
        let wait_a_owner = deferred
            .get(&target)
            .and_then(|wakes| {
                wakes.iter().find_map(|w| match w {
                    crate::turn::BootDeferredOrdinaryWake::ReceiptedWait { owner, .. }
                        if owner.prompt_id == wait_a_id =>
                    {
                        Some((**owner).clone())
                    }
                    _ => None,
                })
            })
            .expect("boot-deferred ReceiptedWait owner for A");

        let _guard = ResetRetryHookGuard;
        let state_hook = boot.state.clone();
        let target_hook = target.clone();
        let mail_hook = mail_id.clone();
        let mailbox_hook = mailbox_id.clone();
        let wait_a_hook = wait_a_id.clone();
        crate::runtime::process_tree::TEST_AFTER_ORDINARY_RESET_RETRY.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move || {
                let mut inner = state_hook.inner.lock().unwrap();
                let index = inner.find_session_index(&target_hook).unwrap();
                let pre_cfg =
                    crate::runtime::process_tree::dedicated_reset_runtime_config_snapshot(
                        &inner.sessions[index],
                    );
                let post_cfg = pre_cfg.after_runtime_retirement();
                let mut captured_mail =
                    crate::prompt_queue::QueuedTurnOwner::capture(&inner.sessions[index])
                        .expect("capture leading mail before ACK rewrite");
                assert_eq!(captured_mail.prompt_id, mail_hook);
                captured_mail.required_queued_prompt =
                    Some((wait_a_owner.prompt_id.clone(), wait_a_owner.intent.clone()));
                captured_mail.displaced_receipted_wait_owner = Some(Box::new(wait_a_owner));
                let old_gen = inner.sessions[index].runtime_stop_generation;
                let new_gen = old_gen.wrapping_add(1).max(1);
                {
                    let record = inner.session_mut_by_index(index).unwrap();
                    record.runtime_stop_generation = new_gen;
                    record.runtime_stop_in_progress = false;
                    if let Some(wait) = record
                        .prompt_deliveries
                        .get_mut(&wait_a_hook)
                        .and_then(|d| d.wait_resume.as_mut())
                    {
                        crate::prompt_queue::wait_delivery::transfer_row_generation(wait, new_gen);
                    }
                }
                // Counter-check: when the leading head has NOT changed, the
                // leading-mail-change helper refuses to run.
                assert!(
                    crate::runtime::process_tree::transfer_intact_displaced_wait_after_leading_mail_change(
                        &mut inner,
                        index,
                        true,
                        new_gen,
                        &captured_mail,
                    )
                    .is_none(),
                    "unchanged leading head must be rejected by leading-mail-change helper"
                );
                {
                    let record = inner.session_mut_by_index(index).unwrap();
                    // Simulate in-place mailbox ACK rewrite while job cleanup ran.
                    let mail_row = record
                        .queued_prompts
                        .iter_mut()
                        .find(|q| q.pending_prompt.id == mail_hook)
                        .unwrap();
                    mail_row.pending_prompt.text = format!(
                        "Rewritten accepted mailbox continuation `{mailbox_hook}`"
                    );
                    sync_pending_prompts(record);
                }
                let continuation =
                    crate::runtime::process_tree::transfer_dedicated_reset_queue_owners(
                        &mut inner,
                        index,
                        true,
                        new_gen,
                        None,
                        Some(&mut captured_mail),
                    );
                assert!(continuation.is_err());
                // Counter-checks before valid transfer: `same_runtime = false` and
                // pre-retirement config/MCP divergence must return `None` and leave
                // A's `attempt_activation` at `old_gen`.
                assert!(
                    crate::runtime::process_tree::transfer_intact_displaced_wait_after_leading_mail_change(
                        &mut inner,
                        index,
                        false,
                        new_gen,
                        &captured_mail,
                    )
                    .is_none(),
                    "same_runtime=false must refuse displaced transfer after mail rewrite"
                );
                let mut wrong_cfg_mail = captured_mail.clone();
                wrong_cfg_mail.expected_runtime_config = Some(post_cfg.clone());
                assert!(
                    crate::runtime::process_tree::transfer_intact_displaced_wait_after_leading_mail_change(
                        &mut inner,
                        index,
                        true,
                        new_gen,
                        &wrong_cfg_mail,
                    )
                    .is_none(),
                    "pre-retirement config divergence must refuse displaced transfer after mail rewrite"
                );
                let (_, _, refused_gen, _) =
                    crate::prompt_queue::wait_delivery::test_wait_attempt_state(
                        &inner.sessions[index],
                        &wait_a_hook,
                    )
                    .expect("wait A attempt state after refusals");
                assert_eq!(refused_gen, old_gen);

                let mut transferred_a =
                    crate::runtime::process_tree::transfer_intact_displaced_wait_after_leading_mail_change(
                        &mut inner,
                        index,
                        true,
                        new_gen,
                        &captured_mail,
                    )
                    .expect("intact displaced wait A must transfer on in-place mail ACK rewrite");
                let record = inner.session_mut_by_index(index).unwrap();
                record.clear_runtime();
                record.runtime_reset_required = false;
                transferred_a.expected_runtime_config = Some(post_cfg);
                Err(anyhow!(
                    crate::runtime::process_tree::OrdinaryQueueOwnerChanged::after_completed_reset_with_displaced_wait(
                        "ordinary queue owner changed during runtime reset",
                        Some(new_gen),
                        Some(transferred_a),
                    )
                ))
            }));
        });

        boot.state
            .dispatch_boot_deferred_ordinary_wakes(deferred, &HashSet::new());

        let AcpRuntimeCommand::Prompt(mail_turn) = phase_sync::receive(
            &new_prompts,
            "in-place mailbox ACK rewrite during cleanup must deliver rewritten mail once without RuntimeResetFailed",
        ) else {
            panic!("expected rewritten mail prompt first");
        };
        assert!(
            mail_turn
                .prompt
                .contains("Rewritten accepted mailbox continuation")
        );
        finish_active_session_turn(&boot.state, &target);

        let AcpRuntimeCommand::Prompt(wait_a_turn) = phase_sync::receive(
            &new_prompts,
            "after rewritten mail completes, intact displaced wait A delivers once",
        ) else {
            panic!("expected wait A prompt second");
        };
        assert!(
            wait_a_turn
                .prompt
                .contains("Displaced receipted wait A after mail rewrite")
        );
        finish_active_session_turn(&boot.state, &target);

        let AcpRuntimeCommand::Prompt(send_turn) =
            phase_sync::receive(&new_prompts, "confirmed Send delivers once after A")
        else {
            panic!("expected Send prompt third");
        };
        assert!(
            send_turn
                .prompt
                .contains("Confirmed Human Send for mail-rewrite displaced A")
        );
        finish_active_session_turn(&boot.state, &target);
        assert!(new_prompts.try_recv().is_err());
        {
            let inner = boot.state.inner.lock().unwrap();
            let record = &inner.sessions[inner.find_session_index(&target).unwrap()];
            assert!(!record.orchestrator_auto_dispatch_blocked);
            assert!(record.queued_prompts.is_empty());
        }
        boot.state.shutdown_persist_blocking();
    }

    // Part D (leading mailbox deletion during cleanup -> DirectHeadAfterMailRemoval,
    // plus negative control when confirmed Send is lost / wait is revoked):
    for lose_send in [false, true] {
        let mode = if lose_send { "lost-send" } else { "intact" };
        let (temp, _project_root, target, mailbox_id, _wait_id, _run_id) = seed_persisted_boot_wait(
            &format!("displaced-reset-mail-delete-{mode}"),
            true,
            false,
            false,
        );
        let mailbox_id = mailbox_id.expect("unread mailbox seeded");
        let boot = boot_before_listen(temp.path());
        let (old_runtime, _old_prompts) = test_acp_runtime_handle(
            AcpAgent::Cursor,
            &format!("displaced-reset-mail-delete-old-{mode}"),
        );
        let (new_runtime, new_prompts) = test_acp_runtime_handle(
            AcpAgent::Cursor,
            &format!("displaced-reset-mail-delete-new-{mode}"),
        );
        boot.state
            .install_test_acp_runtime_override(AcpAgent::Cursor, new_runtime);
        boot.state
            .load_delegation_inventory_observed(|_| {})
            .expect("load inventory");

        let (wait_a_id, nonce_a, send_id) = {
            let mut inner = boot.state.inner.lock().unwrap();
            let index = inner.find_session_index(&target).unwrap();
            inner.sessions[index].runtime = SessionRuntime::Acp(old_runtime);
            inner.sessions[index].session.status = SessionStatus::Idle;
            inner.sessions[index].engram_mcp_installed =
                Some(crate::state::EngramMcpInstalledDescriptor {
                    binary_path: "/tmp/pre-reset-engram".to_owned(),
                    home: "/tmp/pre-reset-home".to_owned(),
                    actor_id: "test/actor".to_owned(),
                    actor_context: None,
                    store_key: None,
                });
            let wait_a_rec = crate::tests::session_stop_idle_wait::seeded_delegation_wait(
                &format!("displaced-reset-mail-del-a-{mode}"),
                &target,
            );
            let wait_a_id = crate::prompt_queue::wait_delivery::queue(
                &mut inner,
                index,
                crate::prompt_queue::wait_delivery::Source::Delegation(&wait_a_rec),
                format!("Displaced receipted wait A after mail delete ({mode})"),
            )
            .expect("wait A queued");
            let send_id = inner.next_message_id();
            let record = inner.session_mut_by_index(index).unwrap();
            let nonce_a = record.queued_prompt_durability_holds[&wait_a_id]
                .nonce
                .clone();
            queue_prompt_on_record_with_source(
                record,
                PendingPrompt {
                    engram_interrupted: false,
                    is_engram_retained: false,
                    attachments: Vec::new(),
                    id: send_id.clone(),
                    timestamp: stamp_now(),
                    text: format!("Confirmed Human Send for mail-delete displaced A ({mode})"),
                    expanded_text: None,
                    source: None,
                },
                Vec::new(),
                QueuedPromptSource::Human,
            );
            let send_intent = crate::prompt_queue::receipted_prompt_intent(
                record
                    .queued_prompts
                    .iter()
                    .find(|q| q.pending_prompt.id == send_id)
                    .unwrap(),
            );
            let mut owner =
                crate::prompt_queue::QueuedTurnOwner::capture(record).expect("capture wait A");
            owner.required_carriers.insert(send_id.clone(), send_intent);
            assert!(crate::prompt_queue::wait_delivery::activate_held_head(
                record, &owner
            ));
            sync_pending_prompts(record);
            boot.state.commit_locked(&mut inner).unwrap();
            (wait_a_id, nonce_a, send_id)
        };
        boot.state
            .settle_queued_prompt_durability(&target, &wait_a_id, &nonce_a, Ok(()));
        let mail_id = {
            let mut inner = boot.state.inner.lock().unwrap();
            let index = inner.find_session_index(&target).unwrap();
            let mail_id = inner.next_message_id();
            let record = inner.session_mut_by_index(index).unwrap();
            queue_prompt_on_record_with_source(
                record,
                PendingPrompt {
                    engram_interrupted: false,
                    is_engram_retained: false,
                    attachments: Vec::new(),
                    id: mail_id.clone(),
                    timestamp: stamp_now(),
                    text: format!("Recovered leading mailbox `{mailbox_id}`"),
                    expanded_text: None,
                    source: None,
                },
                Vec::new(),
                QueuedPromptSource::Mailbox,
            );
            let mail = record.queued_prompts.pop_back().unwrap();
            record.queued_prompts.push_front(mail);
            sync_pending_prompts(record);
            boot.state.commit_locked(&mut inner).unwrap();
            mail_id
        };

        let deferred = boot
            .state
            .release_boot_queue_predecessors_and_wake_continuations();
        let wait_a_owner = deferred
            .get(&target)
            .and_then(|wakes| {
                wakes.iter().find_map(|w| match w {
                    crate::turn::BootDeferredOrdinaryWake::ReceiptedWait { owner, .. }
                        if owner.prompt_id == wait_a_id =>
                    {
                        Some((**owner).clone())
                    }
                    _ => None,
                })
            })
            .expect("boot-deferred ReceiptedWait owner for A");

        let _guard = ResetRetryHookGuard;
        let state_hook = boot.state.clone();
        let target_hook = target.clone();
        let mail_hook = mail_id.clone();
        let wait_a_hook = wait_a_id.clone();
        let send_hook = send_id.clone();
        crate::runtime::process_tree::TEST_AFTER_ORDINARY_RESET_RETRY.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move || {
                let mut inner = state_hook.inner.lock().unwrap();
                let index = inner.find_session_index(&target_hook).unwrap();
                let pre_cfg =
                    crate::runtime::process_tree::dedicated_reset_runtime_config_snapshot(
                        &inner.sessions[index],
                    );
                let post_cfg = pre_cfg.after_runtime_retirement();
                let mut captured_mail =
                    crate::prompt_queue::QueuedTurnOwner::capture(&inner.sessions[index])
                        .expect("capture leading mail before delete");
                assert_eq!(captured_mail.prompt_id, mail_hook);
                captured_mail.required_queued_prompt =
                    Some((wait_a_owner.prompt_id.clone(), wait_a_owner.intent.clone()));
                captured_mail.displaced_receipted_wait_owner = Some(Box::new(wait_a_owner));
                let old_gen = inner.sessions[index].runtime_stop_generation;
                let new_gen = old_gen.wrapping_add(1).max(1);
                {
                    let record = inner.session_mut_by_index(index).unwrap();
                    record.runtime_stop_generation = new_gen;
                    record.runtime_stop_in_progress = false;
                    if let Some(wait) = record
                        .prompt_deliveries
                        .get_mut(&wait_a_hook)
                        .and_then(|d| d.wait_resume.as_mut())
                    {
                        crate::prompt_queue::wait_delivery::transfer_row_generation(wait, new_gen);
                    }
                    // Delete leading mailbox so A becomes the direct FIFO head.
                    record
                        .queued_prompts
                        .retain(|q| q.pending_prompt.id != mail_hook);
                    if lose_send {
                        record
                            .queued_prompts
                            .retain(|q| q.pending_prompt.id != send_hook);
                    }
                    sync_pending_prompts(record);
                }
                let transferred_a =
                    crate::runtime::process_tree::transfer_intact_displaced_wait_after_leading_mail_change(
                        &mut inner,
                        index,
                        true,
                        new_gen,
                        &captured_mail,
                    );
                if lose_send {
                    assert!(
                        transferred_a.is_none(),
                        "lost confirmed Send after mail deletion must refuse displaced transfer"
                    );
                    let (_, _, gen_after, _) =
                        crate::prompt_queue::wait_delivery::test_wait_attempt_state(
                            &inner.sessions[index],
                            &wait_a_hook,
                        )
                        .expect("wait A attempt state after lost-send refusal");
                    assert_eq!(gen_after, old_gen);
                } else {
                    assert!(
                        transferred_a.is_some(),
                        "intact A promoted to direct head after mail deletion must transfer"
                    );
                }
                let record = inner.session_mut_by_index(index).unwrap();
                record.clear_runtime();
                record.runtime_reset_required = false;
                let transferred_a = transferred_a.map(|mut nested| {
                    nested.expected_runtime_config = Some(post_cfg);
                    nested
                });
                Err(anyhow!(
                    crate::runtime::process_tree::OrdinaryQueueOwnerChanged::after_completed_reset_with_displaced_wait(
                        "ordinary queue owner changed during runtime reset",
                        Some(new_gen),
                        transferred_a,
                    )
                ))
            }));
        });

        boot.state
            .dispatch_boot_deferred_ordinary_wakes(deferred, &HashSet::new());

        if lose_send {
            assert!(
                new_prompts.try_recv().is_err(),
                "zero unauthorized starts when confirmed Send is lost during mail-delete reset"
            );
            let inner = boot.state.inner.lock().unwrap();
            let record = &inner.sessions[inner.find_session_index(&target).unwrap()];
            assert!(record.orchestrator_auto_dispatch_blocked);
        } else {
            let AcpRuntimeCommand::Prompt(wait_a_turn) = phase_sync::receive(
                &new_prompts,
                "mail deletion during cleanup delivers intact A directly once without Resume",
            ) else {
                panic!("expected wait A prompt first");
            };
            assert!(
                wait_a_turn
                    .prompt
                    .contains("Displaced receipted wait A after mail delete (intact)")
            );
            finish_active_session_turn(&boot.state, &target);

            let AcpRuntimeCommand::Prompt(send_turn) = phase_sync::receive(
                &new_prompts,
                "confirmed Send delivers once after A following mail deletion",
            ) else {
                panic!("expected Send prompt second");
            };
            assert!(
                send_turn
                    .prompt
                    .contains("Confirmed Human Send for mail-delete displaced A (intact)")
            );
            finish_active_session_turn(&boot.state, &target);
            assert!(new_prompts.try_recv().is_err());
            let inner = boot.state.inner.lock().unwrap();
            let record = &inner.sessions[inner.find_session_index(&target).unwrap()];
            assert!(!record.orchestrator_auto_dispatch_blocked);
            assert!(record.queued_prompts.is_empty());
        }
        boot.state.shutdown_persist_blocking();
    }

    // Part E (post-retirement, pre-promotion mailbox rewrite consuming
    // `CompletedDedicatedResetProof` via `Ok(None)` in `boot_deferral.rs`):
    // Reset completes cleanly (`Ok(Ready)` populates `CompletedDedicatedResetProof`
    // with transferred nested A and post-reset config), then `TEST_BEFORE_FRONT_RELAY_VALIDATION`
    // rewrites the leading mailbox in place BEFORE promotion -> `start_next_queued_turn_locked`
    // returns `Ok(None)` -> `boot_deferral.rs` adopts `proof.displaced_receipted_wait_owner`
    // and delivers rewritten mail -> A -> Send once each with zero RuntimeResetFailed.
    {
        struct CompleteResetOwnerHookGuard;
        impl Drop for CompleteResetOwnerHookGuard {
            fn drop(&mut self) {
                crate::runtime::process_tree::TEST_COMPLETE_ORDINARY_RESET_OWNER
                    .with(|slot| *slot.borrow_mut() = None);
                TEST_BEFORE_FRONT_RELAY_VALIDATION.with(|slot| *slot.borrow_mut() = None);
            }
        }
        let _guard = CompleteResetOwnerHookGuard;

        let (temp, _project_root, target, mailbox_id, _wait_id, _run_id) =
            seed_persisted_boot_wait("displaced-reset-post-retire-rewrite", true, false, false);
        let mailbox_id = mailbox_id.expect("unread mailbox seeded");
        let boot = boot_before_listen(temp.path());
        let (old_runtime, _old_prompts) =
            test_acp_runtime_handle(AcpAgent::Cursor, "displaced-reset-post-retire-old");
        let (new_runtime, new_prompts) =
            test_acp_runtime_handle(AcpAgent::Cursor, "displaced-reset-post-retire-new");
        boot.state
            .install_test_acp_runtime_override(AcpAgent::Cursor, new_runtime);
        boot.state
            .load_delegation_inventory_observed(|_| {})
            .expect("load inventory");

        let (wait_a_id, nonce_a) = {
            let mut inner = boot.state.inner.lock().unwrap();
            let index = inner.find_session_index(&target).unwrap();
            inner.sessions[index].runtime = SessionRuntime::Acp(old_runtime);
            inner.sessions[index].session.status = SessionStatus::Idle;
            inner.sessions[index].engram_mcp_installed =
                Some(crate::state::EngramMcpInstalledDescriptor {
                    binary_path: "/tmp/pre-reset-engram".to_owned(),
                    home: "/tmp/pre-reset-home".to_owned(),
                    actor_id: "test/actor".to_owned(),
                    actor_context: None,
                    store_key: None,
                });
            let wait_a_rec = crate::tests::session_stop_idle_wait::seeded_delegation_wait(
                "displaced-reset-post-retire-a",
                &target,
            );
            let wait_a_id = crate::prompt_queue::wait_delivery::queue(
                &mut inner,
                index,
                crate::prompt_queue::wait_delivery::Source::Delegation(&wait_a_rec),
                "Displaced receipted wait A after post-retire proof recapture".to_owned(),
            )
            .expect("wait A queued");
            let send_id = inner.next_message_id();
            let record = inner.session_mut_by_index(index).unwrap();
            let nonce_a = record.queued_prompt_durability_holds[&wait_a_id]
                .nonce
                .clone();
            queue_prompt_on_record_with_source(
                record,
                PendingPrompt {
                    engram_interrupted: false,
                    is_engram_retained: false,
                    attachments: Vec::new(),
                    id: send_id.clone(),
                    timestamp: stamp_now(),
                    text: "Confirmed Human Send for post-retire proof recapture".to_owned(),
                    expanded_text: None,
                    source: None,
                },
                Vec::new(),
                QueuedPromptSource::Human,
            );
            let send_intent = crate::prompt_queue::receipted_prompt_intent(
                record
                    .queued_prompts
                    .iter()
                    .find(|q| q.pending_prompt.id == send_id)
                    .unwrap(),
            );
            let mut owner =
                crate::prompt_queue::QueuedTurnOwner::capture(record).expect("capture wait A");
            owner.required_carriers.insert(send_id, send_intent);
            assert!(crate::prompt_queue::wait_delivery::activate_held_head(
                record, &owner
            ));
            sync_pending_prompts(record);
            boot.state.commit_locked(&mut inner).unwrap();
            (wait_a_id, nonce_a)
        };
        boot.state
            .settle_queued_prompt_durability(&target, &wait_a_id, &nonce_a, Ok(()));
        let mail_id = {
            let mut inner = boot.state.inner.lock().unwrap();
            let index = inner.find_session_index(&target).unwrap();
            let mail_id = inner.next_message_id();
            let record = inner.session_mut_by_index(index).unwrap();
            queue_prompt_on_record_with_source(
                record,
                PendingPrompt {
                    engram_interrupted: false,
                    is_engram_retained: false,
                    attachments: Vec::new(),
                    id: mail_id.clone(),
                    timestamp: stamp_now(),
                    text: format!("Recovered leading mailbox `{mailbox_id}`"),
                    expanded_text: None,
                    source: None,
                },
                Vec::new(),
                QueuedPromptSource::Mailbox,
            );
            let mail = record.queued_prompts.pop_back().unwrap();
            record.queued_prompts.push_front(mail);
            sync_pending_prompts(record);
            boot.state.commit_locked(&mut inner).unwrap();
            mail_id
        };

        let state_reset = boot.state.clone();
        let target_reset = target.clone();
        let wait_a_reset = wait_a_id.clone();
        crate::runtime::process_tree::TEST_COMPLETE_ORDINARY_RESET_OWNER.with(|slot| {
            *slot.borrow_mut() = Some(Box::new(move |ordinary| {
                let owner = ordinary.expect("ordinary mail owner passed into reset");
                let mut inner = state_reset.inner.lock().unwrap();
                let index = inner.find_session_index(&target_reset).unwrap();
                let pre_cfg = crate::runtime::process_tree::dedicated_reset_runtime_config_snapshot(
                    &inner.sessions[index],
                );
                let post_cfg = pre_cfg.after_runtime_retirement();
                let old_gen = inner.sessions[index].runtime_stop_generation;
                let new_gen = old_gen.wrapping_add(1).max(1);
                {
                    let record = inner.session_mut_by_index(index).unwrap();
                    record.runtime_stop_generation = new_gen;
                    record.runtime_stop_in_progress = false;
                    if let Some(wait) = record
                        .prompt_deliveries
                        .get_mut(&wait_a_reset)
                        .and_then(|d| d.wait_resume.as_mut())
                    {
                        crate::prompt_queue::wait_delivery::transfer_row_generation(wait, new_gen);
                    }
                }
                crate::runtime::process_tree::transfer_dedicated_reset_queue_owners(
                    &mut inner,
                    index,
                    true,
                    new_gen,
                    None,
                    Some(owner),
                )
                .expect("unchanged reset transfer populates CompletedDedicatedResetProof");
                let record = inner.session_mut_by_index(index).unwrap();
                record.clear_runtime();
                record.runtime_reset_required = false;
                owner.expected_runtime_config = Some(post_cfg.clone());
                if let Some(nested) = owner.displaced_receipted_wait_owner.as_deref_mut() {
                    nested.expected_runtime_config = Some(post_cfg);
                }
                Ok(())
            }));
        });

        let state_rewrite = boot.state.clone();
        let target_rewrite = target.clone();
        let mail_rewrite = mail_id.clone();
        let mailbox_rewrite = mailbox_id.clone();
        TEST_BEFORE_FRONT_RELAY_VALIDATION.with(|slot| {
            *slot.borrow_mut() = Some(Arc::new(move || {
                let mut inner = state_rewrite.inner.lock().unwrap();
                let index = inner.find_session_index(&target_rewrite).unwrap();
                let record = inner.session_mut_by_index(index).unwrap();
                let mail_row = record
                    .queued_prompts
                    .iter_mut()
                    .find(|q| q.pending_prompt.id == mail_rewrite)
                    .unwrap();
                mail_row.pending_prompt.text =
                    format!("Post-retirement pre-promotion rewritten mailbox `{mailbox_rewrite}`");
                sync_pending_prompts(record);
            }));
        });

        let deferred = boot
            .state
            .release_boot_queue_predecessors_and_wake_continuations();
        boot.state
            .dispatch_boot_deferred_ordinary_wakes(deferred, &HashSet::new());

        let AcpRuntimeCommand::Prompt(mail_turn) = phase_sync::receive(
            &new_prompts,
            "Ok(None) proof recapture must deliver post-retirement rewritten mail once",
        ) else {
            panic!("expected rewritten mail prompt first");
        };
        assert!(
            mail_turn
                .prompt
                .contains("Post-retirement pre-promotion rewritten mailbox")
        );
        finish_active_session_turn(&boot.state, &target);

        let AcpRuntimeCommand::Prompt(wait_a_turn) = phase_sync::receive(
            &new_prompts,
            "after post-retirement rewritten mail completes, A delivers once",
        ) else {
            panic!("expected wait A prompt second");
        };
        assert!(
            wait_a_turn
                .prompt
                .contains("Displaced receipted wait A after post-retire proof recapture")
        );
        finish_active_session_turn(&boot.state, &target);

        let AcpRuntimeCommand::Prompt(send_turn) = phase_sync::receive(
            &new_prompts,
            "confirmed Send delivers once after A following Ok(None) proof recapture",
        ) else {
            panic!("expected Send prompt third");
        };
        assert!(
            send_turn
                .prompt
                .contains("Confirmed Human Send for post-retire proof recapture")
        );
        finish_active_session_turn(&boot.state, &target);
        assert!(new_prompts.try_recv().is_err());
        {
            let inner = boot.state.inner.lock().unwrap();
            let record = &inner.sessions[inner.find_session_index(&target).unwrap()];
            assert!(!record.orchestrator_auto_dispatch_blocked);
            assert!(record.queued_prompts.is_empty());
        }
        boot.state.shutdown_persist_blocking();
    }
}

#[cfg(windows)]
#[test]
fn windows_dedicated_job_reset_rebinds_linked_b_and_pauses_automatic_drain_on_head_or_owner_change()
{
    use crate::tests::delegation_process_cleanup::ProductionWorkerTree;

    fn run_while_cleanup_gated<T, B, R, F, P>(
        claimed_rx: &mpsc::Receiver<()>,
        release_tx: mpsc::Sender<()>,
        reset_handle: std::thread::JoinHandle<R>,
        old: &ProductionWorkerTree,
        claim_label: &str,
        worker_label: &str,
        worker_fn: F,
        before_release: P,
    ) -> (T, B, R)
    where
        T: Send + 'static,
        F: FnOnce() -> T + Send + 'static,
        P: FnOnce() -> B,
    {
        let claim_outcome = phase_sync::receive_before_cleanup(claimed_rx, claim_label);
        let (worker_outcome, worker_join, pre_release_obs) = if claim_outcome.is_ok() {
            let (worker_tx, worker_rx) = mpsc::channel();
            let worker = std::thread::spawn(move || {
                let _ = worker_tx.send(worker_fn());
            });
            let worker_outcome = phase_sync::receive_before_cleanup(&worker_rx, worker_label);
            let pre_release_obs = Some(before_release());
            (Some(worker_outcome), Some(worker), pre_release_obs)
        } else {
            (None, None, None)
        };
        let _ = release_tx.send(());
        let worker_join = worker_join.map(std::thread::JoinHandle::join);
        let reset_join = reset_handle.join();
        old.await_exit();
        old.assert_peers_exited();
        assert!(old.tree.is_confirmed());
        claim_outcome.expect(claim_label);
        let worker_value = worker_outcome
            .expect("worker runs after claim succeeds")
            .expect(worker_label);
        worker_join
            .expect("worker handle exists after claim succeeds")
            .expect("cleanup-gated worker thread joins");
        let reset_value = reset_join.expect("dedicated reset thread joins");
        (
            worker_value,
            pre_release_obs.expect("pre-release observation runs after claim succeeds"),
            reset_value,
        )
    }

    // Case 1 (Real Windows dedicated reset sibling transfer): test BOTH early-ACK
    // B AND mid-reset ACK B on a real dedicated job with `cleanup_gate`
    // synchronization (`claimed_tx` / `release_rx`) and pre-reset installed Engram
    // MCP retired by `clear_runtime()`.
    for ack_mode in ["early", "mid-reset"] {
        let fixture = seed_idle_acp_session_with_dormant_mailbox(&format!(
            "win-real-job-sibling-transfer-{ack_mode}"
        ));
        let (new_runtime, new_prompts) = test_acp_runtime_handle(
            AcpAgent::Cursor,
            &format!("win-real-job-sibling-next-{ack_mode}"),
        );
        fixture
            .state
            .install_test_acp_runtime_override(AcpAgent::Cursor, new_runtime);

        let (wait_a_id, nonce_a, wait_b_id, nonce_b, prior_stop) = {
            let mut inner = fixture.state.inner.lock().unwrap();
            inner.delegation_waits.push(
                crate::tests::session_stop_idle_wait::seeded_delegation_wait(
                    &format!("win-real-sibling-a-{ack_mode}"),
                    &fixture.target,
                ),
            );
            inner.delegation_waits.push(
                crate::tests::session_stop_idle_wait::seeded_delegation_wait(
                    &format!("win-real-sibling-b-{ack_mode}"),
                    &fixture.target,
                ),
            );
            let refresh = crate::delegations::refresh_delegation_waits_locked(&mut inner);
            assert_eq!(refresh.dispatch_parents.len(), 2);
            fixture.state.commit_locked(&mut inner).unwrap();
            let wait_a_id = refresh.dispatch_parents[0].1.clone();
            let wait_b_id = refresh.dispatch_parents[1].1.clone();
            let index = inner.find_session_index(&fixture.target).unwrap();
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
            let prior_stop = inner.sessions[index].runtime_stop_generation;
            (wait_a_id, nonce_a, wait_b_id, nonce_b, prior_stop)
        };
        if ack_mode == "early" {
            // B acknowledges before A's dedicated reset runs.
            fixture.state.settle_queued_prompt_durability(
                &fixture.target,
                &wait_b_id,
                &nonce_b,
                Ok(()),
            );
        }

        // Attach a real dedicated job tree requiring reset and arm `cleanup_gate`.
        let job_temp = TestTempRoot::create(&format!("win-real-job-sibling-tree-{ack_mode}"));
        let mut spawn_state = fixture.state.clone();
        spawn_state.agent_runtime_spawning_enabled = true;
        let old =
            ProductionWorkerTree::spawn(&spawn_state, &fixture.target, job_temp.path(), false);
        spawn_state.agent_runtime_spawning_enabled = false;
        {
            let mut inner = fixture.state.inner.lock().unwrap();
            let index = inner.find_session_index(&fixture.target).unwrap();
            let record = inner.session_mut_by_index(index).unwrap();
            record.session.status = SessionStatus::Idle;
            record.runtime_reset_required = true;
            record.engram_mcp_installed = Some(crate::state::EngramMcpInstalledDescriptor {
                binary_path: "/opt/engram".to_owned(),
                home: "/tmp/engram-home".to_owned(),
                actor_id: "dev/coder".to_owned(),
                actor_context: None,
                store_key: None,
            });
            fixture.state.commit_locked(&mut inner).unwrap();
        }
        let (claimed_tx, claimed_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        *old.tree.cleanup_gate.lock().unwrap() = Some(crate::session::TestStopFenceGate {
            claimed_tx,
            release_rx,
        });

        let state_a = fixture.state.clone();
        let target_session = fixture.target.clone();
        let wait_a_for_thread = wait_a_id.clone();
        let handle = std::thread::spawn(move || {
            state_a.settle_queued_prompt_durability(
                &target_session,
                &wait_a_for_thread,
                &nonce_a,
                Ok(()),
            );
        });

        let worker_state = fixture.state.clone();
        let worker_target = fixture.target.clone();
        let worker_wait_a = wait_a_id.clone();
        let worker_wait_b = wait_b_id.clone();
        let worker_nonce_b = nonce_b.clone();
        let worker_mid_reset = ack_mode == "mid-reset";
        let ((cancel_res, b_parked), mail_started_before_release, ()) = run_while_cleanup_gated(
            &claimed_rx,
            release_tx,
            handle,
            &old,
            "real Windows dedicated reset claimed job cleanup",
            "cancel A, optional mid-reset ACK B, and locked observation complete while dedicated cleanup is gated",
            move || {
                let cancel_res = worker_state.cancel_queued_prompt(&worker_target, &worker_wait_a);
                let b_parked = if cancel_res.is_ok() && worker_mid_reset {
                    worker_state.settle_queued_prompt_durability(
                        &worker_target,
                        &worker_wait_b,
                        &worker_nonce_b,
                        Ok(()),
                    );
                    let inner = worker_state.inner.lock().unwrap();
                    Some(
                        inner
                            .wait_behind_predecessor_wakes
                            .contains_key(&worker_wait_b),
                    )
                } else {
                    None
                };
                (cancel_res, b_parked)
            },
            || new_prompts.try_recv().is_ok(),
        );
        cancel_res.expect("cancel wait A during real job cleanup");
        assert!(
            !mail_started_before_release,
            "leading mailbox M must not start before dedicated cleanup releases"
        );
        if ack_mode == "mid-reset" {
            assert_eq!(
                b_parked,
                Some(true),
                "mid-reset ACKed B must stay parked while real DedicatedReset is in flight"
            );
        }

        let AcpRuntimeCommand::Prompt(mail_turn) = phase_sync::receive(
            &new_prompts,
            "real Windows reset rebind transfers to linked B and promotes M",
        ) else {
            panic!("expected leading mailbox M first");
        };
        assert!(mail_turn.prompt.contains(&fixture.mailbox_id));

        {
            let inner = fixture.state.inner.lock().unwrap();
            let record = &inner.sessions[inner.find_session_index(&fixture.target).unwrap()];
            assert!(record.runtime_stop_generation > prior_stop);
            assert!(!record.orchestrator_auto_dispatch_blocked);
        }

        finish_active_session_turn(&fixture.state, &fixture.target);
        let AcpRuntimeCommand::Prompt(wait_b_turn) = phase_sync::receive(
            &new_prompts,
            "surviving linked B delivers once after M completes",
        ) else {
            panic!("expected wait B turn second");
        };
        assert!(
            wait_b_turn
                .prompt
                .contains(&format!("win-real-sibling-b-{ack_mode}"))
        );
        finish_active_session_turn(&fixture.state, &fixture.target);
        assert!(new_prompts.try_recv().is_err());
        fixture.state.shutdown_persist_blocking();
    }

    // Case 2 (Real Windows automatic drain pause — head-change and owner-swap):
    // plain automatic drains (`owner: None`) have no
    // `completed_reset_stop_generation` consumer, so BOTH head change
    // (`!same_context`) and in-place owner rewrite (`same_context` + owner
    // mismatch) confirm job cleanup AND pause with visible, resumable
    // `RuntimeResetFailed`.
    for mode in ["head-change", "owner-swap"] {
        let fixture =
            seed_idle_acp_session_with_dormant_mailbox(&format!("win-real-auto-drain-{mode}"));
        let (new_runtime, new_prompts) = test_acp_runtime_handle(
            AcpAgent::Cursor,
            &format!("win-real-auto-drain-next-{mode}"),
        );
        fixture
            .state
            .install_test_acp_runtime_override(AcpAgent::Cursor, new_runtime);

        let (head_id, second_id) = {
            let mut inner = fixture.state.inner.lock().unwrap();
            let index = inner.find_session_index(&fixture.target).unwrap();
            let head_id = inner.sessions[index].queued_prompts[0]
                .pending_prompt
                .id
                .clone();
            let second_id = inner.next_message_id();
            let record = inner.session_mut_by_index(index).unwrap();
            queue_orchestrator_prompt_on_record(
                record,
                PendingPrompt {
                    engram_interrupted: false,
                    is_engram_retained: false,
                    attachments: Vec::new(),
                    id: second_id.clone(),
                    timestamp: stamp_now(),
                    text: format!("Surviving follow-up prompt ({mode})"),
                    expanded_text: None,
                    source: None,
                },
                Vec::new(),
            );
            fixture.state.commit_locked(&mut inner).unwrap();
            (head_id, second_id)
        };

        let job_temp = TestTempRoot::create(&format!("win-real-auto-drain-tree-{mode}"));
        let mut spawn_state = fixture.state.clone();
        spawn_state.agent_runtime_spawning_enabled = true;
        let old =
            ProductionWorkerTree::spawn(&spawn_state, &fixture.target, job_temp.path(), false);
        spawn_state.agent_runtime_spawning_enabled = false;
        {
            let mut inner = fixture.state.inner.lock().unwrap();
            let index = inner.find_session_index(&fixture.target).unwrap();
            let record = inner.session_mut_by_index(index).unwrap();
            record.session.status = SessionStatus::Idle;
            record.runtime_reset_required = true;
            fixture.state.commit_locked(&mut inner).unwrap();
        }
        let (claimed_tx, claimed_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        *old.tree.cleanup_gate.lock().unwrap() = Some(crate::session::TestStopFenceGate {
            claimed_tx,
            release_rx,
        });

        let state_drain = fixture.state.clone();
        let target_drain = fixture.target.clone();
        let handle = std::thread::spawn(move || {
            state_drain.dispatch_next_queued_turn_with_prompt(&target_drain, false)
        });

        let worker_state = fixture.state.clone();
        let worker_target = fixture.target.clone();
        let worker_sender = fixture.sender.clone();
        let worker_head_id = head_id.clone();
        let ((), (), drain_result) = run_while_cleanup_gated(
            &claimed_rx,
            release_tx,
            handle,
            &old,
            "automatic drain claimed real Windows job cleanup",
            "automatic drain head-change or owner-swap completes while dedicated cleanup is gated",
            move || match mode {
                "head-change" => {
                    worker_state
                        .cancel_queued_prompt(&worker_target, &worker_head_id)
                        .expect("cancel leading head during automatic drain cleanup");
                }
                "owner-swap" => {
                    // Append a real second unread mailbox message and coalesce the
                    // head mailbox wake in place so the head ID stays identical while
                    // the real store-backed mailbox boundary changes (`#2` + new topic).
                    let appended_2 = worker_state
                        .mailbox_store
                        .append(&MailboxAppendInput {
                            sender_session_id: worker_sender.clone(),
                            sender_name: "Sender".to_owned(),
                            target_session_id: worker_target.clone(),
                            target_name: "Target".to_owned(),
                            body: "Second unread message for owner-swap".to_owned(),
                            idempotency_key: "win-real-auto-drain-owner-swap-mail-2".to_owned(),
                            topic: Some("Updated owner-swap topic".to_owned()),
                            state_stamp: None,
                        })
                        .expect("append second unread message during cleanup");
                    assert_eq!(appended_2.sequence, 2);
                    assert!(
                        worker_state
                            .queue_mailbox_wakeups_for_session(
                                &worker_target,
                                vec![MailboxUnreadWakeup {
                                    mailbox_id: appended_2.mailbox_id.clone(),
                                    message_id: appended_2.message_id.clone(),
                                    sequence: appended_2.sequence,
                                    unread_count: 2,
                                    sender_session_id: worker_sender.clone(),
                                    sender_name: "Sender".to_owned(),
                                    topic: Some("Updated owner-swap topic".to_owned()),
                                    typed_test_request: false,
                                }],
                                MailboxWakeupRecovery::NeverWoken,
                            )
                            .expect("coalesce updated mailbox wake in place")
                    );
                    let inner = worker_state.inner.lock().unwrap();
                    let record = &inner.sessions[inner.find_session_index(&worker_target).unwrap()];
                    assert_eq!(
                        record.queued_prompts[0].pending_prompt.id, worker_head_id,
                        "owner-swap must keep the same head prompt ID while changing its mailbox boundary"
                    );
                }
                _ => unreachable!(),
            },
            || (),
        );
        assert!(
            drain_result.is_err(),
            "automatic drain ({mode}) must surface reset change error instead of silently stalling"
        );
        assert!(new_prompts.try_recv().is_err());

        {
            let inner = fixture.state.inner.lock().unwrap();
            let record = &inner.sessions[inner.find_session_index(&fixture.target).unwrap()];
            assert!(
                record.orchestrator_auto_dispatch_blocked,
                "automatic drain ({mode}) must pause auto-dispatch visibly"
            );
            assert_eq!(
                record.queue_pause_reason.as_ref().map(|r| r.cause),
                Some(QueuePauseCause::RuntimeResetFailed)
            );
        }

        // Explicit Resume cleanly recovers the paused queue.
        let resumed = fixture
            .state
            .dispatch_next_queued_turn_with_prompt(&fixture.target, true)
            .expect("explicit Resume succeeds after RuntimeResetFailed")
            .expect("explicit Resume starts remaining prompt");
        let _ = deliver_turn_dispatch(&fixture.state, resumed.dispatch);
        let AcpRuntimeCommand::Prompt(turn) = phase_sync::receive(
            &new_prompts,
            "explicit Resume delivers after RuntimeResetFailed",
        ) else {
            panic!("expected resumed prompt");
        };
        if mode == "head-change" {
            assert!(turn.prompt.contains("Surviving follow-up prompt"));
            let _ = second_id;
        } else {
            assert!(
                turn.prompt.contains(&fixture.mailbox_id)
                    && turn.prompt.contains("#2")
                    && turn.prompt.contains("Updated owner-swap topic"),
                "explicit Resume after owner-swap must deliver the exact updated mailbox boundary once: {}",
                turn.prompt
            );
            finish_active_session_turn(&fixture.state, &fixture.target);
            let AcpRuntimeCommand::Prompt(followup_turn) = phase_sync::receive(
                &new_prompts,
                "follow-up prompt runs after resumed owner-swap mailbox boundary",
            ) else {
                panic!("expected follow-up prompt");
            };
            assert!(followup_turn.prompt.contains("Surviving follow-up prompt"));
        }
        finish_active_session_turn(&fixture.state, &fixture.target);
        assert!(new_prompts.try_recv().is_err());
        fixture.state.shutdown_persist_blocking();
    }

    // Case 3 (Real Windows dedicated reset for standalone empty-queue row owner
    // A -> linked B): A settles in an empty queue (`row_activation`, no leading
    // mailbox), linked B settles behind A, A's ACK triggers `wake_receipted_owner`
    // and claims real dedicated job cleanup, A is cancelled off-lock while B
    // ACKs mid-reset -> retirement atomically promotes B and delivers B once
    // without pausing `RuntimeResetFailed`.
    {
        let temp = TestTempRoot::create("win-real-job-standalone-a-b");
        let boot = boot_before_listen(temp.path());
        boot.state
            .run_post_listen_boot()
            .expect("post-listen boot completes");
        let target = create_cursor_session(&boot.state, "win-real-job-standalone-parent");
        let (new_runtime, new_prompts) =
            test_acp_runtime_handle(AcpAgent::Cursor, "win-real-job-standalone-next");
        boot.state
            .install_test_acp_runtime_override(AcpAgent::Cursor, new_runtime);

        let (wait_a_id, nonce_a, wait_b_id, nonce_b, prior_stop) = {
            let mut inner = boot.state.inner.lock().unwrap();
            inner.delegation_waits.push(
                crate::tests::session_stop_idle_wait::seeded_delegation_wait(
                    "win-real-standalone-a",
                    &target,
                ),
            );
            inner.delegation_waits.push(
                crate::tests::session_stop_idle_wait::seeded_delegation_wait(
                    "win-real-standalone-b",
                    &target,
                ),
            );
            let refresh = crate::delegations::refresh_delegation_waits_locked(&mut inner);
            assert_eq!(refresh.dispatch_parents.len(), 2);
            boot.state.commit_locked(&mut inner).unwrap();
            let wait_a_id = refresh.dispatch_parents[0].1.clone();
            let wait_b_id = refresh.dispatch_parents[1].1.clone();
            let index = inner.find_session_index(&target).unwrap();
            assert!(crate::prompt_queue::wait_delivery::has_row_activation(
                &inner.sessions[index],
                &wait_a_id
            ));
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
            let prior_stop = inner.sessions[index].runtime_stop_generation;
            (wait_a_id, nonce_a, wait_b_id, nonce_b, prior_stop)
        };

        let job_temp = TestTempRoot::create("win-real-job-standalone-tree");
        let mut spawn_state = boot.state.clone();
        spawn_state.agent_runtime_spawning_enabled = true;
        let old = ProductionWorkerTree::spawn(&spawn_state, &target, job_temp.path(), false);
        spawn_state.agent_runtime_spawning_enabled = false;
        {
            let mut inner = boot.state.inner.lock().unwrap();
            let index = inner.find_session_index(&target).unwrap();
            let record = inner.session_mut_by_index(index).unwrap();
            record.session.status = SessionStatus::Idle;
            record.runtime_reset_required = true;
            boot.state.commit_locked(&mut inner).unwrap();
        }
        let (claimed_tx, claimed_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        *old.tree.cleanup_gate.lock().unwrap() = Some(crate::session::TestStopFenceGate {
            claimed_tx,
            release_rx,
        });

        let state_a = boot.state.clone();
        let target_session = target.clone();
        let wait_a_for_thread = wait_a_id.clone();
        let handle = std::thread::spawn(move || {
            state_a.settle_queued_prompt_durability(
                &target_session,
                &wait_a_for_thread,
                &nonce_a,
                Ok(()),
            );
        });

        let worker_state = boot.state.clone();
        let worker_target = target.clone();
        let worker_wait_a = wait_a_id.clone();
        let worker_wait_b = wait_b_id.clone();
        let worker_nonce_b = nonce_b.clone();
        let ((cancel_res, b_parked), prompt_before_release, ()) = run_while_cleanup_gated(
            &claimed_rx,
            release_tx,
            handle,
            &old,
            "standalone row-owner A claimed real Windows dedicated job cleanup",
            "cancel standalone A, mid-reset ACK B, and locked observation complete while cleanup is gated",
            move || {
                let cancel_res = worker_state.cancel_queued_prompt(&worker_target, &worker_wait_a);
                let b_parked = if cancel_res.is_ok() {
                    worker_state.settle_queued_prompt_durability(
                        &worker_target,
                        &worker_wait_b,
                        &worker_nonce_b,
                        Ok(()),
                    );
                    let inner = worker_state.inner.lock().unwrap();
                    inner
                        .wait_behind_predecessor_wakes
                        .contains_key(&worker_wait_b)
                } else {
                    false
                };
                (cancel_res, b_parked)
            },
            || new_prompts.try_recv().is_ok(),
        );
        cancel_res.expect("cancel standalone A during real job cleanup");
        assert!(
            b_parked,
            "mid-reset ACKed B must stay parked behind standalone A's real DedicatedReset"
        );
        assert!(
            !prompt_before_release,
            "linked B must not start before standalone A's dedicated cleanup releases"
        );

        let AcpRuntimeCommand::Prompt(wait_b_turn) = phase_sync::receive(
            &new_prompts,
            "standalone A reset rebind delivers linked B once on new runtime",
        ) else {
            panic!("expected wait B prompt");
        };
        assert!(wait_b_turn.prompt.contains("win-real-standalone-b"));
        {
            let inner = boot.state.inner.lock().unwrap();
            let record = &inner.sessions[inner.find_session_index(&target).unwrap()];
            assert!(record.runtime_stop_generation > prior_stop);
            assert!(!record.orchestrator_auto_dispatch_blocked);
        }
        finish_active_session_turn(&boot.state, &target);
        assert!(new_prompts.try_recv().is_err());
        boot.state.shutdown_persist_blocking();
    }

    // Case 4 (Post-boot write-ahead ACK path with cancel A during real
    // Windows dedicated job reset): A already has an acknowledged write-ahead
    // (`HandingOff`), linked B sits behind A, `dispatch_after_write_ahead`
    // routes through `wake_receipted_owner`, A is cancelled during real job
    // cleanup while B ACKs mid-reset -> retirement transfers to linked B once
    // without layering another write-ahead or pausing `RuntimeResetFailed`.
    {
        let temp = TestTempRoot::create("win-real-job-write-ahead-ack-a-b");
        let boot = boot_before_listen(temp.path());
        boot.state
            .run_post_listen_boot()
            .expect("post-listen boot completes");
        let target = create_cursor_session(&boot.state, "win-real-job-wa-ack-parent");
        let (new_runtime, new_prompts) =
            test_acp_runtime_handle(AcpAgent::Cursor, "win-real-job-wa-ack-next");
        boot.state
            .install_test_acp_runtime_override(AcpAgent::Cursor, new_runtime);

        let (wait_a_id, nonce_a, wait_b_id, nonce_b, prior_stop) = {
            let mut inner = boot.state.inner.lock().unwrap();
            inner.delegation_waits.push(
                crate::tests::session_stop_idle_wait::seeded_delegation_wait(
                    "win-real-wa-ack-a",
                    &target,
                ),
            );
            inner.delegation_waits.push(
                crate::tests::session_stop_idle_wait::seeded_delegation_wait(
                    "win-real-wa-ack-b",
                    &target,
                ),
            );
            let refresh = crate::delegations::refresh_delegation_waits_locked(&mut inner);
            assert_eq!(refresh.dispatch_parents.len(), 2);
            let wait_a_id = refresh.dispatch_parents[0].1.clone();
            let wait_b_id = refresh.dispatch_parents[1].1.clone();
            let index = inner.find_session_index(&target).unwrap();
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
            let prior_stop = inner.sessions[index].runtime_stop_generation;
            // Temporarily fence boot readiness so settling wait A's row durability
            // consumes `row_activation` into `attempt_activation` through the real
            // production path without immediately starting a turn.
            inner.boot_queue_predecessors_ready = false;
            boot.state.commit_locked(&mut inner).unwrap();
            (wait_a_id, nonce_a, wait_b_id, nonce_b, prior_stop)
        };
        boot.state
            .settle_queued_prompt_durability(&target, &wait_a_id, &nonce_a, Ok(()));
        let write_ahead_a = {
            let mut inner = boot.state.inner.lock().unwrap();
            inner.boot_deferred_ordinary_wakes.remove(&target);
            inner.boot_queue_predecessors_ready = true;
            let index = inner.find_session_index(&target).unwrap();
            let record = inner.session_mut_by_index(index).unwrap();
            let mut delivery_a = record.prompt_deliveries.get(&wait_a_id).unwrap().clone();
            delivery_a.disposition = crate::prompt_queue::PromptDeliveryDisposition::HandingOff;
            delivery_a.write_ahead_acknowledged = true;
            let write_ahead_a = delivery_a.write_ahead.clone();
            record
                .prompt_deliveries
                .insert_mut(wait_a_id.clone(), delivery_a);
            boot.state.commit_locked(&mut inner).unwrap();
            write_ahead_a
        };

        let job_temp = TestTempRoot::create("win-real-job-wa-ack-tree");
        let mut spawn_state = boot.state.clone();
        spawn_state.agent_runtime_spawning_enabled = true;
        let old = ProductionWorkerTree::spawn(&spawn_state, &target, job_temp.path(), false);
        spawn_state.agent_runtime_spawning_enabled = false;
        {
            let mut inner = boot.state.inner.lock().unwrap();
            let index = inner.find_session_index(&target).unwrap();
            let record = inner.session_mut_by_index(index).unwrap();
            record.session.status = SessionStatus::Idle;
            record.runtime_reset_required = true;
            boot.state.commit_locked(&mut inner).unwrap();
        }
        let (claimed_tx, claimed_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        *old.tree.cleanup_gate.lock().unwrap() = Some(crate::session::TestStopFenceGate {
            claimed_tx,
            release_rx,
        });

        let state_a = boot.state.clone();
        let target_session = target.clone();
        let wait_a_for_thread = wait_a_id.clone();
        let wa_for_thread = write_ahead_a.clone();
        let handle = std::thread::spawn(move || {
            state_a.dispatch_after_write_ahead(
                &target_session,
                &wait_a_for_thread,
                &wa_for_thread,
                None,
            );
        });

        let worker_state = boot.state.clone();
        let worker_target = target.clone();
        let worker_wait_a = wait_a_id.clone();
        let worker_wait_b = wait_b_id.clone();
        let worker_nonce_b = nonce_b.clone();
        let (cancel_res, (), ()) = run_while_cleanup_gated(
            &claimed_rx,
            release_tx,
            handle,
            &old,
            "write-ahead ACK A claimed real Windows dedicated job cleanup",
            "cancel write-ahead A and mid-reset ACK B complete while cleanup is gated",
            move || {
                let cancel_res = worker_state.cancel_queued_prompt(&worker_target, &worker_wait_a);
                if cancel_res.is_ok() {
                    worker_state.settle_queued_prompt_durability(
                        &worker_target,
                        &worker_wait_b,
                        &worker_nonce_b,
                        Ok(()),
                    );
                }
                cancel_res
            },
            || (),
        );
        cancel_res.expect("cancel write-ahead A during real job cleanup");

        let AcpRuntimeCommand::Prompt(wait_b_turn) = phase_sync::receive(
            &new_prompts,
            "write-ahead ACK reset rebind delivers linked B once on new runtime",
        ) else {
            panic!("expected wait B prompt");
        };
        assert!(wait_b_turn.prompt.contains("win-real-wa-ack-b"));
        {
            let inner = boot.state.inner.lock().unwrap();
            let record = &inner.sessions[inner.find_session_index(&target).unwrap()];
            assert!(record.runtime_stop_generation > prior_stop);
            assert!(!record.orchestrator_auto_dispatch_blocked);
        }
        finish_active_session_turn(&boot.state, &target);
        assert!(new_prompts.try_recv().is_err());
        boot.state.shutdown_persist_blocking();
    }

    // Case 5 (`wake_receipted_owner` with A still queued behind a
    // new head inserted during real Windows dedicated job reset): does NOT jump
    // the new head, visibly pauses auto-dispatch with `RuntimeResetFailed`, and
    // explicit operator `Resume` recovers the queue in FIFO order.
    {
        let temp = TestTempRoot::create("win-real-job-receipted-new-head-pause");
        let boot = boot_before_listen(temp.path());
        boot.state
            .run_post_listen_boot()
            .expect("post-listen boot completes");
        let target = create_cursor_session(&boot.state, "win-real-job-new-head-parent");
        let (new_runtime, new_prompts) =
            test_acp_runtime_handle(AcpAgent::Cursor, "win-real-job-new-head-next");
        boot.state
            .install_test_acp_runtime_override(AcpAgent::Cursor, new_runtime);

        let (wait_a_id, nonce_a, prior_stop) = {
            let mut inner = boot.state.inner.lock().unwrap();
            inner.delegation_waits.push(
                crate::tests::session_stop_idle_wait::seeded_delegation_wait(
                    "win-real-new-head-a",
                    &target,
                ),
            );
            let refresh = crate::delegations::refresh_delegation_waits_locked(&mut inner);
            assert_eq!(refresh.dispatch_parents.len(), 1);
            boot.state.commit_locked(&mut inner).unwrap();
            let wait_a_id = refresh.dispatch_parents[0].1.clone();
            let index = inner.find_session_index(&target).unwrap();
            let nonce_a = inner.sessions[index]
                .queued_prompt_durability_holds
                .get(&wait_a_id)
                .unwrap()
                .nonce
                .clone();
            let prior_stop = inner.sessions[index].runtime_stop_generation;
            (wait_a_id, nonce_a, prior_stop)
        };

        let job_temp = TestTempRoot::create("win-real-job-new-head-tree");
        let mut spawn_state = boot.state.clone();
        spawn_state.agent_runtime_spawning_enabled = true;
        let old = ProductionWorkerTree::spawn(&spawn_state, &target, job_temp.path(), false);
        spawn_state.agent_runtime_spawning_enabled = false;
        {
            let mut inner = boot.state.inner.lock().unwrap();
            let index = inner.find_session_index(&target).unwrap();
            let record = inner.session_mut_by_index(index).unwrap();
            record.session.status = SessionStatus::Idle;
            record.runtime_reset_required = true;
            boot.state.commit_locked(&mut inner).unwrap();
        }
        let (claimed_tx, claimed_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        *old.tree.cleanup_gate.lock().unwrap() = Some(crate::session::TestStopFenceGate {
            claimed_tx,
            release_rx,
        });

        let state_a = boot.state.clone();
        let target_session = target.clone();
        let wait_a_for_thread = wait_a_id.clone();
        let handle = std::thread::spawn(move || {
            state_a.settle_queued_prompt_durability(
                &target_session,
                &wait_a_for_thread,
                &nonce_a,
                Ok(()),
            );
        });

        let worker_state = boot.state.clone();
        let worker_target = target.clone();
        let ((), (), ()) = run_while_cleanup_gated(
            &claimed_rx,
            release_tx,
            handle,
            &old,
            "standalone A claimed real Windows dedicated job cleanup before new head",
            "insert intervening head prompt ahead of A while cleanup is gated",
            move || {
                // Insert a new User prompt ahead of A while cleanup is held -> A stays
                // queued behind the new head.
                let mut inner = worker_state.inner.lock().unwrap();
                let index = inner.find_session_index(&worker_target).unwrap();
                let new_head_id = inner.next_message_id();
                let record = inner.session_mut_by_index(index).unwrap();
                queue_prompt_on_record_with_source(
                    record,
                    PendingPrompt {
                        engram_interrupted: false,
                        is_engram_retained: false,
                        attachments: Vec::new(),
                        id: new_head_id,
                        timestamp: stamp_now(),
                        text: "Intervening head prompt ahead of A".to_owned(),
                        expanded_text: None,
                        source: None,
                    },
                    Vec::new(),
                    QueuedPromptSource::User,
                );
                let inserted = record
                    .queued_prompts
                    .pop_back()
                    .expect("newly queued intervening prompt");
                record.queued_prompts.push_front(inserted);
                sync_pending_prompts(record);
                worker_state.commit_locked(&mut inner).unwrap();
            },
            || (),
        );
        assert!(
            new_prompts.try_recv().is_err(),
            "wake_receipted_owner must never jump over the new head"
        );
        {
            let inner = boot.state.inner.lock().unwrap();
            let record = &inner.sessions[inner.find_session_index(&target).unwrap()];
            assert!(record.runtime_stop_generation > prior_stop);
            assert!(
                record.orchestrator_auto_dispatch_blocked,
                "session must be visibly paused when A remains queued behind a new head after completed reset"
            );
            assert_eq!(
                record.queue_pause_reason.as_ref().map(|r| r.cause),
                Some(QueuePauseCause::RuntimeResetFailed)
            );
        }
        // Explicit operator Resume recovers the queue in FIFO order (new head first).
        let resumed = boot
            .state
            .dispatch_next_queued_turn_with_prompt(&target, true)
            .expect("explicit Resume succeeds after RuntimeResetFailed")
            .expect("explicit Resume starts intervening head prompt");
        let _ = deliver_turn_dispatch(&boot.state, resumed.dispatch);
        let AcpRuntimeCommand::Prompt(head_turn) = phase_sync::receive(
            &new_prompts,
            "explicit Resume delivers intervening head first in FIFO order",
        ) else {
            panic!("expected intervening head prompt");
        };
        assert!(
            head_turn
                .prompt
                .contains("Intervening head prompt ahead of A")
        );
        finish_active_session_turn(&boot.state, &target);
        boot.state.shutdown_persist_blocking();
    }

    // Case 6 (Unchanged standalone receipted wait A completing its own real
    // Windows dedicated job reset): A stays intact at FIFO head with unchanged
    // receipt/config/epochs; `transfer_dedicated_reset_queue_owners` atomically
    // transfers `attempt_activation.stop_generation` alongside `owner`, and A
    // starts ONCE on the new runtime with ZERO `RuntimeResetFailed` pause.
    {
        let temp = TestTempRoot::create("win-real-job-unchanged-standalone-a");
        let boot = boot_before_listen(temp.path());
        boot.state
            .run_post_listen_boot()
            .expect("post-listen boot completes");
        let target = create_cursor_session(&boot.state, "win-real-job-unchanged-parent");
        let (new_runtime, new_prompts) =
            test_acp_runtime_handle(AcpAgent::Cursor, "win-real-job-unchanged-next");
        boot.state
            .install_test_acp_runtime_override(AcpAgent::Cursor, new_runtime);

        let (wait_a_id, nonce_a, prior_stop) = {
            let mut inner = boot.state.inner.lock().unwrap();
            inner.delegation_waits.push(
                crate::tests::session_stop_idle_wait::seeded_delegation_wait(
                    "win-real-unchanged-a",
                    &target,
                ),
            );
            let refresh = crate::delegations::refresh_delegation_waits_locked(&mut inner);
            assert_eq!(refresh.dispatch_parents.len(), 1);
            boot.state.commit_locked(&mut inner).unwrap();
            let wait_a_id = refresh.dispatch_parents[0].1.clone();
            let index = inner.find_session_index(&target).unwrap();
            let nonce_a = inner.sessions[index]
                .queued_prompt_durability_holds
                .get(&wait_a_id)
                .unwrap()
                .nonce
                .clone();
            let prior_stop = inner.sessions[index].runtime_stop_generation;
            (wait_a_id, nonce_a, prior_stop)
        };

        let job_temp = TestTempRoot::create("win-real-job-unchanged-tree");
        let mut spawn_state = boot.state.clone();
        spawn_state.agent_runtime_spawning_enabled = true;
        let old = ProductionWorkerTree::spawn(&spawn_state, &target, job_temp.path(), false);
        spawn_state.agent_runtime_spawning_enabled = false;
        {
            let mut inner = boot.state.inner.lock().unwrap();
            let index = inner.find_session_index(&target).unwrap();
            let record = inner.session_mut_by_index(index).unwrap();
            record.session.status = SessionStatus::Idle;
            record.runtime_reset_required = true;
            boot.state.commit_locked(&mut inner).unwrap();
        }
        let (claimed_tx, claimed_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        *old.tree.cleanup_gate.lock().unwrap() = Some(crate::session::TestStopFenceGate {
            claimed_tx,
            release_rx,
        });

        let state_a = boot.state.clone();
        let target_session = target.clone();
        let wait_a_for_thread = wait_a_id.clone();
        let handle = std::thread::spawn(move || {
            state_a.settle_queued_prompt_durability(
                &target_session,
                &wait_a_for_thread,
                &nonce_a,
                Ok(()),
            );
        });

        let ((), (), ()) = run_while_cleanup_gated(
            &claimed_rx,
            release_tx,
            handle,
            &old,
            "unchanged standalone A claimed real Windows dedicated job cleanup",
            "unchanged standalone A gated no-op completes before release",
            || (),
            || (),
        );

        let AcpRuntimeCommand::Prompt(wait_a_turn) = phase_sync::receive(
            &new_prompts,
            "unchanged standalone A delivers once on new runtime after dedicated reset",
        ) else {
            panic!("expected wait A prompt");
        };
        assert!(wait_a_turn.prompt.contains("win-real-unchanged-a"));
        {
            let inner = boot.state.inner.lock().unwrap();
            let record = &inner.sessions[inner.find_session_index(&target).unwrap()];
            assert!(record.runtime_stop_generation > prior_stop);
            assert!(
                !record.orchestrator_auto_dispatch_blocked,
                "unchanged standalone receipted wait must not pause with RuntimeResetFailed"
            );
        }
        finish_active_session_turn(&boot.state, &target);
        assert!(new_prompts.try_recv().is_err());
        boot.state.shutdown_persist_blocking();
    }

    // Case 7 (Separate refresh discovers sibling B mid-reset of real Windows
    // dedicated job for A): A claims cleanup, B is queued by a separate refresh
    // during cleanup, A is cancelled, B ACKs BEFORE cleanup finishes -> zero
    // starts before retirement, and B starts ONCE on new runtime after retirement.
    {
        let temp = TestTempRoot::create("win-real-job-mid-reset-separate-refresh-b");
        let boot = boot_before_listen(temp.path());
        boot.state
            .run_post_listen_boot()
            .expect("post-listen boot completes");
        let target = create_cursor_session(&boot.state, "win-real-job-mid-refresh-parent");
        let (new_runtime, new_prompts) =
            test_acp_runtime_handle(AcpAgent::Cursor, "win-real-job-mid-refresh-next");
        boot.state
            .install_test_acp_runtime_override(AcpAgent::Cursor, new_runtime);

        let (wait_a_id, nonce_a, prior_stop) = {
            let mut inner = boot.state.inner.lock().unwrap();
            inner.delegation_waits.push(
                crate::tests::session_stop_idle_wait::seeded_delegation_wait(
                    "win-real-mid-refresh-a",
                    &target,
                ),
            );
            let refresh = crate::delegations::refresh_delegation_waits_locked(&mut inner);
            assert_eq!(refresh.dispatch_parents.len(), 1);
            boot.state.commit_locked(&mut inner).unwrap();
            let wait_a_id = refresh.dispatch_parents[0].1.clone();
            let index = inner.find_session_index(&target).unwrap();
            let nonce_a = inner.sessions[index]
                .queued_prompt_durability_holds
                .get(&wait_a_id)
                .unwrap()
                .nonce
                .clone();
            let prior_stop = inner.sessions[index].runtime_stop_generation;
            (wait_a_id, nonce_a, prior_stop)
        };

        let job_temp = TestTempRoot::create("win-real-job-mid-refresh-tree");
        let mut spawn_state = boot.state.clone();
        spawn_state.agent_runtime_spawning_enabled = true;
        let old = ProductionWorkerTree::spawn(&spawn_state, &target, job_temp.path(), false);
        spawn_state.agent_runtime_spawning_enabled = false;
        {
            let mut inner = boot.state.inner.lock().unwrap();
            let index = inner.find_session_index(&target).unwrap();
            let record = inner.session_mut_by_index(index).unwrap();
            record.session.status = SessionStatus::Idle;
            record.runtime_reset_required = true;
            boot.state.commit_locked(&mut inner).unwrap();
        }
        let (claimed_tx, claimed_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        *old.tree.cleanup_gate.lock().unwrap() = Some(crate::session::TestStopFenceGate {
            claimed_tx,
            release_rx,
        });

        let state_a = boot.state.clone();
        let target_session = target.clone();
        let wait_a_for_thread = wait_a_id.clone();
        let handle = std::thread::spawn(move || {
            state_a.settle_queued_prompt_durability(
                &target_session,
                &wait_a_for_thread,
                &nonce_a,
                Ok(()),
            );
        });

        let worker_state = boot.state.clone();
        let worker_target = target.clone();
        let worker_wait_a = wait_a_id.clone();
        let ((cancel_res, b_parked), started_before_release, ()) = run_while_cleanup_gated(
            &claimed_rx,
            release_tx,
            handle,
            &old,
            "standalone A claimed real Windows dedicated job cleanup before separate refresh B",
            "separate refresh B, cancel A, ACK B, and locked observation complete while cleanup is gated",
            move || {
                // Separate refresh discovers sibling B WHILE A's cleanup is held.
                let (wait_b_id, nonce_b) = {
                    let mut inner = worker_state.inner.lock().unwrap();
                    inner.delegation_waits.push(
                        crate::tests::session_stop_idle_wait::seeded_delegation_wait(
                            "win-real-mid-refresh-b",
                            &worker_target,
                        ),
                    );
                    let refresh = crate::delegations::refresh_delegation_waits_locked(&mut inner);
                    assert_eq!(refresh.dispatch_parents.len(), 1);
                    worker_state.commit_locked(&mut inner).unwrap();
                    let wait_b_id = refresh.dispatch_parents[0].1.clone();
                    let index = inner.find_session_index(&worker_target).unwrap();
                    let nonce_b = inner.sessions[index]
                        .queued_prompt_durability_holds
                        .get(&wait_b_id)
                        .unwrap()
                        .nonce
                        .clone();
                    (wait_b_id, nonce_b)
                };
                let cancel_res = worker_state.cancel_queued_prompt(&worker_target, &worker_wait_a);
                let b_parked = if cancel_res.is_ok() {
                    worker_state.settle_queued_prompt_durability(
                        &worker_target,
                        &wait_b_id,
                        &nonce_b,
                        Ok(()),
                    );
                    let inner = worker_state.inner.lock().unwrap();
                    inner.wait_behind_predecessor_wakes.contains_key(&wait_b_id)
                } else {
                    false
                };
                (cancel_res, b_parked)
            },
            || new_prompts.try_recv().is_ok(),
        );
        cancel_res.expect("cancel A mid-cleanup");
        assert!(
            b_parked,
            "mid-reset separate-refresh B must remain parked across ACK until retirement"
        );
        assert!(!started_before_release, "zero starts before retirement");

        let AcpRuntimeCommand::Prompt(wait_b_turn) = phase_sync::receive(
            &new_prompts,
            "mid-reset separate-refresh B delivers once after retirement",
        ) else {
            panic!("expected wait B prompt");
        };
        assert!(wait_b_turn.prompt.contains("win-real-mid-refresh-b"));
        {
            let inner = boot.state.inner.lock().unwrap();
            let record = &inner.sessions[inner.find_session_index(&target).unwrap()];
            assert!(record.runtime_stop_generation > prior_stop);
            assert!(!record.orchestrator_auto_dispatch_blocked);
        }
        finish_active_session_turn(&boot.state, &target);
        assert!(new_prompts.try_recv().is_err());
        boot.state.shutdown_persist_blocking();
    }

    // Case 8 (Real Windows dedicated job reset with mid-reset sibling B where
    // runtime cleanup retires A BEFORE A's off-lock withdrawal confirmation
    // settles — tested for BOTH ACK-before-retirement AND ACK-last, plus failed
    // withdrawal control and repeat late-ACK control).
    for (ack_last, fail_withdrawal) in [(false, false), (true, false), (false, true)] {
        let mode = match (ack_last, fail_withdrawal) {
            (false, false) => "ack-before-retire",
            (true, false) => "ack-last",
            (false, true) => "failed-withdrawal",
            (true, true) => unreachable!(),
        };
        let temp = TestTempRoot::create(&format!("win-real-job-retire-before-confirm-{mode}"));
        let boot = boot_before_listen(temp.path());
        boot.state
            .run_post_listen_boot()
            .expect("post-listen boot completes");
        let target = create_cursor_session(&boot.state, &format!("win-real-retire-pw-{mode}"));
        let (new_runtime, new_prompts) =
            test_acp_runtime_handle(AcpAgent::Cursor, &format!("win-real-retire-pw-next-{mode}"));
        boot.state
            .install_test_acp_runtime_override(AcpAgent::Cursor, new_runtime);

        let (wait_a_id, nonce_a, prior_stop) = {
            let mut inner = boot.state.inner.lock().unwrap();
            inner.delegation_waits.push(
                crate::tests::session_stop_idle_wait::seeded_delegation_wait(
                    &format!("win-real-retire-pw-a-{mode}"),
                    &target,
                ),
            );
            let refresh = crate::delegations::refresh_delegation_waits_locked(&mut inner);
            assert_eq!(refresh.dispatch_parents.len(), 1);
            boot.state.commit_locked(&mut inner).unwrap();
            let wait_a_id = refresh.dispatch_parents[0].1.clone();
            let index = inner.find_session_index(&target).unwrap();
            let nonce_a = inner.sessions[index]
                .queued_prompt_durability_holds
                .get(&wait_a_id)
                .unwrap()
                .nonce
                .clone();
            let prior_stop = inner.sessions[index].runtime_stop_generation;
            (wait_a_id, nonce_a, prior_stop)
        };

        let job_temp =
            TestTempRoot::create(&format!("win-real-job-retire-before-confirm-tree-{mode}"));
        let mut spawn_state = boot.state.clone();
        spawn_state.agent_runtime_spawning_enabled = true;
        let old = ProductionWorkerTree::spawn(&spawn_state, &target, job_temp.path(), false);
        spawn_state.agent_runtime_spawning_enabled = false;
        {
            let mut inner = boot.state.inner.lock().unwrap();
            let index = inner.find_session_index(&target).unwrap();
            let record = inner.session_mut_by_index(index).unwrap();
            record.session.status = SessionStatus::Idle;
            record.runtime_reset_required = true;
            boot.state.commit_locked(&mut inner).unwrap();
        }
        let (claimed_tx, claimed_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        *old.tree.cleanup_gate.lock().unwrap() = Some(crate::session::TestStopFenceGate {
            claimed_tx,
            release_rx,
        });

        let state_a = boot.state.clone();
        let target_session = target.clone();
        let wait_a_for_thread = wait_a_id.clone();
        let handle_a = std::thread::spawn(move || {
            state_a.settle_queued_prompt_durability(
                &target_session,
                &wait_a_for_thread,
                &nonce_a,
                Ok(()),
            );
        });

        // Hold A's off-lock withdrawal confirmation on a dedicated thread until
        // AFTER A's real Windows job cleanup finishes and retires A. Keep the
        // nested Cancel thread's `JoinHandle` under outer cleanup ownership so
        // BOTH timeout/unwind and normal paths release and join it before any
        // panicking assertion or fixture teardown.
        let (confirm_entered_tx, confirm_entered_rx) = mpsc::channel();
        let (confirm_release_tx, confirm_release_rx) = mpsc::channel();
        let cancel_handle_slot: Arc<
            Mutex<Option<std::thread::JoinHandle<Result<StateResponse, ApiError>>>>,
        > = Arc::new(Mutex::new(None));
        struct CancelThreadGuard {
            release_tx: Option<mpsc::Sender<()>>,
            handle_slot:
                Arc<Mutex<Option<std::thread::JoinHandle<Result<StateResponse, ApiError>>>>>,
        }
        impl CancelThreadGuard {
            fn release_and_join(&mut self) -> Option<Result<StateResponse, ApiError>> {
                if let Some(tx) = self.release_tx.take() {
                    let _ = tx.send(());
                }
                let handle = self.handle_slot.lock().unwrap().take();
                handle.map(|h| h.join().expect("cancel A thread joins"))
            }
        }
        impl Drop for CancelThreadGuard {
            fn drop(&mut self) {
                if let Some(tx) = self.release_tx.take() {
                    let _ = tx.send(());
                }
                if let Ok(mut slot) = self.handle_slot.lock()
                    && let Some(handle) = slot.take()
                {
                    let _ = handle.join();
                }
            }
        }
        let mut cancel_guard = CancelThreadGuard {
            release_tx: Some(confirm_release_tx.clone()),
            handle_slot: cancel_handle_slot.clone(),
        };
        let worker_state = boot.state.clone();
        let worker_target = target.clone();
        let worker_wait_a = wait_a_id.clone();
        let worker_cancel_slot = cancel_handle_slot.clone();
        let (worker_res, started_before_release, ()) = run_while_cleanup_gated(
            &claimed_rx,
            release_tx,
            handle_a,
            &old,
            "standalone A claimed real Windows dedicated job cleanup before mid-reset B",
            "mid-reset B refresh, pending A cancellation confirmation entry, and optional B ACK complete while cleanup is gated",
            move || {
                // Separate refresh discovers sibling B WHILE A's cleanup is held.
                let (wait_b_id, nonce_b) = {
                    let mut inner = worker_state.inner.lock().unwrap();
                    inner.delegation_waits.push(
                        crate::tests::session_stop_idle_wait::seeded_delegation_wait(
                            &format!("win-real-retire-pw-b-{mode}"),
                            &worker_target,
                        ),
                    );
                    let refresh = crate::delegations::refresh_delegation_waits_locked(&mut inner);
                    assert_eq!(refresh.dispatch_parents.len(), 1);
                    worker_state.commit_locked(&mut inner).unwrap();
                    let wait_b_id = refresh.dispatch_parents[0].1.clone();
                    let index = inner.find_session_index(&worker_target).unwrap();
                    let nonce_b = inner.sessions[index]
                        .queued_prompt_durability_holds
                        .get(&wait_b_id)
                        .unwrap()
                        .nonce
                        .clone();
                    (wait_b_id, nonce_b)
                };

                let state_cancel = worker_state.clone();
                let target_cancel = worker_target.clone();
                let wait_a_cancel = worker_wait_a.clone();
                let handle_cancel = std::thread::spawn(move || {
                    crate::prompt_queue::wait_delivery::TEST_CONFIRM_WAIT_WITHDRAWAL_HOOK.with(
                        |slot| {
                            let confirm_entered_tx = std::sync::Mutex::new(confirm_entered_tx);
                            let confirm_release_rx = std::sync::Mutex::new(confirm_release_rx);
                            *slot.borrow_mut() = Some(Arc::new(move || {
                                let _ = confirm_entered_tx.lock().unwrap().send(());
                                let rx = confirm_release_rx.lock().unwrap();
                                let _ = phase_sync::receive_before_cleanup(
                                    &rx,
                                    "release A's withdrawal confirmation after retirement",
                                );
                                if fail_withdrawal {
                                    Some(ApiError::internal("simulated Windows withdrawal failure"))
                                } else {
                                    None
                                }
                            }));
                        },
                    );
                    let result = state_cancel.cancel_queued_prompt(&target_cancel, &wait_a_cancel);
                    crate::prompt_queue::wait_delivery::TEST_CONFIRM_WAIT_WITHDRAWAL_HOOK.with(
                        |slot| {
                            *slot.borrow_mut() = None;
                        },
                    );
                    result
                });
                *worker_cancel_slot.lock().unwrap() = Some(handle_cancel);

                if let Err(err) = phase_sync::receive_before_cleanup(
                    &confirm_entered_rx,
                    "A's cancellation entered pending withdrawal confirmation barrier",
                ) {
                    let _ = confirm_release_tx.send(());
                    return Err(err);
                }
                if !ack_last {
                    worker_state.settle_queued_prompt_durability(
                        &worker_target,
                        &wait_b_id,
                        &nonce_b,
                        Ok(()),
                    );
                }
                Ok((wait_b_id, nonce_b))
            },
            || new_prompts.try_recv().is_ok(),
        );
        let (wait_b_id, nonce_b) =
            worker_res.expect("A's cancellation entered pending withdrawal confirmation barrier");
        assert!(
            !started_before_release,
            "zero starts while both cleanup and withdrawal confirmation are pending ({mode})"
        );

        // Still ZERO starts because A's withdrawal confirmation is still pending!
        assert!(
            new_prompts.try_recv().is_err(),
            "zero starts after retirement while A's withdrawal confirmation is still pending ({mode})"
        );
        {
            let inner = boot.state.inner.lock().unwrap();
            let record = &inner.sessions[inner.find_session_index(&target).unwrap()];
            assert!(record.runtime_stop_generation > prior_stop);
            assert!(
                inner
                    .wait_behind_predecessor_wakes
                    .get(&wait_b_id)
                    .is_some_and(|t| !t.awaiting_predecessor_reset_retirement
                        && t.stop_generation == record.runtime_stop_generation),
                "retirement must transfer reset proof to B while keeping B parked behind pending confirmation ({mode})"
            );
        }

        // Now release A's withdrawal confirmation and join the nested thread.
        let cancel_result = cancel_guard
            .release_and_join()
            .expect("cancel A handle present");
        if fail_withdrawal {
            assert!(cancel_result.is_err());
            assert!(
                new_prompts.try_recv().is_err(),
                "failed withdrawal must prevent B start after retirement"
            );
            boot.state.shutdown_persist_blocking();
            continue;
        }
        cancel_result.expect("A withdrawal confirmation succeeds");

        if ack_last {
            assert!(
                new_prompts.try_recv().is_err(),
                "zero starts before B's final ACK arrives"
            );
            boot.state
                .settle_queued_prompt_durability(&target, &wait_b_id, &nonce_b, Ok(()));
        }

        let AcpRuntimeCommand::Prompt(wait_b_turn) = phase_sync::receive(
            &new_prompts,
            "final prerequisite delivers mid-reset B once on new Windows runtime without new mail",
        ) else {
            panic!("expected wait B prompt");
        };
        assert!(
            wait_b_turn
                .prompt
                .contains(&format!("win-real-retire-pw-b-{mode}"))
        );
        finish_active_session_turn(&boot.state, &target);
        // Repeat late ACK must not duplicate start or recreate target.
        boot.state
            .settle_queued_prompt_durability(&target, &wait_b_id, &nonce_b, Ok(()));
        assert!(new_prompts.try_recv().is_err());
        boot.state.shutdown_persist_blocking();
    }

    // Case 9 (Real Windows dedicated job reset for unchanged boot-deferred
    // displaced receipted wait `[mail, A, Send]` with pre-reset installed
    // Engram MCP): real Windows job cleanup completes, transfers outer mail +
    // nested A + A's live `attempt_activation`, retires MCP, and delivers mail
    // once then A once then Send once with zero Resume and zero RuntimeResetFailed.
    {
        let (temp, _project_root, target, mailbox_id, _wait_id, _run_id) =
            seed_persisted_boot_wait("win-real-job-displaced-unchanged", true, false, false);
        let mailbox_id = mailbox_id.expect("unread mailbox seeded");
        let boot = boot_before_listen(temp.path());
        let (new_runtime, new_prompts) =
            test_acp_runtime_handle(AcpAgent::Cursor, "win-real-job-displaced-unchanged-next");
        boot.state
            .install_test_acp_runtime_override(AcpAgent::Cursor, new_runtime);
        boot.state
            .load_delegation_inventory_observed(|_| {})
            .expect("load inventory");

        let job_temp = TestTempRoot::create("win-real-job-displaced-unchanged-tree");
        let mut spawn_state = boot.state.clone();
        spawn_state.agent_runtime_spawning_enabled = true;
        let old = ProductionWorkerTree::spawn(&spawn_state, &target, job_temp.path(), false);
        spawn_state.agent_runtime_spawning_enabled = false;

        let (wait_a_id, nonce_a, prior_stop) = {
            let mut inner = boot.state.inner.lock().unwrap();
            let index = inner.find_session_index(&target).unwrap();
            {
                let record = inner.session_mut_by_index(index).unwrap();
                record.session.status = SessionStatus::Idle;
                record.runtime_reset_required = true;
                record.engram_mcp_installed = Some(crate::state::EngramMcpInstalledDescriptor {
                    binary_path: "C:\\temp\\pre-reset-engram.exe".to_owned(),
                    home: "C:\\temp\\pre-reset-home".to_owned(),
                    actor_id: "win/actor".to_owned(),
                    actor_context: None,
                    store_key: None,
                });
            }
            let wait_a_rec = crate::tests::session_stop_idle_wait::seeded_delegation_wait(
                "win-real-displaced-unchanged-a",
                &target,
            );
            let wait_a_id = crate::prompt_queue::wait_delivery::queue(
                &mut inner,
                index,
                crate::prompt_queue::wait_delivery::Source::Delegation(&wait_a_rec),
                "Windows unchanged displaced receipted wait A".to_owned(),
            )
            .expect("wait A queued");
            let send_id = inner.next_message_id();
            let record = inner.session_mut_by_index(index).unwrap();
            let nonce_a = record.queued_prompt_durability_holds[&wait_a_id]
                .nonce
                .clone();
            let prior_stop = record.runtime_stop_generation;
            queue_prompt_on_record_with_source(
                record,
                PendingPrompt {
                    engram_interrupted: false,
                    is_engram_retained: false,
                    attachments: Vec::new(),
                    id: send_id.clone(),
                    timestamp: stamp_now(),
                    text: "Windows confirmed Send for displaced A".to_owned(),
                    expanded_text: None,
                    source: None,
                },
                Vec::new(),
                QueuedPromptSource::Human,
            );
            let send_intent = crate::prompt_queue::receipted_prompt_intent(
                record
                    .queued_prompts
                    .iter()
                    .find(|q| q.pending_prompt.id == send_id)
                    .unwrap(),
            );
            let mut owner =
                crate::prompt_queue::QueuedTurnOwner::capture(record).expect("capture wait A");
            owner.required_carriers.insert(send_id, send_intent);
            assert!(crate::prompt_queue::wait_delivery::activate_held_head(
                record, &owner
            ));
            sync_pending_prompts(record);
            boot.state.commit_locked(&mut inner).unwrap();
            (wait_a_id, nonce_a, prior_stop)
        };
        boot.state
            .settle_queued_prompt_durability(&target, &wait_a_id, &nonce_a, Ok(()));
        {
            let mut inner = boot.state.inner.lock().unwrap();
            let index = inner.find_session_index(&target).unwrap();
            let mail_id = inner.next_message_id();
            let record = inner.session_mut_by_index(index).unwrap();
            queue_prompt_on_record_with_source(
                record,
                PendingPrompt {
                    engram_interrupted: false,
                    is_engram_retained: false,
                    attachments: Vec::new(),
                    id: mail_id,
                    timestamp: stamp_now(),
                    text: format!("Recovered leading mailbox `{mailbox_id}`"),
                    expanded_text: None,
                    source: None,
                },
                Vec::new(),
                QueuedPromptSource::Mailbox,
            );
            let mail = record.queued_prompts.pop_back().unwrap();
            record.queued_prompts.push_front(mail);
            sync_pending_prompts(record);
            boot.state.commit_locked(&mut inner).unwrap();
        }

        let (claimed_tx, claimed_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        *old.tree.cleanup_gate.lock().unwrap() = Some(crate::session::TestStopFenceGate {
            claimed_tx,
            release_rx,
        });

        let deferred = boot
            .state
            .release_boot_queue_predecessors_and_wake_continuations();
        let state_replay = boot.state.clone();
        let handle = std::thread::spawn(move || {
            state_replay.dispatch_boot_deferred_ordinary_wakes(deferred, &HashSet::new());
        });

        let ((), (), ()) = run_while_cleanup_gated(
            &claimed_rx,
            release_tx,
            handle,
            &old,
            "unchanged displaced [mail, A, Send] claimed real Windows job cleanup",
            "unchanged displaced [mail, A, Send] gated no-op completes before release",
            || (),
            || (),
        );

        let AcpRuntimeCommand::Prompt(mail_turn) = phase_sync::receive(
            &new_prompts,
            "unchanged displaced [mail, A, Send] delivers mail once after Windows reset",
        ) else {
            panic!("expected mail prompt first");
        };
        assert!(mail_turn.prompt.contains(&mailbox_id));
        finish_active_session_turn(&boot.state, &target);

        let AcpRuntimeCommand::Prompt(wait_a_turn) = phase_sync::receive(
            &new_prompts,
            "after mail completes, unchanged displaced A delivers once without Resume",
        ) else {
            panic!("expected wait A prompt second");
        };
        assert!(
            wait_a_turn
                .prompt
                .contains("Windows unchanged displaced receipted wait A")
        );
        finish_active_session_turn(&boot.state, &target);

        let AcpRuntimeCommand::Prompt(send_turn) =
            phase_sync::receive(&new_prompts, "confirmed Send delivers after A")
        else {
            panic!("expected Send prompt third");
        };
        assert!(
            send_turn
                .prompt
                .contains("Windows confirmed Send for displaced A")
        );
        finish_active_session_turn(&boot.state, &target);
        assert!(new_prompts.try_recv().is_err());
        {
            let inner = boot.state.inner.lock().unwrap();
            let record = &inner.sessions[inner.find_session_index(&target).unwrap()];
            assert!(record.runtime_stop_generation > prior_stop);
            assert!(!record.orchestrator_auto_dispatch_blocked);
            assert!(record.queued_prompts.is_empty());
        }
        boot.state.shutdown_persist_blocking();
    }

    // Case 10 (Real Windows dedicated job reset for displaced sibling takeover
    // `[mail, A, B]`): A owns displaced reset, separate refresh discovers B
    // mid-reset, A is cancelled + confirmed and B ACKs BEFORE cleanup retires ->
    // retirement promotes B, replay detaches A, delivers mail once then B once
    // (A zero, zero RuntimeResetFailed).
    {
        let (temp, _project_root, target, mailbox_id, _wait_id, _run_id) =
            seed_persisted_boot_wait("win-real-job-displaced-sibling-b", true, false, false);
        let mailbox_id = mailbox_id.expect("unread mailbox seeded");
        let boot = boot_before_listen(temp.path());
        let (new_runtime, new_prompts) =
            test_acp_runtime_handle(AcpAgent::Cursor, "win-real-job-displaced-sibling-b-next");
        boot.state
            .install_test_acp_runtime_override(AcpAgent::Cursor, new_runtime);
        boot.state
            .load_delegation_inventory_observed(|_| {})
            .expect("load inventory");

        let job_temp = TestTempRoot::create("win-real-job-displaced-sibling-b-tree");
        let mut spawn_state = boot.state.clone();
        spawn_state.agent_runtime_spawning_enabled = true;
        let old = ProductionWorkerTree::spawn(&spawn_state, &target, job_temp.path(), false);
        spawn_state.agent_runtime_spawning_enabled = false;

        let (wait_a_id, nonce_a, prior_stop) = {
            let mut inner = boot.state.inner.lock().unwrap();
            let index = inner.find_session_index(&target).unwrap();
            {
                let record = inner.session_mut_by_index(index).unwrap();
                record.session.status = SessionStatus::Idle;
                record.runtime_reset_required = true;
            }
            let wait_a_rec = crate::tests::session_stop_idle_wait::seeded_delegation_wait(
                "win-real-displaced-sib-a",
                &target,
            );
            let wait_a_id = crate::prompt_queue::wait_delivery::queue(
                &mut inner,
                index,
                crate::prompt_queue::wait_delivery::Source::Delegation(&wait_a_rec),
                "Windows displaced sibling predecessor A".to_owned(),
            )
            .expect("wait A queued");
            let record = inner.session_mut_by_index(index).unwrap();
            crate::prompt_queue::wait_delivery::grant_producer_wake(record, &wait_a_id);
            let nonce_a = record.queued_prompt_durability_holds[&wait_a_id]
                .nonce
                .clone();
            let prior_stop = record.runtime_stop_generation;
            sync_pending_prompts(record);
            boot.state.commit_locked(&mut inner).unwrap();
            (wait_a_id, nonce_a, prior_stop)
        };
        boot.state
            .settle_queued_prompt_durability(&target, &wait_a_id, &nonce_a, Ok(()));
        {
            let mut inner = boot.state.inner.lock().unwrap();
            let index = inner.find_session_index(&target).unwrap();
            let mail_id = inner.next_message_id();
            let record = inner.session_mut_by_index(index).unwrap();
            queue_prompt_on_record_with_source(
                record,
                PendingPrompt {
                    engram_interrupted: false,
                    is_engram_retained: false,
                    attachments: Vec::new(),
                    id: mail_id,
                    timestamp: stamp_now(),
                    text: format!("Recovered leading mailbox `{mailbox_id}`"),
                    expanded_text: None,
                    source: None,
                },
                Vec::new(),
                QueuedPromptSource::Mailbox,
            );
            let mail = record.queued_prompts.pop_back().unwrap();
            record.queued_prompts.push_front(mail);
            sync_pending_prompts(record);
            boot.state.commit_locked(&mut inner).unwrap();
        }

        let (claimed_tx, claimed_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        *old.tree.cleanup_gate.lock().unwrap() = Some(crate::session::TestStopFenceGate {
            claimed_tx,
            release_rx,
        });

        let deferred = boot
            .state
            .release_boot_queue_predecessors_and_wake_continuations();
        let state_replay = boot.state.clone();
        let handle = std::thread::spawn(move || {
            state_replay.dispatch_boot_deferred_ordinary_wakes(deferred, &HashSet::new());
        });

        let worker_state = boot.state.clone();
        let worker_target = target.clone();
        let worker_wait_a = wait_a_id.clone();
        let (cancel_res, started_before_release, ()) = run_while_cleanup_gated(
            &claimed_rx,
            release_tx,
            handle,
            &old,
            "displaced A claimed real Windows job cleanup before mid-reset sibling B",
            "mid-reset sibling B refresh, cancel displaced A, and ACK B complete while cleanup is gated",
            move || {
                let (wait_b_id, nonce_b) = {
                    let mut inner = worker_state.inner.lock().unwrap();
                    inner.delegation_waits.push(
                        crate::tests::session_stop_idle_wait::seeded_delegation_wait(
                            "win-real-displaced-sib-b",
                            &worker_target,
                        ),
                    );
                    let refresh = crate::delegations::refresh_delegation_waits_locked(&mut inner);
                    assert_eq!(refresh.dispatch_parents.len(), 1);
                    worker_state.commit_locked(&mut inner).unwrap();
                    let wait_b_id = refresh.dispatch_parents[0].1.clone();
                    let index = inner.find_session_index(&worker_target).unwrap();
                    let nonce_b = inner.sessions[index]
                        .queued_prompt_durability_holds
                        .get(&wait_b_id)
                        .unwrap()
                        .nonce
                        .clone();
                    (wait_b_id, nonce_b)
                };
                let cancel_res = worker_state.cancel_queued_prompt(&worker_target, &worker_wait_a);
                if cancel_res.is_ok() {
                    worker_state.settle_queued_prompt_durability(
                        &worker_target,
                        &wait_b_id,
                        &nonce_b,
                        Ok(()),
                    );
                }
                cancel_res
            },
            || new_prompts.try_recv().is_ok(),
        );
        cancel_res.expect("cancel displaced A mid-cleanup");
        assert!(
            !started_before_release,
            "zero starts before real Windows job retirement"
        );

        let AcpRuntimeCommand::Prompt(mail_turn) = phase_sync::receive(
            &new_prompts,
            "displaced sibling takeover delivers leading mail once on new Windows runtime",
        ) else {
            panic!("expected mail prompt first");
        };
        assert!(mail_turn.prompt.contains(&mailbox_id));
        finish_active_session_turn(&boot.state, &target);

        let AcpRuntimeCommand::Prompt(wait_b_turn) = phase_sync::receive(
            &new_prompts,
            "after mail completes, sibling B delivers once without extra wake",
        ) else {
            panic!("expected wait B prompt second");
        };
        assert!(wait_b_turn.prompt.contains("win-real-displaced-sib-b"));
        assert!(
            !wait_b_turn
                .prompt
                .contains("Windows displaced sibling predecessor A")
        );
        finish_active_session_turn(&boot.state, &target);
        assert!(new_prompts.try_recv().is_err());
        {
            let inner = boot.state.inner.lock().unwrap();
            let record = &inner.sessions[inner.find_session_index(&target).unwrap()];
            assert!(record.runtime_stop_generation > prior_stop);
            assert!(!record.orchestrator_auto_dispatch_blocked);
            assert!(record.queued_prompts.is_empty());
        }
        boot.state.shutdown_persist_blocking();
    }

    // Case 11 (Real Windows dedicated job reset for `[mail, A, Send]` with
    // pre-reset installed Engram MCP under all three leading-mail transitions):
    // - "mail-intent-rewrite": synthetic `source: None` leading mailbox row
    //   changes intent in place during held job cleanup (`retire_for_rebind` ->
    //   `OwnerChanged` with lock-validated `transferred_displaced_wait`) ->
    //   delivers updated mail -> A -> Send once each.
    // - "mail-deleted": leading mailbox removed during held job cleanup
    //   (`!same_context` -> `DirectHeadAfterMailRemoval` -> `OwnerChanged` with
    //   lock-validated `transferred_displaced_wait`) -> delivers A -> Send once each.
    // - "post-retire-intent-rewrite": real Windows job retires cleanly
    //   (`Ok(Ready)` -> `CompletedDedicatedResetProof`), then
    //   `TEST_BEFORE_FRONT_RELAY_VALIDATION` changes the synthetic `source: None`
    //   leading mailbox row's intent before promotion -> `Ok(None)` consumes
    //   proof -> delivers updated mail -> A -> Send once each.
    for variant in [
        "mail-intent-rewrite",
        "mail-deleted",
        "post-retire-intent-rewrite",
    ] {
        let (temp, _project_root, target, mailbox_id, _wait_id, _run_id) = seed_persisted_boot_wait(
            &format!("win-real-job-mail-change-{variant}"),
            true,
            false,
            false,
        );
        let mailbox_id = mailbox_id.expect("unread mailbox seeded");
        let boot = boot_before_listen(temp.path());
        let (new_runtime, new_prompts) = test_acp_runtime_handle(
            AcpAgent::Cursor,
            &format!("win-real-job-mail-change-next-{variant}"),
        );
        boot.state
            .install_test_acp_runtime_override(AcpAgent::Cursor, new_runtime);
        boot.state
            .load_delegation_inventory_observed(|_| {})
            .expect("load inventory");

        let job_temp = TestTempRoot::create(&format!("win-real-job-mail-change-tree-{variant}"));
        let mut spawn_state = boot.state.clone();
        spawn_state.agent_runtime_spawning_enabled = true;
        let old = ProductionWorkerTree::spawn(&spawn_state, &target, job_temp.path(), false);
        spawn_state.agent_runtime_spawning_enabled = false;

        let (wait_a_id, nonce_a, prior_stop) = {
            let mut inner = boot.state.inner.lock().unwrap();
            let index = inner.find_session_index(&target).unwrap();
            {
                let record = inner.session_mut_by_index(index).unwrap();
                record.session.status = SessionStatus::Idle;
                record.runtime_reset_required = true;
                record.engram_mcp_installed = Some(crate::state::EngramMcpInstalledDescriptor {
                    binary_path: "C:\\temp\\pre-reset-engram.exe".to_owned(),
                    home: "C:\\temp\\pre-reset-home".to_owned(),
                    actor_id: "win/actor".to_owned(),
                    actor_context: None,
                    store_key: None,
                });
            }
            let wait_a_rec = crate::tests::session_stop_idle_wait::seeded_delegation_wait(
                &format!("win-real-mail-change-a-{variant}"),
                &target,
            );
            let wait_a_id = crate::prompt_queue::wait_delivery::queue(
                &mut inner,
                index,
                crate::prompt_queue::wait_delivery::Source::Delegation(&wait_a_rec),
                format!("Windows displaced wait A ({variant})"),
            )
            .expect("wait A queued");
            let send_id = inner.next_message_id();
            let record = inner.session_mut_by_index(index).unwrap();
            let nonce_a = record.queued_prompt_durability_holds[&wait_a_id]
                .nonce
                .clone();
            let prior_stop = record.runtime_stop_generation;
            queue_prompt_on_record_with_source(
                record,
                PendingPrompt {
                    engram_interrupted: false,
                    is_engram_retained: false,
                    attachments: Vec::new(),
                    id: send_id.clone(),
                    timestamp: stamp_now(),
                    text: format!("Windows confirmed Send for displaced A ({variant})"),
                    expanded_text: None,
                    source: None,
                },
                Vec::new(),
                QueuedPromptSource::Human,
            );
            let send_intent = crate::prompt_queue::receipted_prompt_intent(
                record
                    .queued_prompts
                    .iter()
                    .find(|q| q.pending_prompt.id == send_id)
                    .unwrap(),
            );
            let mut owner =
                crate::prompt_queue::QueuedTurnOwner::capture(record).expect("capture wait A");
            owner.required_carriers.insert(send_id, send_intent);
            assert!(crate::prompt_queue::wait_delivery::activate_held_head(
                record, &owner
            ));
            sync_pending_prompts(record);
            boot.state.commit_locked(&mut inner).unwrap();
            (wait_a_id, nonce_a, prior_stop)
        };
        boot.state
            .settle_queued_prompt_durability(&target, &wait_a_id, &nonce_a, Ok(()));
        let mail_id = {
            let mut inner = boot.state.inner.lock().unwrap();
            let index = inner.find_session_index(&target).unwrap();
            let mail_id = inner.next_message_id();
            let record = inner.session_mut_by_index(index).unwrap();
            queue_prompt_on_record_with_source(
                record,
                PendingPrompt {
                    engram_interrupted: false,
                    is_engram_retained: false,
                    attachments: Vec::new(),
                    id: mail_id.clone(),
                    timestamp: stamp_now(),
                    text: format!("Recovered leading mailbox `{mailbox_id}`"),
                    expanded_text: None,
                    source: None,
                },
                Vec::new(),
                QueuedPromptSource::Mailbox,
            );
            let mail = record.queued_prompts.pop_back().unwrap();
            record.queued_prompts.push_front(mail);
            sync_pending_prompts(record);
            boot.state.commit_locked(&mut inner).unwrap();
            mail_id
        };

        let (claimed_tx, claimed_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        *old.tree.cleanup_gate.lock().unwrap() = Some(crate::session::TestStopFenceGate {
            claimed_tx,
            release_rx,
        });

        let deferred = boot
            .state
            .release_boot_queue_predecessors_and_wake_continuations();
        let state_replay = boot.state.clone();
        let target_rewrite = target.clone();
        let mail_rewrite = mail_id.clone();
        let mailbox_rewrite = mailbox_id.clone();
        let install_post_retire_hook = variant == "post-retire-intent-rewrite";
        let handle = std::thread::spawn(move || {
            if install_post_retire_hook {
                let state_hook = state_replay.clone();
                TEST_BEFORE_FRONT_RELAY_VALIDATION.with(|slot| {
                    *slot.borrow_mut() = Some(Arc::new(move || {
                        let mut inner = state_hook.inner.lock().unwrap();
                        let index = inner.find_session_index(&target_rewrite).unwrap();
                        let record = inner.session_mut_by_index(index).unwrap();
                        let mail_row = record
                            .queued_prompts
                            .iter_mut()
                            .find(|q| q.pending_prompt.id == mail_rewrite)
                            .unwrap();
                        mail_row.pending_prompt.text = format!(
                            "Windows post-retire updated mailbox intent `{mailbox_rewrite}`"
                        );
                        sync_pending_prompts(record);
                    }));
                });
            }
            state_replay.dispatch_boot_deferred_ordinary_wakes(deferred, &HashSet::new());
            TEST_BEFORE_FRONT_RELAY_VALIDATION.with(|slot| *slot.borrow_mut() = None);
        });

        let worker_state = boot.state.clone();
        let worker_target = target.clone();
        let worker_mail_id = mail_id.clone();
        let worker_mailbox_id = mailbox_id.clone();
        let (worker_res, (), ()) = run_while_cleanup_gated(
            &claimed_rx,
            release_tx,
            handle,
            &old,
            &format!("real Windows job cleanup claimed for Case 11 ({variant})"),
            &format!(
                "Case 11 ({variant}) mid-cleanup mailbox mutation completes while cleanup is gated"
            ),
            move || {
                if variant == "mail-intent-rewrite" {
                    let mut inner = worker_state.inner.lock().unwrap();
                    let index = inner.find_session_index(&worker_target).unwrap();
                    let record = inner.session_mut_by_index(index).unwrap();
                    let mail_row = record
                        .queued_prompts
                        .iter_mut()
                        .find(|q| q.pending_prompt.id == worker_mail_id)
                        .unwrap();
                    mail_row.pending_prompt.text =
                        format!("Windows mid-cleanup updated mailbox intent `{worker_mailbox_id}`");
                    sync_pending_prompts(record);
                    worker_state.commit_locked(&mut inner).unwrap();
                    Ok(())
                } else if variant == "mail-deleted" {
                    worker_state
                        .cancel_queued_prompt(&worker_target, &worker_mail_id)
                        .map(|_| ())
                } else {
                    Ok(())
                }
            },
            || (),
        );
        worker_res.expect("Case 11 mid-cleanup mailbox transition succeeds");

        if variant != "mail-deleted" {
            let AcpRuntimeCommand::Prompt(mail_turn) = phase_sync::receive(
                &new_prompts,
                &format!("Case 11 ({variant}) delivers updated mail once"),
            ) else {
                panic!("expected updated mail prompt first ({variant})");
            };
            let expected_marker = if variant == "mail-intent-rewrite" {
                "Windows mid-cleanup updated mailbox intent"
            } else {
                "Windows post-retire updated mailbox intent"
            };
            assert!(mail_turn.prompt.contains(expected_marker));
            finish_active_session_turn(&boot.state, &target);

            let AcpRuntimeCommand::Prompt(wait_a_turn) = phase_sync::receive(
                &new_prompts,
                &format!("Case 11 ({variant}) delivers intact displaced wait A once"),
            ) else {
                panic!("expected wait A prompt second ({variant})");
            };
            assert!(
                wait_a_turn
                    .prompt
                    .contains(&format!("Windows displaced wait A ({variant})"))
            );
            finish_active_session_turn(&boot.state, &target);
        } else {
            let AcpRuntimeCommand::Prompt(wait_a_turn) = phase_sync::receive(
                &new_prompts,
                &format!("Case 11 ({variant}) delivers intact displaced wait A once"),
            ) else {
                panic!("expected wait A prompt first ({variant})");
            };
            assert!(
                wait_a_turn
                    .prompt
                    .contains(&format!("Windows displaced wait A ({variant})"))
            );
            finish_active_session_turn(&boot.state, &target);
        }

        let AcpRuntimeCommand::Prompt(send_turn) = phase_sync::receive(
            &new_prompts,
            &format!("Case 11 ({variant}) delivers confirmed Send once after A"),
        ) else {
            panic!("expected Send prompt ({variant})");
        };
        assert!(send_turn.prompt.contains(&format!(
            "Windows confirmed Send for displaced A ({variant})"
        )));
        finish_active_session_turn(&boot.state, &target);
        assert!(new_prompts.try_recv().is_err());
        {
            let inner = boot.state.inner.lock().unwrap();
            let record = &inner.sessions[inner.find_session_index(&target).unwrap()];
            assert!(record.runtime_stop_generation > prior_stop);
            assert!(!record.orchestrator_auto_dispatch_blocked);
            assert!(record.queued_prompts.is_empty());
        }
        boot.state.shutdown_persist_blocking();
    }
}
