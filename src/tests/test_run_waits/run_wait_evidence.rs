//! End-to-end evidence and delivery witnesses using the existing run index,
//! registration, turn completion, boot FIFO and runtime handoff.
//! Clock-boundary classifier tests belong with the index tests.

use super::*;

fn heartbeat(at: chrono::DateTime<chrono::Utc>) -> Value {
    json!({ "at": at.to_rfc3339(), "everyMs": 600_000 })
}

fn unpublished(beat: Option<Value>) -> Value {
    let mut results = json!({ "state": "running", "stages": [
        { "name": "rust-tests", "state": "running" }
    ] });
    if let Some(beat) = beat {
        results["heartbeat"] = beat;
    }
    results
}

fn summary(fixture: &WaitFixture, run: &str) -> TestRunSummary {
    fixture
        .state
        .test_run_summaries(None)
        .into_iter()
        .find(|summary| summary.run_id == run)
        .expect("run should be indexed")
}

fn assert_pending(fixture: &WaitFixture, response: &TestRunWaitResponse) {
    assert!(
        !response.resume_prompt_queued,
        "uncertain liveness must not queue UNKNOWN/recover: {:?}",
        fixture.queued_prompts()
    );
    assert_eq!(fixture.pending_waits().len(), 1);
    assert!(fixture.queued_prompts().is_empty());
    fixture.scan(&[]);
    assert_eq!(
        fixture.pending_waits().len(),
        1,
        "another scan is not death evidence"
    );
    assert!(
        fixture.queued_prompts().is_empty(),
        "no recover on absence alone"
    );
}

fn fresh_then_terminal(success: bool) {
    let fixture = WaitFixture::new(if success { "fresh-pass" } else { "fresh-fail" });
    let run = "test-unpublished";
    let directory = fixture.write(run, Some(unpublished(Some(heartbeat(chrono::Utc::now())))));
    fixture.scan(&[]);
    fixture.busy();
    let response = fixture.register(&[run], "all").unwrap();
    assert_pending(&fixture, &response);
    assert_eq!(
        summary(&fixture, run).state,
        TestRunState::Running,
        "the index and wait must share fresh-heartbeat evidence"
    );

    // A real published executor is indexed before its authoritative terminal result.
    let mut results = running(4242);
    results["runId"] = json!(run);
    fs::write(directory.join("results.json"), results.to_string()).unwrap();
    fixture.scan(&[4242]);
    assert_eq!(fixture.pending_waits().len(), 1);
    results = if success {
        passed()
    } else {
        failed("authoritative failure")
    };
    results["runId"] = json!(run);
    fs::write(directory.join("results.json"), results.to_string()).unwrap();
    fixture.scan(&[]);
    let prompts = fixture.queued_prompts();
    assert_eq!(prompts.len(), 1);
    assert!(prompts[0].contains(if success {
        "- Verdict: PASS"
    } else {
        "- Verdict: FAIL"
    }));
    assert!(!prompts[0].contains("recover"));
    assert!(fixture.pending_waits().is_empty());
    fixture.scan(&[]);
    assert_eq!(
        fixture.queued_prompts(),
        prompts,
        "settlement is consumed once"
    );
}

#[test]
fn fresh_unpublished_executor_waits_for_actual_success_once() {
    fresh_then_terminal(true);
}

#[test]
fn fresh_unpublished_executor_waits_for_actual_failure_once() {
    fresh_then_terminal(false);
}

fn uncertain_without_executor(label: &str, beat: Option<Value>) {
    let fixture = WaitFixture::new(label);
    fixture.write("test-uncertain", Some(unpublished(beat)));
    fixture.scan(&[]);
    fixture.busy();
    let response = fixture.register(&["test-uncertain"], "all").unwrap();
    assert_pending(&fixture, &response);
    let observed = summary(&fixture, "test-uncertain");
    assert_eq!(observed.state, TestRunState::Unknown);
    assert!(
        observed.unknown_reason.is_some(),
        "uncertain liveness must remain visible"
    );
}

#[test]
fn stale_heartbeat_without_executor_is_pending_not_dead() {
    uncertain_without_executor(
        "stale-unpublished",
        Some(heartbeat(chrono::Utc::now() - chrono::Duration::days(1))),
    );
}

#[test]
fn missing_heartbeat_without_executor_is_pending_not_dead() {
    uncertain_without_executor("missing-unpublished", None);
}

#[test]
fn malformed_heartbeat_without_executor_is_pending_not_dead() {
    uncertain_without_executor(
        "malformed-unpublished",
        Some(json!({ "at": "not an instant", "everyMs": 600_000 })),
    );
}

#[test]
fn far_future_heartbeat_without_executor_is_pending_not_dead() {
    uncertain_without_executor(
        "future-unpublished",
        Some(heartbeat(chrono::Utc::now() + chrono::Duration::days(1))),
    );
}

#[test]
fn proven_gone_executor_still_settles_unknown_once() {
    let fixture = WaitFixture::new("proven-gone-control");
    fixture.write("test-gone", Some(running(4242)));
    fixture.scan(&[4242]);
    fixture.busy();
    let response = fixture.register(&["test-gone"], "all").unwrap();
    assert!(!response.resume_prompt_queued);
    fixture.scan(&[]);
    let prompts = fixture.queued_prompts();
    assert_eq!(prompts.len(), 1);
    assert!(prompts[0].contains("UNKNOWN (process gone)"));
    assert!(prompts[0].contains("test-launcher.mjs recover"));
    assert!(fixture.pending_waits().is_empty());
    fixture.scan(&[]);
    assert_eq!(fixture.queued_prompts(), prompts);
}

#[test]
fn alive_executor_with_stale_heartbeat_remains_pending() {
    let fixture = WaitFixture::new("alive-stale-control");
    let mut results = running(4242);
    results["heartbeat"] = heartbeat(chrono::Utc::now() - chrono::Duration::days(1));
    fixture.write("test-alive", Some(results));
    fixture.scan(&[4242]);
    fixture.busy();
    let response = fixture.register(&["test-alive"], "all").unwrap();
    assert!(!response.resume_prompt_queued);
    assert_eq!(summary(&fixture, "test-alive").state, TestRunState::Running);
    assert_eq!(fixture.pending_waits().len(), 1);
}

use crate::tests::prompt_delivery::{DeliveryWriter, HeldFence};

pub(super) fn hold_resume_row(fixture: &mut WaitFixture) -> (DeliveryWriter, mpsc::Receiver<()>) {
    let writer = DeliveryWriter::attach(&mut fixture.state);
    (writer, observe_release())
}

pub(super) fn observe_release() -> mpsc::Receiver<()> {
    let (tx, rx) = mpsc::channel();
    crate::prompt_queue::TEST_QUEUED_PROMPT_SETTLEMENT.with(|slot| {
        *slot.borrow_mut() = Some(Arc::new(move |phase| {
            if phase == "released" {
                let _ = tx.send(());
            }
        }))
    });
    rx
}

pub(super) fn confirm_row(writer: &DeliveryWriter, released: &mpsc::Receiver<()>) {
    writer.take(HeldFence::Durability).finish(Ok(()));
    crate::tests::phase_sync::receive(released, "queued wait resume released");
}

const DELIVERY_RUNTIME: &str = "run-wait-delivery-runtime";

pub(super) fn runtime(fixture: &WaitFixture) -> mpsc::Receiver<ClaudeRuntimeCommand> {
    let (runtime, input) = test_claude_runtime_handle(DELIVERY_RUNTIME);
    let mut inner = fixture.state.inner.lock().unwrap();
    let index = inner.find_session_index(&fixture.session).unwrap();
    inner.sessions[index].runtime = SessionRuntime::Claude(runtime);
    input
}

pub(super) fn complete(fixture: &WaitFixture) {
    fixture
        .state
        .finish_turn_ok_if_runtime_matches(
            &fixture.session,
            &RuntimeToken::Claude(DELIVERY_RUNTIME.to_owned()),
        )
        .unwrap();
}

pub(super) fn receive(input: &mpsc::Receiver<ClaudeRuntimeCommand>) -> String {
    match recv_within_guard(input, "wait resume dispatch") {
        Ok(ClaudeRuntimeCommand::Prompt(command)) => command.text,
        Ok(_) => panic!("next eligible boundary handed off a non-prompt command"),
        Err(error) => panic!("next eligible boundary did not hand off a prompt: {error}"),
    }
}

pub(super) fn no_delivery(input: &mpsc::Receiver<ClaudeRuntimeCommand>) {
    assert!(
        matches!(input.try_recv(), Err(mpsc::TryRecvError::Empty)),
        "no unrelated or duplicate provider turn"
    );
}

fn settled_delivery_fixture(label: &str) -> WaitFixture {
    let fixture = WaitFixture::new(label);
    fixture.write("test-done", Some(passed()));
    fixture.scan(&[]);
    fixture
}

#[test]
fn settled_registration_during_active_turn_delivers_at_its_completion() {
    let mut fixture = settled_delivery_fixture("active-delivery");
    let input = runtime(&fixture);
    let (writer, released) = hold_resume_row(&mut fixture);
    fixture.busy();
    let response = fixture.register(&["test-done"], "all").unwrap();
    confirm_row(&writer, &released);
    assert!(response.resume_prompt_queued);
    assert!(!response.resume_dispatch_requested);
    no_delivery(&input);
    complete(&fixture);
    writer.take(HeldFence::WriteAhead).finish(Ok(()));
    let prompt = receive(&input);
    assert!(prompt.contains("`test-done`: PASS"), "{prompt}");
    assert!(fixture.queued_prompts().is_empty());
    fixture.state.refresh_test_run_waits();
    complete(&fixture);
    no_delivery(&input);
}

#[test]
fn settled_registration_on_idle_parent_delivers_without_another_wake() {
    let mut fixture = settled_delivery_fixture("idle-delivery");
    let input = runtime(&fixture);
    let (writer, released) = hold_resume_row(&mut fixture);
    let response = fixture.register(&["test-done"], "all").unwrap();
    confirm_row(&writer, &released);
    assert!(response.resume_prompt_queued);
    assert!(response.resume_dispatch_requested);
    writer.take(HeldFence::WriteAhead).finish(Ok(()));
    let prompt = receive(&input);
    assert!(prompt.contains("`test-done`: PASS"), "{prompt}");
    fixture.state.refresh_test_run_waits();
    complete(&fixture);
    no_delivery(&input);
}

#[test]
fn a_failure_repeated_during_row_persistence_keeps_one_report_across_restart_and_stop() {
    use crate::persist::PersistedState;
    use crate::session_waits::SessionWaitDeliveryState;
    let mut fixture = WaitFixture::new("failure-during-save");
    let run = "test-late-verdict";
    fixture.write(run, Some(running(7)));
    fixture.scan(&[7]);
    let input = runtime(&fixture);
    let writer = DeliveryWriter::attach(&mut fixture.state);
    let registered = fixture.register(&[run], "all").unwrap();
    assert!(!registered.resume_prompt_queued);
    let saved = || PersistedState::from_inner(&fixture.state.inner.lock().unwrap());
    let before = saved();
    fixture.write(run, Some(failed("negative result")));
    fixture.scan(&[]);
    let row = writer.take(HeldFence::Durability);
    fixture.scan(&[]);
    let reports = fixture.queued_prompts();
    assert_eq!(reports.len(), 1);
    assert!(reports[0].contains("- Verdict: FAIL"));
    assert!(fixture.pending_waits().is_empty());
    no_delivery(&input);

    // The writer can have captured the producer before the session row.
    let mut deferred = saved();
    deferred.sessions = before.sessions;
    for persisted in [deferred, saved()] {
        let mut restarted = persisted.into_inner().unwrap();
        crate::prompt_queue::wait_delivery::recover(&mut restarted);
        let session = &restarted.sessions[restarted.find_session_index(&fixture.session).unwrap()];
        assert_eq!(session.queued_prompts.len(), 1);
        assert_eq!(session.queued_prompts[0].pending_prompt.text, reports[0]);
        assert!(restarted.test_run_waits.is_empty());
    }

    // Stop owns the queue before this writer can acknowledge the row.
    fixture
        .state
        .stop_idle_waiting_session(&fixture.session)
        .unwrap()
        .unwrap();
    row.finish(Ok(()));
    fixture.state.persist_settlement_lifetime.stop_and_join();
    fixture.scan(&[]);
    let snapshot = fixture.state.snapshot();
    let views = &snapshot.session_waits[&fixture.session];
    assert_eq!(views.len(), 1);
    assert_eq!(views[0].delivery, SessionWaitDeliveryState::Stopped);
    assert_eq!(
        views[0].members[0].verdict,
        Some(crate::session_waits::SessionWaitRunVerdict::Fail)
    );
    assert!(fixture.queued_prompts().is_empty());
    no_delivery(&input);
}

#[test]
fn unread_mail_precedes_a_rebuilt_marker_and_an_early_index_result() {
    use crate::persist::PersistedState;

    for marker_only in [false, true] {
        for refuse in [false, true] {
            let mut original = WaitFixture::with_agent("boot-mail-first", Agent::Codex);
            original.state.mailbox_store = Arc::new(
                MailboxStore::open(&resolve_coordination_persistence_path(
                    original.state.persistence_path.as_path(),
                ))
                .unwrap(),
            );
            let run = "test-boot-verdict";
            original.write(run, Some(running(7)));
            original.scan(&[7]);
            let writer = DeliveryWriter::attach(&mut original.state);
            // attach retires the old worker. The controlled writer now
            // owns deltas too, so scans must not use the shutdown fallback.
            original
                .state
                .persist_worker_alive
                .store(true, Ordering::Release);
            assert!(
                !original
                    .register(&[run], "all")
                    .unwrap()
                    .resume_prompt_queued
            );
            let mail = original
                .state
                .mailbox_store
                .append(&MailboxAppendInput {
                    sender_session_id: "session-before-restart".into(),
                    sender_name: "Sender".into(),
                    target_session_id: original.session.clone(),
                    target_name: "Receiver".into(),
                    body: "Unread before the verdict".into(),
                    idempotency_key: "boot-mail-first".into(),
                    topic: None,
                    state_stamp: None,
                })
                .unwrap();
            original
                .state
                .mailbox_store
                .set_notification_state(&mail.message_id, "deliveredToIdleSession")
                .unwrap();
            let image = || PersistedState::from_inner(&original.state.inner.lock().unwrap());
            let mut saved = image();
            original.write(run, Some(failed("boot verdict")));
            if marker_only {
                // The producer landed but the writer deferred the session.
                TEST_QUEUED_PROMPT_FENCE_CLOCK.with(|slot| {
                    *slot.borrow_mut() = Some(EngramBudgetClock::scripted());
                });
                original.scan(&[]);
                let row = writer.take(HeldFence::Durability);
                let mut marker = image();
                marker.sessions = saved.sessions;
                saved = marker;
                row.finish(Err(PersistFenceError::WorkerStopped));
                original.state.persist_settlement_lifetime.stop_and_join();
                original.state.persist_settlement_lifetime.reopen();
            }

            // Restore the cold index and queue against their own database
            // and mailbox store, including the original metadata predecessor.
            let boot = original;
            *boot.state.inner.lock().unwrap() = saved.into_inner().unwrap();
            let (runtime, input, _process) = test_shared_codex_runtime("boot-mail-first");
            install_single_wire_codex_fixture(&boot.state, Some(runtime));
            TEST_QUEUED_PROMPT_FENCE_CLOCK.with(|slot| {
                *slot.borrow_mut() = Some(EngramBudgetClock::scripted());
            });
            if marker_only {
                assert!(boot.pending_waits().is_empty());
                assert_eq!(boot.queued_prompts().len(), 1);
            } else {
                // The initial scan finishes before post-listen recovery.
                boot.scan(&[]);
                let (indexed, _) = boot
                    .state
                    .test_run_entry(run)
                    .expect("cold scan installed the verdict");
                assert_eq!(indexed.state, TestRunState::Failed);
                assert_eq!(boot.pending_waits().len(), 1);
                assert!(boot.queued_prompts().is_empty());
            }
            // Split the production boot sequence at the orphaned workflow
            // pass to choose the writer outcome before the first dispatch.
            boot.state.reconcile_unread_mailbox_wakeups_after_boot();
            let recovered = boot.queued_prompts();
            assert_eq!(recovered.len(), 1 + usize::from(marker_only));
            assert!(recovered[0].contains(&mail.mailbox_id));
            boot.state.resume_interrupted_root_sessions_after_boot();
            boot.state
                .resume_ready_named_root_continuations_after_boot();
            boot.state.request_recovered_wait_rows();
            let queue = boot.queued_prompts();
            assert_eq!(
                queue.len(),
                2,
                "marker_only={marker_only}, refuse={refuse}, pending={}",
                boot.pending_waits().len()
            );
            assert!(queue[0].contains(&mail.mailbox_id));
            assert!(queue[1].contains("- Verdict: FAIL"));
            assert!(boot.pending_waits().is_empty());
            let row = writer.take(HeldFence::Durability);
            assert!(matches!(input.try_recv(), Err(mpsc::TryRecvError::Empty)));
            row.finish(if refuse {
                Err(PersistFenceError::WorkerStopped)
            } else {
                Ok(())
            });
            boot.state.persist_settlement_lifetime.stop_and_join();
            assert!(matches!(input.try_recv(), Err(mpsc::TryRecvError::Empty)));
            boot.state.dispatch_orphaned_workflow_prompts();
            match phase_sync::receive(&input, "first provider command after boot") {
                CodexRuntimeCommand::Prompt { command, .. } => {
                    assert!(command.prompt.contains(&mail.mailbox_id));
                    assert!(!command.prompt.contains(run));
                }
                _ => panic!("expected the older mailbox wake"),
            }
            assert!(matches!(input.try_recv(), Err(mpsc::TryRecvError::Empty)));
            assert_eq!(boot.queued_prompts(), queue[1..]);
            let inner = boot.state.inner.lock().unwrap();
            let record = &inner.sessions[inner.find_session_index(&boot.session).unwrap()];
            let id = &record.queued_prompts[0].pending_prompt.id;
            let hold = &record.queued_prompt_durability_holds[id];
            assert_eq!(hold.acknowledged, !refuse);
            assert_eq!(hold.failure.is_some(), refuse);
            assert_eq!(record.prompt_deliveries[id].attempt, 0);
        }
    }
}

#[test]
fn settled_result_respects_older_prompt_fifo_and_then_delivers() {
    let mut fixture = settled_delivery_fixture("fifo-delivery");
    let input = runtime(&fixture);
    let (writer, released) = hold_resume_row(&mut fixture);
    fixture.busy();
    let queued = fixture
        .state
        .dispatch_turn(
            &fixture.session,
            SendMessageRequest {
                text: "older user prompt".to_owned(),
                expanded_text: None,
                attachments: Vec::new(),
                source_session_id: None,
                source_mailbox: None,
            },
        )
        .unwrap();
    assert!(matches!(queued, DispatchTurnResult::Queued));
    fixture.register(&["test-done"], "all").unwrap();
    confirm_row(&writer, &released);
    no_delivery(&input);
    complete(&fixture);
    assert_eq!(receive(&input), "older user prompt");
    assert_eq!(fixture.queued_prompts().len(), 1);
    complete(&fixture);
    writer.take(HeldFence::WriteAhead).finish(Ok(()));
    assert!(receive(&input).contains("`test-done`: PASS"));
    complete(&fixture);
    no_delivery(&input);
}

#[test]
fn settled_result_respects_stop_latch_until_explicit_resume() {
    let mut fixture = settled_delivery_fixture("stop-latch-delivery");
    fixture.state.select_test_scripted_engram_budget_clock();
    fixture.busy();
    fixture.state.stop_session(&fixture.session).unwrap();
    let input = runtime(&fixture);
    let (writer, released) = hold_resume_row(&mut fixture);
    let response = fixture.register(&["test-done"], "all").unwrap();
    confirm_row(&writer, &released);
    assert!(response.resume_prompt_queued);
    assert!(!response.resume_dispatch_requested);
    no_delivery(&input);
    fixture.state.refresh_test_run_waits();
    no_delivery(&input);
    fixture
        .state
        .resume_session_queue(&fixture.session)
        .unwrap();
    writer.take(HeldFence::WriteAhead).finish(Ok(()));
    assert!(receive(&input).contains("`test-done`: PASS"));
    complete(&fixture);
    no_delivery(&input);
}
